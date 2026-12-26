const assert = require('node:assert/strict');
const test = require('node:test');
const { checks, checkTree } = require('./check-crate-boundaries.cjs');

test('default utils graph excludes optional image, PTY and test dependencies', () => {
  const policy = checks.find(([pkg, flags]) => pkg === 'savfox-utils' && flags.length === 0);
  const clean = 'savfox-utils v0.3.1\nserde v1.0.0\n';
  assert.equal(checkTree(policy, clean), 'savfox-utils');
  for (const dep of ['image', 'portable-pty', 'assert_cmd', 'runfiles']) {
    assert.throws(() => checkTree(policy, clean + dep + ' v1.0.0 (*)\n'), {
      message: 'savfox-utils pulls in ' + dep,
    });
  }
});
