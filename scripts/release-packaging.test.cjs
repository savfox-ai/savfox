const assert = require('node:assert/strict');
const fs = require('node:fs');
const os = require('node:os');
const path = require('node:path');
const { spawnSync } = require('node:child_process');
const test = require('node:test');
const { packageNpm } = require('../nodejs/scripts/package-npm.cjs');
const repo = path.resolve(__dirname, '..');
// macOS can put an older system python3 ahead of a versioned Python on PATH.
// Respect an explicit interpreter, otherwise check the release script's requirement.
const python = process.env.PYTHON || [
  process.platform === 'win32' ? 'python' : 'python3',
  'python3.14', 'python3.13', 'python3.12', 'python3.11',
].find(command => spawnSync(command, ['-I', '-c', 'import tomllib']).status === 0);
assert.ok(python, 'Release tests require Python 3.11 or newer. Set PYTHON to its executable.');

function temporary(t) {
  const base = fs.mkdtempSync(path.join(os.tmpdir(), 'savfox-release-'));
  t.after(() => {
    if (path.dirname(base) !== path.resolve(os.tmpdir())) throw new Error('Invalid fixture cleanup path');
    fs.rmSync(base, { recursive: true, force: true });
  });
  return base;
}

for (const [bump, version] of [['patch', '0.3.2'], ['minor', '0.4.0'], ['major', '1.0.0']]) {
  test(`release ${bump} keeps local requirements and locked packages consistent`, t => {
    const base = temporary(t);
    const root = path.join(base, 'workspace');
    fs.mkdirSync(root);
    fs.mkdirSync(path.join(base, 'external/src'), { recursive: true });
    fs.writeFileSync(path.join(base, 'external/src/lib.rs'), '');
    fs.writeFileSync(path.join(base, 'external/Cargo.toml'), '[package]\nname="external"\nversion="0.3.0"\nedition="2024"\n');
    fs.writeFileSync(path.join(root, 'Cargo.toml'), '[workspace]\nmembers=["a","b"]\nresolver="3"\n[workspace.package]\nversion="0.3.1"\nedition="2024"\n[workspace.dependencies]\nrenamed = { package="a", path="a", version="0.3.1" }\nexternal = { path="../external", version="0.3.0" }\n');
    for (const name of ['a', 'b']) {
      fs.mkdirSync(path.join(root, name, 'src'), { recursive: true });
      fs.writeFileSync(path.join(root, name, 'src/lib.rs'), 'pub fn fixture() {}\n');
      fs.writeFileSync(path.join(root, name, 'Cargo.toml'), `[package]\nname="${name}"\nversion.workspace=true\nedition.workspace=true\n${name === 'b' ? '[dependencies]\nrenamed.workspace=true\nexternal.workspace=true\n' : ''}`);
    }
    const lock = spawnSync('cargo', ['generate-lockfile', '--offline'], { cwd: root, encoding: 'utf8' });
    assert.equal(lock.status, 0, lock.stderr);
    const result = spawnSync(python, [path.join(repo, 'scripts/prepare-release.py'), bump, '--root', root], { encoding: 'utf8' });
    assert.ifError(result.error);
    assert.equal(result.status, 0, result.stderr);
    assert.equal(result.stdout.trim(), version);
    const checked = spawnSync('cargo', ['check', '--locked', '--offline'], { cwd: root, encoding: 'utf8' });
    assert.equal(checked.status, 0, checked.stderr);
    const manifest = fs.readFileSync(path.join(root, 'Cargo.toml'), 'utf8');
    assert.match(manifest, /external = .*version="0.3.0"/);
    assert.ok(manifest.includes(`version = "${version}"`));
  });
}

function npmFixture(t) {
  const base = temporary(t);
  const root = path.join(base, 'nodejs');
  fs.mkdirSync(path.join(root, 'bin'), { recursive: true });
  for (const file of ['platforms.json', 'package.json', 'bin/savfox.js', 'bin/platform.cjs']) fs.copyFileSync(path.join(repo, 'nodejs', file), path.join(root, file));
  const platforms = JSON.parse(fs.readFileSync(path.join(root, 'platforms.json'), 'utf8'));
  for (const p of platforms) {
    const dir = path.join(base, 'dist', p.target, 'savfox');
    fs.mkdirSync(dir, { recursive: true });
    fs.writeFileSync(path.join(dir, p.os === 'win32' ? 'savfox.exe' : 'savfox'), 'fixture binary');
  }
  return { root, base, platforms };
}

