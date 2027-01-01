#!/usr/bin/env node
// Update only from clean committed siblings. CI fetches each pin in prepare-arkret.sh.
const { execFileSync } = require('node:child_process');
const fs = require('node:fs');
const path = require('node:path');

// The pinned revisions only describe a build if Cargo actually resolves the
// workspace dependencies to those checkouts.
function verifyDependencyPaths(root) {
  const metadata = JSON.parse(execFileSync('cargo', ['metadata', '--no-deps', '--format-version', '1'], {
    cwd: root, encoding: 'utf8', maxBuffer: 16 * 1024 * 1024,
  }));
  for (const { name, path: source } of metadata.packages.flatMap(pkg => pkg.dependencies)) {
    const repo = name === 'garth' ? 'garth'
      : name.startsWith('arkret-bridge-') ? 'bridges'
      : name === 'arkret' || name.startsWith('arkret-') ? 'arkret-rust-sdk'
      : undefined;
    if (!repo) continue;
    const expected = path.resolve(root, '../../arkret-org', repo);
    const relative = source && path.relative(expected, source);
    if (!source || path.isAbsolute(relative) || relative === '..' || relative.startsWith('..' + path.sep)) {
      throw new Error(name + ' must resolve inside ' + expected);
    }
  }
}

function sources(root) {
  verifyDependencyPaths(root);
  return ['arkret-rust-sdk', 'garth', 'bridges'].map(name => {
    const cwd = path.resolve(root, '../../arkret-org', name);
    const git = (...args) => execFileSync('git', args, { cwd, encoding: 'utf8' }).trim();
    if (git('status', '--porcelain')) throw new Error(name + ' has uncommitted changes');
    const revision = git('rev-parse', 'HEAD');
    if (!/^[0-9a-f]{40}$/.test(revision)) throw new Error('Invalid source revision for ' + name);
    return name + ' ' + revision + '\n';
  }).join('');
}

if (require.main === module) {
  const root = path.resolve(__dirname, '..');
  const file = path.join(__dirname, 'arkret-sources.txt');
  const command = process.argv[2];
  if (!['--write', '--check'].includes(command)) throw new Error('Specify --check or --write');
  const current = sources(root);
  if (command === '--write') fs.writeFileSync(file, current);
  else if (fs.readFileSync(file, 'utf8').replaceAll('\r\n', '\n') !== current) {
    throw new Error('Arkret pins differ from the local sources. Run node scripts/sync-arkret-sources.cjs --write after verifying the new revisions.');
  }
  console.log(current.trimEnd());
}
