#!/usr/bin/env node
// Build Glory WASM in the target directory reported by Cargo.
const fs = require('node:fs');
const path = require('node:path');
const os = require('node:os');
const crypto = require('node:crypto');
const { spawnSync } = require('node:child_process');
const { resolvedUiSources, webDependencyGraph } = require('./ui-sources.cjs');
const { publishBundle } = require('./publish-bundle.cjs');
const { cargoTargetDirectory } = require('./cargo-target.cjs');
const root = path.resolve(__dirname, '..');
const args = process.argv.slice(2);
const has = name => args.some(arg => arg.toLowerCase() === name.toLowerCase());
const release = has('--release') || has('-Release');
const skipCopy = has('--skip-copy') || has('-SkipCopy');
const force = has('--force') || has('-Force');
const profile = release ? 'release' : 'debug';
const web = path.join(root, 'crates/ui');
const destination = path.join(root, 'crates/server/static');
const env = { ...process.env };
env.CARGO_BUILD_JOBS ||= '4';

function run(command, values, capture = false) {
  const result = spawnSync(command, values, { cwd: root, env, windowsHide: true, encoding: 'utf8', stdio: capture ? 'pipe' : 'inherit', maxBuffer: 64 * 1024 * 1024 });
  if (result.error) throw result.error;
  if (result.status !== 0) throw new Error(`${command} ${values.join(' ')} failed (${result.status})${capture ? '\n' + result.stderr : ''}`);
  return result.stdout;
}
function files(input) {
  if (fs.statSync(input).isFile()) return [input];
  return fs.readdirSync(input, { withFileTypes: true }).flatMap(entry => {
    if (['target', 'dist', '.git', 'node_modules'].includes(entry.name)) return [];
    return files(path.join(input, entry.name));
  });
}
function fingerprint(inputs, version) {
  const hash = crypto.createHash('sha256').update(profile).update(version);
  for (const file of inputs.flatMap(files).sort()) hash.update(file).update(fs.readFileSync(file));
  return hash.digest('hex');
}
const required = ['index.html', 'assets/main.css', 'assets/sapid.css', 'wasm/savfox_ui.js', 'wasm/savfox_ui_bg.wasm'];
const ready = directory => required.every(file => fs.existsSync(path.join(directory, file)));
const matches = (stamp, hash) => fs.existsSync(stamp) && fs.readFileSync(stamp, 'utf8').trim() === hash;

try {
  const target = cargoTargetDirectory(root, env);
  const buildRoot = path.join(target, 'web-build');
  fs.mkdirSync(buildRoot, { recursive: true });
  console.log(`==> Cargo target verified: ${target}`);
  const dependencies = JSON.parse(run('cargo', ['metadata', '--locked', '--format-version', '1', '--filter-platform', 'wasm32-unknown-unknown'], true));
  const lockfile = fs.readFileSync(path.join(root, 'Cargo.lock'), 'utf8');
  const sources = resolvedUiSources(dependencies, lockfile);
  const glory = sources.glory;
  const sapid = sources.sapid;
  for (const [name, value] of Object.entries(sources.locked)) console.log(`==> ${name} crates.io: ${value.version}`);
  const bindgenIndex = args.findIndex(arg => /^(--bindgen|-Bindgen)$/i.test(arg));
  const localTool = path.join(env.CARGO_HOME || path.join(os.homedir(), '.cargo'), 'bin', process.platform === 'win32' ? 'wasm-bindgen.exe' : 'wasm-bindgen');
  const bindgen = (bindgenIndex >= 0 ? args[bindgenIndex + 1] : undefined) || env.WASM_BINDGEN || (fs.existsSync(localTool) ? localTool : 'wasm-bindgen');
  const version = run(bindgen, ['--version'], true).trim();
  const inputs = [__filename, path.join(__dirname, 'publish-bundle.cjs'), path.join(__dirname, 'cargo-target.cjs'), path.join(__dirname, 'ui-sources.cjs'), path.join(__dirname, 'build-web.ps1'), path.join(root, 'Cargo.toml'), path.join(root, '.cargo/config.toml'),
    path.join(web, 'Cargo.toml'), path.join(web, 'build.rs'), path.join(web, 'src'), path.join(web, 'assets'), path.join(web, 'locales'), path.join(web, 'index.html'),
    path.join(root, 'crates/server-protocol'), path.join(root, 'crates/channel-contract'),
    path.join(root, 'crates/common/src'), path.join(root, 'crates/common/Cargo.toml'), path.join(root, 'crates/utils/src'), path.join(root, 'crates/utils/Cargo.toml'),
    path.join(glory, 'Cargo.toml'), path.join(glory, 'src'), path.join(sapid, 'Cargo.toml'), path.join(sapid, 'README.md'), path.join(sapid, 'src'), path.join(sapid, 'styles')];
  const output = path.join(buildRoot, 'web', profile);
  const stamp = path.join(buildRoot, `${profile}-frontend.stamp`);
  const before = fingerprint(inputs, version + webDependencyGraph(dependencies, lockfile));
  if (force || !ready(output) || !matches(stamp, before)) {
    run('cargo', ['build', '--locked', '-p', 'savfox-ui', '--lib', '--target', 'wasm32-unknown-unknown', ...(release ? ['--release'] : [])]);
    const expected = fs.readFileSync(path.join(root, 'Cargo.lock'), 'utf8').match(/^name = "wasm-bindgen"\r?\nversion = "([^"]+)"/m)?.[1];
    if (version !== `wasm-bindgen ${expected}`) throw new Error(`Install wasm-bindgen-cli ${expected}; selected ${version}. Use WASM_BINDGEN or --bindgen.`);
    const staging = path.join(buildRoot, 'web', `${profile}-staging`);
    if (!path.resolve(staging).startsWith(path.resolve(buildRoot) + path.sep)) throw new Error('Bundle must stay inside Cargo build output');
    fs.rmSync(staging, { recursive: true, force: true });
    fs.mkdirSync(path.join(staging, 'wasm'), { recursive: true });
    run(bindgen, [path.join(target, 'wasm32-unknown-unknown', profile, 'savfox_ui.wasm'), '--target', 'web', '--out-name', 'savfox_ui', '--out-dir', path.join(staging, 'wasm')]);
    fs.cpSync(path.join(web, 'assets'), path.join(staging, 'assets'), { recursive: true });
    fs.copyFileSync(path.join(web, 'index.html'), path.join(staging, 'index.html'));
    fs.copyFileSync(path.join(sapid, 'styles/sapid.css'), path.join(staging, 'assets/sapid.css'));
    publishBundle(output, ready, stage => fs.renameSync(staging, stage));
    // Stamp the inputs observed before compilation. Concurrent edits trigger the next build.
    fs.writeFileSync(stamp, before);
    console.log(`==> Glory + Sapid frontend built: ${output}`);
  } else console.log('==> Frontend inputs unchanged; reusing WASM bundle');
  if (!skipCopy) {
    const syncStamp = path.join(buildRoot, 'static.stamp');
    if (force || !ready(destination) || !matches(syncStamp, before)) {
      if (path.resolve(destination) !== path.join(root, 'crates/server/static')) throw new Error('Unexpected static destination');
      publishBundle(destination, ready, stage => {
        fs.cpSync(output, stage, { recursive: true });
        fs.writeFileSync(path.join(stage, '.gitkeep'), '');
      });
      fs.writeFileSync(syncStamp, before);
    }
    console.log(`==> Gateway static bundle: ${destination}`);
  }
} catch (error) { console.error(error.message); process.exitCode = 1; }
