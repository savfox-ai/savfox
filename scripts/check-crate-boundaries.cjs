// Check each graph separately so Cargo feature unification cannot hide unwanted edges.
const { execFileSync } = require('node:child_process');
const { join } = require('node:path');

const checks = [
  ['savfox-channels', [], ['savfox-core', 'savfox-common', 'arkret-models-kernel']],
  ['savfox-channels', ['--no-default-features'], ['savfox-core', 'arkret-models-kernel']],
  ['savfox-channels', ['--all-features'], ['savfox-core', 'savfox-gateway-server']],
  ['savfox-common', ['--features', 'service'], ['savfox-core', 'savfox-local-models', 'clap', 'savfox-gateway-shared']],
  ['savfox-local-models', ['--all-features'], ['savfox-core']],
  ['savfox-protocol', [], ['image', 'portable-pty', 'assert_cmd', 'runfiles', 'savfox-core']],
  ['savfox-gateway-web', ['--target', 'wasm32-unknown-unknown'], ['savfox-core', 'savfox-gateway-server', 'savfox-protocol']],
];

for (const [pkg, flags, forbidden] of checks) {
  const tree = execFileSync('cargo', [
    'tree', '--locked', '--edges', 'normal', '--prefix', 'none', '--format', '{p}',
    '-p', pkg, ...flags,
  ], { cwd: join(__dirname, '..'), encoding: 'utf8' });
  const names = new Set(tree.trim().split(/\r?\n/).map(line => line.split(' ')[0]));
  if (!names.has(pkg)) throw new Error('Missing dependency graph for ' + pkg);
  const unexpected = forbidden.filter(name => names.has(name));
  const label = [pkg, ...flags].join(' ');
  if (unexpected.length) throw new Error(label + ' pulls in ' + unexpected.join(', '));
  console.log('Checked ' + label);
}
