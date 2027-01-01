const fs = require('node:fs');
const path = require('node:path');
const { execFileSync } = require('node:child_process');

function missingTargetedPackages(workflow, packages, root) {
  const excluded = workflow.match(/!crates\/\{([^}]+)\}\/\*\*/)?.[1].split(',');
  if (!excluded) throw new Error('Workspace test exclusion list was not found');
  const targeted = workflow.match(/^  test-targeted:[\s\S]*?(?=^  [a-z][\w-]*:|(?![\s\S]))/m)?.[0];
  if (!targeted) throw new Error('Targeted test job was not found');
  const testCommands = [...targeted.matchAll(/\bcargo\s+(?:nextest\s+run|test)\b[^\r\n]*(?:\\\r?\n[^\r\n]*)*/g)].map(match => match[0]).join('\n');
  const tested = new Set([...testCommands.matchAll(/\s-p\s+([\w-]+)/g)].map(match => match[1]));
  const names = new Map(packages.map(pkg => [path.resolve(pkg.manifest_path), pkg.name]));
  return excluded.flatMap(directory => {
    const name = names.get(path.resolve(root, 'crates', directory, 'Cargo.toml'));
    if (!name) throw new Error(`Excluded crate ${directory} has no workspace package`);
    if (!tested.has(name)) return [name];
    const pkg = packages.find(pkg => pkg.name === name);
    if (name === 'savfox-common' && pkg.features?.elapsed && !testCommands.split('\n').some(command => /\s-p\s+savfox-common(?:\s|$)/.test(command) && command.includes('--all-features'))) {
      return ['savfox-common (--all-features)'];
    }
    return [];
  });
}

function missingFeatureChecks(workflow, packages) {
  const clippy = workflow.match(/^  clippy:[\s\S]*?(?=^  [a-z][\w-]*:|(?![\s\S]))/m)?.[0] ?? '';
  const clippyCommands = [...clippy.matchAll(/\bcargo\s+clippy\b[^\r\n]*/g)].map(match => match[0]);
  const missing = clippyCommands.some(command => ['--workspace', '--all-targets', '--all-features'].every(flag => command.includes(flag)))
    ? [] : ['workspace Clippy (--all-targets --all-features)'];
  const targeted = workflow.match(/^  test-targeted:[\s\S]*?(?=^  [a-z][\w-]*:|(?![\s\S]))/m)?.[0] ?? '';
  const testCommands = [...targeted.matchAll(/\bcargo\s+(?:nextest\s+run|test)\b[^\r\n]*/g)].map(match => match[0]);
  for (const name of ['savfox-server', 'savfox-server-protocol', 'savfox-channels', 'savfox-channel-contract']) {
    const pkg = packages.find(pkg => pkg.name === name);
    if (pkg?.features?.arkret && !testCommands.some(command => new RegExp(`\\s-p\\s+${name}(?:\\s|$)`).test(command) && command.includes('--all-features'))) {
      missing.push(`${name} (--all-features)`);
    }
  }
  return missing;
}

function missingAuditCheck(workflow) {
  const audit = workflow.match(/^  audit:[\s\S]*?(?=^  [a-z][\w-]*:|(?![\s\S]))/m)?.[0] ?? '';
  const commands = [...audit.matchAll(/\bcargo\s+audit\b[^\r\n]*/g)].map(match => match[0]);
  return commands.some(command => /--deny(?:=|\s+)warnings(?:\s|$)/.test(command))
    ? [] : ['advisory audit (--deny warnings)'];
}

// Evaluate the simple OR conditions used for ordinary pull requests. Neither
// scheduled builds nor manual dispatch should mask a missing path trigger.
function missingGatewayChecks(workflow) {
  const filters = workflow.match(/^          filters: \|\r?\n((?: {12}.*\r?\n)+)/m)?.[1] ?? '';
  const groups = [...filters.matchAll(/^ {12}([\w-]+):\r?\n((?: {14}- .*\r?\n)+)/gm)];
  const jobs = [
    ['gateway tests', /- name: Gateway and channel matrix\s+if: (.*)/],
    ['optional gateway tests', /- name: Gateway and channel optional feature tests\s+if: (.*)/],
    ['web build', /^  web:\s+[^]*?^    if: (.*)/m],
    ['web tests', /- name: Web native unit tests\s+if: (.*)/],
  ];
  const missing = [];
  for (const dir of ['server-protocol', 'ui', 'server', 'server-manager', 'channel-contract']) {
    const scopes = groups.filter(([, , paths]) => paths.includes("'crates/" + dir + "/**'"))
      .map(([, scope]) => scope);
    for (const [name, pattern] of jobs) {
      const condition = workflow.match(pattern)?.[1] ?? '';
      const selected = scopes.some(scope => condition.split(' || ').includes("needs.changes.outputs." + scope + " == 'true'"));
      const expected = name !== 'web tests' || !['server', 'server-manager'].includes(dir);
      if (selected !== expected) missing.push(dir + ' -> ' + name + (expected ? ' missing' : ' unexpected'));
    }
  }
  return missing;
}

function missingArkretChecks(workflow, release) {
  const missing = [];
  const cross = workflow.match(/^  test-cross-platform:[\s\S]*?(?=^  [a-z][\w-]*:|(?![\s\S]))/m)?.[0] ?? '';
  const commands = cross.match(/^\s*(?:- )?run: cargo nextest run [^\r\n]+/gm) ?? [];
  if (!commands.some(command => command.includes('--workspace') &&
      command.includes('--features savfox-server/arkret,savfox-channels/arkret'))) {
    missing.push('cross-platform Arkret tests');
  }
  for (const [name, contents] of [['ci', workflow], ['release', release]]) {
    const builds = contents.match(/^\s*(?:- )?run: cargo build [^\r\n]+/gm) ?? [];
    if (!builds.some(line => ['--locked', '--release', '--bin savfox', '--features savfox-cli/arkret'].every(flag => line.includes(flag)))) {
      missing.push(name + ' Arkret binary');
    }
  }
  return missing;
}

if (require.main === module) {
  const root = path.resolve(__dirname, '..');
  const metadata = JSON.parse(execFileSync('cargo', ['metadata', '--no-deps', '--format-version', '1'], { cwd: root, encoding: 'utf8' }));
  const workflow = fs.readFileSync(path.join(root, '.github/workflows/ci.yml'), 'utf8');
  const release = fs.readFileSync(path.join(root, '.github/workflows/release.yml'), 'utf8');
  const missing = [...missingArkretChecks(workflow, release), ...missingTargetedPackages(workflow, metadata.packages, root), ...missingFeatureChecks(workflow, metadata.packages), ...missingAuditCheck(workflow), ...missingGatewayChecks(workflow)];
  if (missing.length) throw new Error(`CI regression coverage missing: ${missing.join(', ')}`);
  console.log('Targeted package tests, Gateway/Web path triggers, optional Gateway features, all-feature Clippy, and strict advisory audit are covered');
}
module.exports = { missingArkretChecks, missingTargetedPackages, missingFeatureChecks, missingAuditCheck, missingGatewayChecks };
