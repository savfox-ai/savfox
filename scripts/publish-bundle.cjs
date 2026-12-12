const fs = require('node:fs');
const path = require('node:path');

// Stage on the same volume. Keep the old directory intact until all files
// are present, and restore it if the final rename fails.
function publishBundle(destination, ready, populate) {
  const parent = path.dirname(destination);
  if (!path.isAbsolute(destination) || parent === destination) throw new Error('Invalid bundle directory');
  fs.mkdirSync(parent, { recursive: true });
  const backup = destination + '-previous';
  if (fs.existsSync(backup) && !fs.existsSync(destination)) fs.renameSync(backup, destination);
  const staging = fs.mkdtempSync(path.join(parent, '.bundle-'));
  const candidate = path.join(staging, 'next');
  try {
    populate(candidate);
    if (!ready(candidate)) throw new Error('Incomplete WASM bundle');
    if (fs.existsSync(backup)) {
      if (!ready(destination)) throw new Error('Cannot discard previous bundle while current is incomplete');
      fs.rmSync(backup, { recursive: true });
    }
    if (fs.existsSync(destination)) fs.renameSync(destination, backup);
    try {
      fs.renameSync(candidate, destination);
    } catch (error) {
      if (fs.existsSync(backup)) fs.renameSync(backup, destination);
      throw error;
    }
    fs.rmSync(backup, { recursive: true, force: true });
  } finally {
    fs.rmSync(staging, { recursive: true, force: true });
  }
}

module.exports = { publishBundle };