test('npm main package has exact platform dependencies and no bundled binaries', t => {
  const { root, platforms } = npmFixture(t);
  const output = packageNpm('v0.3.2', root);
  const main = JSON.parse(fs.readFileSync(path.join(output, 'savfox/package.json'), 'utf8'));
  assert.equal(main.version, '0.3.2');
  assert.deepEqual(main.optionalDependencies, Object.fromEntries(platforms.map(p => [`@savfox/savfox-${p.platform}`, '0.3.2'])));
  assert.equal(fs.existsSync(path.join(output, 'savfox/vendor')), false);
  assert.equal(fs.existsSync(path.join(output, 'savfox-win32-arm64')), false);
  for (const p of platforms) {
    const binary = path.join(output, `savfox-${p.platform}`, 'vendor', p.target, 'savfox', p.os === 'win32' ? 'savfox.exe' : 'savfox');
    assert.equal(fs.readFileSync(binary, 'utf8'), 'fixture binary');
  }
});

test('published launcher uses the packaged platform manifest as its only mapping', t => {
  const { root, platforms } = npmFixture(t);
  platforms.push({ target: 'fixture-triple', os: 'testos', cpu: 'testcpu', platform: 'testos-testcpu' });
  fs.writeFileSync(path.join(root, 'platforms.json'), JSON.stringify(platforms));
  const dir = path.join(root, '..', 'dist', 'fixture-triple', 'savfox');
  fs.mkdirSync(dir, { recursive: true });
  fs.writeFileSync(path.join(dir, 'savfox'), 'fixture binary');
  const output = packageNpm('0.3.2', root);
  const resolvePlatform = require(path.join(output, 'savfox/bin/platform.cjs'));
  for (const p of platforms) assert.deepEqual(resolvePlatform(p.os, p.cpu), p);
  assert.throws(() => resolvePlatform('win32', 'arm64'), /Unsupported platform/);
  assert.throws(() => resolvePlatform('android', 'arm64'), /Unsupported platform/);
});

test('development vendoring follows the Cargo target directory', t => {
  const { root, base, platforms } = npmFixture(t);
  const entry = platforms.find(p => p.os === process.platform && p.cpu === process.arch);
  if (!entry) return t.skip('no published binary for this host');
  fs.mkdirSync(path.join(root, 'scripts'));
  fs.copyFileSync(path.join(repo, 'nodejs/scripts/dev.js'), path.join(root, 'scripts/dev.js'));
  fs.writeFileSync(path.join(base, 'Cargo.toml'), '[workspace]\nresolver = "3"\n');
  const target = path.join(base, 'custom build');
  const name = entry.os === 'win32' ? 'savfox.exe' : 'savfox';
  const dir = path.join(target, entry.target, 'release');
  fs.mkdirSync(dir, { recursive: true });
  fs.writeFileSync(path.join(dir, name), 'development binary');
  const result = spawnSync(process.execPath, [path.join(root, 'scripts/dev.js'), 'vendor'], {
    cwd: base, encoding: 'utf8', env: { ...process.env, CARGO_TARGET_DIR: target },
  });
  assert.equal(result.status, 0, result.stderr);
  assert.equal(fs.readFileSync(path.join(root, 'vendor', entry.target, 'savfox', name), 'utf8'), 'development binary');
});

test('missing artifact stops packaging before replacing previous packages', t => {
  const { root, base, platforms } = npmFixture(t);
  const binary = path.join(base, 'dist', platforms[0].target, 'savfox/savfox');
  fs.unlinkSync(binary);
  fs.mkdirSync(path.join(base, 'npm-packages'));
  fs.writeFileSync(path.join(base, 'npm-packages/sentinel'), 'preserve');
  assert.throws(() => packageNpm('0.3.2', root));
  assert.equal(fs.readFileSync(path.join(base, 'npm-packages/sentinel'), 'utf8'), 'preserve');
});

