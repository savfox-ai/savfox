const assert = require('node:assert/strict');
const fs = require('node:fs');
const os = require('node:os');
const path = require('node:path');
const test = require('node:test');
const { publishBundle } = require('./publish-bundle.cjs');

test('partial copies and failed validation leave the previous HTML and WASM together', t => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'bundle-test-'));
  t.after(() => fs.rmSync(root, { recursive: true, force: true }));
  const destination = path.join(root, 'static');
  const files = ['index.html', 'app.wasm'];
  const ready = dir => files.every(name => fs.existsSync(path.join(dir, name)));
  const publish = version => publishBundle(destination, ready, stage => {
    fs.mkdirSync(stage);
    for (const name of files) fs.writeFileSync(path.join(stage, name), version);
  });
  const versions = () => files.map(name => fs.readFileSync(path.join(destination, name), 'utf8'));
  publish('old');
  for (const fail of [true, false]) {
    assert.throws(() => publishBundle(destination, ready, stage => {
      fs.mkdirSync(stage);
      fs.writeFileSync(path.join(stage, 'index.html'), 'partial');
      if (fail) throw new Error('copy failed');
    }), fail ? /copy failed/ : /Incomplete/);
    assert.deepEqual(versions(), ['old', 'old']);
  }
  fs.renameSync(destination, destination + '-previous');
  assert.throws(() => publishBundle(destination, ready, () => { throw new Error('interrupted'); }));
  assert.deepEqual(versions(), ['old', 'old']);
  publish('new');
  assert.deepEqual(versions(), ['new', 'new']);
  assert.deepEqual(fs.readdirSync(root), ['static']);
});
