#!/usr/bin/env node
// Resolve UI assets from Cargo's locked crates.io packages, never sibling checkouts.
const fs = require('node:fs');
const path = require('node:path');
const registry = 'registry+https://github.com/rust-lang/crates.io-index';
const versions = { glory: '0.14.2', kartis: '0.14.1', sapid: '0.14.0' };

function lockedUiSources(lockfile) {
  const sources = {};
  for (const [name, expectedVersion] of Object.entries(versions)) {
    const packages = lockfile.split(/^\[\[package\]\]\r?$/m)
      .filter(block => new RegExp(`^name = "${name}"\\r?$`, 'm').test(block));
    if (packages.length !== 1) throw new Error(`Cargo.lock must contain exactly one ${name} package`);
    const source = packages[0].match(/^source = "([^"]+)"\r?$/m)?.[1];
    const version = packages[0].match(/^version = "([^"]+)"\r?$/m)?.[1];
    const checksum = packages[0].match(/^checksum = "([^"]+)"\r?$/m)?.[1];
    if (source !== registry || version !== expectedVersion || !/^[0-9a-f]{64}$/.test(checksum || '')) {
      throw new Error(`${name} must use crates.io version ${expectedVersion} with a locked checksum`);
    }
    sources[name] = { source, version, checksum };
  }
  return sources;
}

function resolvedUiSources(metadata, lockfile) {
  const locked = lockedUiSources(lockfile);
  const roots = {};
  for (const [name, expected] of Object.entries(locked)) {
    const packages = metadata.packages.filter(pkg => pkg.name === name);
    if (packages.length !== 1 || packages[0].source !== expected.source || packages[0].version !== expected.version) {
      throw new Error(`Cargo resolved ${name} outside its locked crates.io version; remove path/source overrides`);
    }
    roots[name] = path.dirname(packages[0].manifest_path);
  }
  return { ...roots, locked };
}


// Include build dependencies, registry checksums and resolved features, but
// exclude unrelated workspace members and development-only edges.
function webDependencyGraph(metadata, lockfile) {
  const nodes = new Map(metadata.resolve.nodes.map(node => [node.id, node]));
  const packages = new Map(metadata.packages.map(pkg => [pkg.id, pkg]));
  const checksums = new Map();
  for (const block of lockfile.split(/^\[\[package\]\]\r?$/m)) {
    const field = name => block.match(new RegExp('^' + name + ' = "([^"]+)"\\r?$', 'm'))?.[1];
    if (field('checksum')) checksums.set([field('source'), field('name'), field('version')].join(' '), field('checksum'));
  }
  const entry = metadata.packages.find(pkg => pkg.name === 'savfox-gateway-web');
  if (!entry) throw new Error('Missing gateway web workspace package');
  const reached = new Map();
  function visit(id) {
    if (reached.has(id)) return;
    const node = nodes.get(id);
    const pkg = packages.get(id);
    if (!node || !pkg) throw new Error('Missing resolved web dependency ' + id);
    const checksum = checksums.get([pkg.source, pkg.name, pkg.version].join(' '));
    if (pkg.source?.startsWith('registry+') && !checksum) throw new Error('Missing checksum for ' + id);
    const edges = node.deps.filter(dep => dep.dep_kinds.some(edge => edge.kind !== 'dev')).map(dep => dep.pkg).sort();
    reached.set(id, [id, checksum, [...node.features].sort(), edges]);
    edges.forEach(visit);
  }
  visit(entry.id);
  return JSON.stringify([...reached.keys()].sort().map(id => reached.get(id)));
}

module.exports = { lockedUiSources, resolvedUiSources, webDependencyGraph };

if (require.main === module) {
  const root = path.resolve(__dirname, '..');
  const sources = lockedUiSources(fs.readFileSync(path.join(root, 'Cargo.lock'), 'utf8'));
  for (const [name, value] of Object.entries(sources)) console.log(`${name} crates.io: ${value.version}`);
}