test('untrusted release version is rejected before packaging', t => {
  const { root } = npmFixture(t);
  assert.throws(() => packageNpm('0.3.2; echo injected', root), /valid release version/);
});

test('failed release resolution restores manifest and lock bytes including CRLF', t => {
  const root = temporary(t);
  const original = '[workspace]\r\nmembers=["a"]\r\n[workspace.package]\r\nversion="0.3.1"\r\n[workspace.dependencies]\r\na={path="a",version="0.3.1"}\r\n';
  fs.writeFileSync(path.join(root, 'Cargo.toml'), original);
  fs.mkdirSync(path.join(root, 'a/src'), { recursive: true });
  fs.writeFileSync(path.join(root, 'a/src/lib.rs'), '');
  fs.writeFileSync(path.join(root, 'a/Cargo.toml'), '[package]\nname="a"\nversion="0.3.1"\nedition="2024"\n');
  const generated = spawnSync('cargo', ['generate-lockfile', '--offline'], { cwd: root, encoding: 'utf8' });
  assert.equal(generated.status, 0, generated.stderr);
  const lock = fs.readFileSync(path.join(root, 'Cargo.lock'));
  const result = spawnSync(python, [path.join(repo, 'scripts/prepare-release.py'), 'minor', '--root', root], { encoding: 'utf8' });
  assert.ifError(result.error);
  assert.notEqual(result.status, 0);
  assert.equal(fs.readFileSync(path.join(root, 'Cargo.toml'), 'utf8'), original);
  assert.deepEqual(fs.readFileSync(path.join(root, 'Cargo.lock')), lock);
});

test('binary builder uses the shared matrix and workspace from an unrelated directory', t => {
  const base = temporary(t);
  const root = path.join(base, 'project');
  const target = path.join(base, 'normal-target');
  for (const dir of ['nodejs/scripts', 'scripts']) fs.mkdirSync(path.join(root, dir), { recursive: true });
  const source = fs.readFileSync(path.join(repo, 'nodejs/scripts/build-binaries.sh'), 'utf8');
  assert.equal(/\bmapfile\b/.test(source), false, 'must support macOS system Bash 3.2');
  fs.writeFileSync(path.join(root, 'nodejs/scripts/build-binaries.sh'), source.replaceAll('\r', ''));
  fs.copyFileSync(path.join(repo, 'nodejs/platforms.json'), path.join(root, 'nodejs/platforms.json'));
  fs.writeFileSync(path.join(root, 'scripts/cargo-target.cjs'), `exports.cargoTargetDirectory = () => ${JSON.stringify(target)};`);
  const mock = path.join(base, 'cargo.cjs');
  fs.writeFileSync(mock, `const fs=require('node:fs'),path=require('node:path'); const args=process.argv.slice(2); const target=args[args.indexOf('--target')+1]; const directory=path.join(process.env.SAVFOX_REVIEW_TARGET,target,'release');fs.mkdirSync(directory,{recursive:true});fs.writeFileSync(path.join(directory,target.includes('windows')?'savfox.exe':'savfox'),'fixture');fs.appendFileSync(process.env.SAVFOX_REVIEW_LOG,JSON.stringify({target,cwd:process.cwd()})+'\\n');`);
  const log = path.join(base, 'builds.jsonl');
  const bash = process.env.SAVFOX_TEST_BASH || (process.platform === 'win32' ? 'C:/Program Files/Git/bin/bash.exe' : 'bash');
  const script = path.join(root, 'nodejs/scripts/build-binaries.sh').replaceAll('\\', '/');
  const result = spawnSync(bash, ['--noprofile', '--norc', '-c', `cargo() { node "$SAVFOX_REVIEW_MOCK" "$@"; }; rustup() { node -e 'for(const p of require(process.argv[1])) console.log(p.target+" (installed)")' "$SAVFOX_REVIEW_MATRIX"; }; OSTYPE=darwin23; source "${script}"`], {
    cwd: base, encoding: 'utf8', env: { ...process.env, SAVFOX_REVIEW_TARGET: target, SAVFOX_REVIEW_LOG: log, SAVFOX_REVIEW_MOCK: mock, SAVFOX_REVIEW_MATRIX: path.join(root, 'nodejs/platforms.json') },
  });
  assert.equal(result.status, 0, result.stderr);
  const builds = fs.readFileSync(log, 'utf8').trim().split('\n').map(line => JSON.parse(line));
  assert.deepEqual(builds.map(build => build.target), require('../nodejs/platforms.json').filter(p => p.os !== 'win32').map(p => p.target));
  assert.ok(builds.every(build => fs.realpathSync(build.cwd) === fs.realpathSync(root)));
});

