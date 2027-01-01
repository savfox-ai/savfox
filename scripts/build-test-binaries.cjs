// nextest only exports binaries from the package that owns each test.
const { execFileSync } = require('node:child_process');
const { appendFileSync, accessSync } = require('node:fs');
const path = require('node:path');
const { cargoTargetDirectory } = require('./cargo-target.cjs');

const root = path.resolve(__dirname, '..');
const target = cargoTargetDirectory(root);
const bins = ['savfox', 'savfox-exec', 'test_stdio_server', 'test_streamable_http_server'];
if (process.platform === 'linux') bins.push('savfox-linux-sandbox');
execFileSync('cargo', ['build', '--locked', ...process.argv.slice(2), ...bins.flatMap(bin => ['--bin', bin])],
  { cwd: root, stdio: 'inherit' });

for (const bin of bins) {
  const exe = path.join(target, 'debug', bin + (process.platform === 'win32' ? '.exe' : ''));
  accessSync(exe);
  const entry = `CARGO_BIN_EXE_${bin.replaceAll('-', '_')}=${exe}\n`;
  if (process.env.GITHUB_ENV) appendFileSync(process.env.GITHUB_ENV, entry);
  else process.stdout.write(entry);
}
