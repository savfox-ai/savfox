// Check each graph separately so Cargo feature unification cannot hide unwanted edges.
const { execFileSync } = require('node:child_process');
const { join } = require('node:path');

const optionalUtils = ['image', 'portable-pty', 'assert_cmd', 'runfiles'];
const checks = [
  ['savfox-utils', [], optionalUtils],
  ['savfox-channels', [], ['savfox-core', 'savfox-common', 'arkret-models-kernel']],
  ['savfox-channels', ['--no-default-features'], ['savfox-core', 'arkret-models-kernel']],
  ['savfox-channels', ['--all-features'], ['savfox-core', 'savfox-gateway-server']],
  ['savfox-common', ['--features', 'service'], ['savfox-core', 'savfox-local-models', 'clap', 'savfox-gateway-shared']],
  ['savfox-local-models', ['--all-features'], ['savfox-core']],
  ['savfox-protocol', [], [...optionalUtils, 'savfox-core']],
  ['savfox-gateway-web', ['--target', 'wasm32-unknown-unknown'], ['savfox-core', 'savfox-gateway-server', 'savfox-protocol']],
];

function checkTree([pkg, flags, forbidden], tree) {
  const names = new Set(tree.trim().split(/\r?\n/).map(line => line.split(' ')[0]));
  if (!names.has(pkg)) throw new Error('Missing dependency graph for ' + pkg);
  const unexpected = forbidden.filter(name => names.has(name));
  const label = [pkg, ...flags].join(' ');
  if (unexpected.length) throw new Error(label + ' pulls in ' + unexpected.join(', '));
  return label;
}

function main() {
  const config = process.argv.includes('--local-arkret')
    ? ['--config', '.cargo/arkret-local.toml.example'] : [];

  for (const check of checks) {
    const [pkg, flags] = check;
    let tree;
    try {
      tree = execFileSync('cargo', [
        ...config, 'tree', '--locked', '--edges', 'normal', '--prefix', 'none', '--format', '{p}',
        '-p', pkg, ...flags,
      ], { cwd: join(__dirname, '..'), encoding: 'utf8' });
    } catch (error) {
      if (!/cannot update the lock file|lock file .*needs to be updated/i.test(error.stderr)) throw error;
      console.error('Check git diff -- Cargo.lock and the Arkret overrides. Use --local-arkret only in the local SDK worktree (see CONTRIBUTING.md).');
      process.exitCode = 1;
      break;
    }
    console.log('Checked ' + checkTree(check, tree));
  }
}

if (require.main === module) main();
module.exports = { checks, checkTree };