for (const propagated of [true, false]) {
  test(`npm publication gates the main package on registry propagation: ${propagated}`, t => {
    const base = temporary(t);
    fs.mkdirSync(path.join(base, 'nodejs'));
    fs.copyFileSync(path.join(repo, 'nodejs/platforms.json'), path.join(base, 'nodejs/platforms.json'));
    const mock = path.join(base, 'npm.cjs');
    fs.writeFileSync(mock, `const fs=require('node:fs'); const args=process.argv.slice(2);fs.appendFileSync(process.env.SAVFOX_REVIEW_LOG,JSON.stringify(args)+'\\n');if(args[0]==='view'){if(process.env.SAVFOX_REVIEW_PROPAGATED==='true') console.log(process.env.RELEASE_VERSION);else process.exitCode=1;}`);
    const workflow = fs.readFileSync(path.join(repo, '.github/workflows/publish-npm.yml'), 'utf8');
    const block = workflow.match(/      - name: Publish to npm\r?\n        run: \|\r?\n([\s\S]*?)        env:/)?.[1];
    assert.ok(block);
    const script = block.split('\n').map(line => line.replace(/^          /, '')).join('\n');
    const log = path.join(base, 'commands.jsonl');
    const bash = process.env.SAVFOX_TEST_BASH || (process.platform === 'win32' ? 'C:/Program Files/Git/bin/bash.exe' : 'bash');
    const result = spawnSync(bash, ['--noprofile', '--norc'], {
      cwd: base, encoding: 'utf8',
      input: `set -euo pipefail\nnpm() { node "$SAVFOX_REVIEW_MOCK" "$@"; }; sleep() { return 0; };\n${script}`,
      env: { ...process.env, RELEASE_VERSION: '0.3.2', SAVFOX_REVIEW_LOG: log, SAVFOX_REVIEW_MOCK: mock, SAVFOX_REVIEW_PROPAGATED: String(propagated) },
    });
    const commands = fs.readFileSync(log, 'utf8').trim().split('\n').map(line => JSON.parse(line));
    const mainIndex = commands.findIndex(args => args[0] === 'publish' && args.at(-1) === './npm-packages/savfox');
    if (propagated) {
      assert.equal(result.status, 0, result.stderr);
      assert.equal(mainIndex, commands.length - 1);
      assert.equal(commands.filter(args => args[0] === 'view').length, require('../nodejs/platforms.json').length);
    } else {
      assert.notEqual(result.status, 0);
      assert.equal(mainIndex, -1);
    }
  });
}

