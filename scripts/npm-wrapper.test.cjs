const assert = require('node:assert/strict');
const { spawn, spawnSync } = require('node:child_process');
const { once } = require('node:events');
const fs = require('node:fs');
const os = require('node:os');
const path = require('node:path');
const test = require('node:test');
const resolvePlatform = require('../nodejs/bin/platform.cjs');

function fixture(t, body) {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'savfox-wrapper-'));
  t.after(() => fs.rmSync(dir, { recursive: true, force: true }));
  const npm = path.resolve(__dirname, '../nodejs');
  fs.mkdirSync(path.join(dir, 'bin'));
  for (const file of ['package.json', 'platforms.json', 'bin/platform.cjs', 'bin/savfox.js']) {
    fs.copyFileSync(path.join(npm, file), path.join(dir, file));
  }
  const binary = path.join(dir, 'vendor', resolvePlatform().target, 'savfox', 'savfox');
  fs.mkdirSync(path.dirname(binary), { recursive: true });
  fs.writeFileSync(binary, '#!/bin/sh\n' + body + '\n', { mode: 0o755 });
  return path.join(dir, 'bin/savfox.js');
}

const skip = process.platform === 'win32';
for (const [body, status, signal] of [
  ['exit 0', 0, null], ['exit 7', 7, null], ['kill -TERM $$', null, 'SIGTERM'],
]) {
  test('npm wrapper preserves ' + body, {skip}, t => {
    const child = spawnSync(process.execPath, [fixture(t, body)], {timeout: 5000});
    assert.ifError(child.error);
    assert.deepEqual([child.status, child.signal], [status, signal]);
  });
}

test('npm wrapper forwards a second signal after the child handles the first', {skip, timeout: 8000}, async t => {
  const wrapper = fixture(t, 'trap "echo handled" INT\necho ready\nfor i in 1 2 3 4 5 6 7 8 9 10; do sleep 0.2; done');
  const child = spawn(process.execPath, [wrapper]);
  t.after(() => { if (child.exitCode === null && !child.signalCode) child.kill('SIGTERM'); });
  const exited = once(child, 'exit');
  await once(child.stdout, 'data');
  child.kill('SIGINT');
  await once(child.stdout, 'data');
  child.kill('SIGTERM');
  assert.deepEqual(await exited, [null, 'SIGTERM']);
});
