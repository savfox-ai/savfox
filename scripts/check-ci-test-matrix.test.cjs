const assert = require('node:assert/strict');
const path = require('node:path');
const test = require('node:test');
const { missingTargetedPackages, missingFeatureChecks, missingAuditCheck } = require('./check-ci-test-matrix.cjs');
const root = path.resolve('matrix-fixture');
const packages = ['common', 'core'].map(name => ({ name: `savfox-${name}`, manifest_path: path.join(root, 'crates', name, 'Cargo.toml') }));
const workflow = `jobs:
  changes:
    excluded: '!crates/{common,core}/**'
  test-targeted:
    steps:
      - run: cargo build -p savfox-common
      - run: cargo nextest run -p savfox-core
  coverage:
    steps:
      - run: cargo test -p savfox-common
`;
test('dependency compilation and a later coverage job do not count as targeted tests', () => {
  assert.deepEqual(missingTargetedPackages(workflow, packages, root), ['savfox-common']);
});
test('targeted common tests close the exclusion gap for LF and CRLF workflows', () => {
  const fixed = workflow.replace('run -p savfox-core', 'run -p savfox-core -p savfox-common');
  for (const content of [fixed, fixed.replaceAll('\n', '\r\n')]) assert.deepEqual(missingTargetedPackages(content, packages, root), []);
});
test('unknown excluded packages fail the coverage mapping check', () => {
  assert.throws(() => missingTargetedPackages(workflow.replace('{common,core}', '{common,core,new-crate}'), packages, root), /no workspace package/);
});

test('common feature-gated tests must be explicitly enabled in their test command', () => {
  const featurePackages = packages.map(pkg => pkg.name === 'savfox-common' ? { ...pkg, features: { elapsed: [] } } : pkg);
  const fixed = workflow.replace('run -p savfox-core', 'run -p savfox-core -p savfox-common');
  assert.deepEqual(missingTargetedPackages(fixed, featurePackages, root), ['savfox-common (--all-features)']);
  assert.deepEqual(missingTargetedPackages(fixed.replace('run -p savfox-core -p savfox-common', 'run -p savfox-core -p savfox-common --all-features'), featurePackages, root), []);
});

test('default-feature commands do not cover optional Gateway features or all-feature Clippy', () => {
  const optionalPackages = ['savfox-server', 'savfox-server-protocol', 'savfox-channels'].map(name => ({ name, features: { arkret: [] } }));
  const base = `jobs:
  clippy:
    steps:
      - run: cargo clippy --workspace --all-targets -- -D warnings
  test-targeted:
    steps:
      - run: cargo nextest run -p savfox-server -p savfox-server-protocol -p savfox-channels
  coverage:
    steps:
      - run: cargo test -p savfox-server -p savfox-server-protocol -p savfox-channels --all-features
`;
  assert.deepEqual(missingFeatureChecks(base, optionalPackages), [
    'workspace Clippy (--all-targets --all-features)',
    ...optionalPackages.map(pkg => `${pkg.name} (--all-features)`),
  ]);
  const fixed = base.replace('--all-targets --', '--all-targets --all-features --')
    .replace('run -p savfox-server', 'run --all-features -p savfox-server');
  for (const content of [fixed, fixed.replaceAll('\n', '\r\n')]) assert.deepEqual(missingFeatureChecks(content, optionalPackages), []);
  const partial = fixed.replace('run --all-features -p savfox-server -p savfox-server-protocol -p savfox-channels', 'run --all-features -p savfox-server -p savfox-server-protocol');
  assert.deepEqual(missingFeatureChecks(partial, optionalPackages), ['savfox-channels (--all-features)']);
});

test('advisory audit must fail on new warnings in its own job', () => {
  const base = `jobs:
  audit:
    steps:
      - run: cargo audit
  licenses:
    steps:
      - run: cargo audit --deny warnings
`;
  assert.deepEqual(missingAuditCheck(base), ['advisory audit (--deny warnings)']);
  for (const command of ['cargo audit --deny warnings', 'cargo audit --deny=warnings']) {
    const fixed = base.replace('run: cargo audit\n', `run: ${command}\n`);
    for (const content of [fixed, fixed.replaceAll('\n', '\r\n')]) assert.deepEqual(missingAuditCheck(content), []);
  }
});

test('shared changes run both consumers, server-only changes skip native Web tests', () => {
  const { missingGatewayChecks } = require('./check-ci-test-matrix.cjs');
  const ci = require('node:fs').readFileSync(path.join(__dirname, '../.github/workflows/ci.yml'), 'utf8');
  assert.deepEqual(missingGatewayChecks(ci), []);
  const web = ci.indexOf('            web:');
  const changeWeb = (from, to) => ci.slice(0, web) + ci.slice(web).replace(from, to);
  assert.deepEqual(missingGatewayChecks(changeWeb('server-protocol/**', 'other/**')), ['server-protocol -> web tests missing']);
  assert.ok(missingGatewayChecks(changeWeb('channel-contract/**', 'other/**')).includes('channel-contract -> web tests missing'));
  assert.ok(missingGatewayChecks(changeWeb('ui/**', 'other/**')).includes('ui -> web build missing'));
  assert.ok(missingGatewayChecks(changeWeb('ui/**', 'server/**')).includes('server -> web tests unexpected'));
});

test('Arkret must run on cross-platform workers and ship in both binary builds', () => {
  const { missingArkretChecks } = require('./check-ci-test-matrix.cjs');
  const build = '    - run: cargo build --locked --release --bin savfox --features savfox-cli/arkret';
  const cross = '  test-cross-platform:\n    - run: cargo nextest run --workspace --features savfox-server/arkret,savfox-channels/arkret\n';
  const ci = cross + '  release:\n' + build;
  assert.deepEqual(missingArkretChecks(ci, build), []);
  assert.deepEqual(missingArkretChecks(ci.replace('test-cross-platform', 'test-targeted'), build), ['cross-platform Arkret tests']);
  assert.deepEqual(missingArkretChecks(ci, build.split(' --features')[0]), ['release Arkret binary']);
  assert.deepEqual(missingArkretChecks(cross, build), ['ci Arkret binary']);
});