test('release entry point checks sibling revisions before changing any Cargo file', t => {
  if (process.platform === 'win32') return t.skip('Unix executable and shell entry point');
  const base = temporary(t);
  const root = path.join(base, 'savfox-ai', 'savfox');
  const scripts = path.join(root, 'scripts');
  const sibling = path.join(base, 'arkret-org', 'garth');
  fs.mkdirSync(scripts, { recursive: true });
  fs.mkdirSync(sibling, { recursive: true });
  const git = (cwd, ...args) => {
    const result = spawnSync('git', ['-c', 'user.name=fixture', '-c', 'user.email=fixture@example.invalid',
      '-c', 'commit.gpgsign=false', '-c', 'core.hooksPath=/dev/null', ...args], { cwd, encoding: 'utf8' });
    assert.equal(result.status, 0, result.stderr);
    return result.stdout.trim();
  };
  for (const dir of [sibling, root]) {
    git(dir, 'init', '-q');
    fs.writeFileSync(path.join(dir, 'Cargo.toml'), '[workspace]\n');
  }
  git(sibling, 'add', '.');
  git(sibling, 'commit', '-qm', 'fixture');
  const revision = git(sibling, 'rev-parse', 'HEAD');
  fs.writeFileSync(path.join(scripts, 'arkret-sources.txt'), `garth ${revision}\n`);
  for (const file of ['release.sh', 'prepare-arkret.sh', 'prepare-release.py']) {
    fs.copyFileSync(path.join(repo, 'scripts', file), path.join(scripts, file));
  }
  git(root, 'add', '.');
  git(root, 'commit', '-qm', 'fixture');
  fs.appendFileSync(path.join(sibling, 'Cargo.toml'), '# local work\n');
  const result = spawnSync(path.join(scripts, 'release.sh'), ['patch'], {
    cwd: root, encoding: 'utf8', env: { ...process.env, PYTHON: python },
  });
  assert.ifError(result.error);
  assert.notEqual(result.status, 0);
  assert.match(result.stderr, /Local changes in .*garth/);
  assert.equal(git(root, 'status', '--porcelain'), '');
  assert.equal(fs.readFileSync(path.join(sibling, 'Cargo.toml'), 'utf8'), '[workspace]\n# local work\n');
});

test('Windows setup installs the standalone server from a clean build', () => {
  const dir = path.join(repo, 'packaging/windows');
  const script = fs.readFileSync(path.join(dir, 'savfox.iss'), 'utf8');
  const staged = new Set(['savfox-desktop.exe', 'savfox-server.exe', 'scope.txt']);
  for (const [, source] of script.matchAll(/^Source: "([^"]+)"/gm)) {
    if (source.startsWith('{#Stage}\\')) {
      assert.ok(staged.has(source.slice(9)), source);
    } else {
      assert.ok(fs.statSync(path.resolve(dir, ...source.split('\\'))).isFile(), source);
    }
  }
  assert.match(script, /Source: "\{#Stage\}\\savfox-server\.exe"; DestDir: "\{app\}"; Flags: ignoreversion/);
});

test('Desktop archives contain only the release pair and license on every platform', t => {
  const dir = temporary(t);
  const script = String.raw`
import hashlib, pathlib, runpy, sys, tarfile, zipfile
package = runpy.run_path(sys.argv[1])['package']
stage = pathlib.Path(sys.argv[2])
license = stage / 'LICENSE-APACHE'
license.write_bytes(b'license')
for suffix, ext in [('.exe', '.zip'), ('', '.tar.gz')]:
    for name in ['savfox-desktop', 'savfox-server']:
        (stage / (name + suffix)).write_bytes(name.encode())
    for desktop in [True, False]:
        archive = stage / ('test' + ext)
        package(stage, archive, desktop, license)
        expected = (['savfox-desktop', 'savfox-server'] if desktop else ['savfox-server'])
        expected = [n + suffix for n in expected] + ['LICENSE-APACHE']
        server = expected[-2]
        if suffix:
            with zipfile.ZipFile(archive) as z:
                assert z.namelist() == expected
                assert z.read(server) == b'savfox-server'
        else:
            with tarfile.open(archive) as t:
                assert t.getnames() == expected
                assert all(f.isfile() for f in t)
                assert t.extractfile(server).read() == b'savfox-server'
        digest = hashlib.sha256(archive.read_bytes()).hexdigest()
        assert pathlib.Path(str(archive)+'.sha256').read_text().strip() == digest+'  '+archive.name
license.write_bytes(bytes(65537))
try:
    package(stage, archive, True, license)
except ValueError as error:
    assert 'LICENSE-APACHE' in str(error)
else:
    raise AssertionError('Oversized license accepted')
`;
  const result = spawnSync(python, ['-I', '-c', script, path.join(repo, 'scripts/package-server.py'), dir], { encoding: 'utf8' });
  assert.equal(result.status, 0, result.stderr);
});
