const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const test = require('node:test');

test('Chinese channel overview links each guide and prefers existing translations', () => {
  const docs = path.resolve(__dirname, '../docs');
  const overview = fs.readFileSync(path.join(docs, 'zh/concepts/channels.md'), 'utf8');
  const links = new Set([...overview.matchAll(/\]\(((?:\.\.\/)+(?:(?:en|zh)\/)?channels\/[^)]+\.md)\)/g)]
    .map(([, link]) => path.resolve(docs, 'zh/concepts', link)));
  for (const link of links) assert.ok(fs.statSync(link).isFile(), link);
  for (const name of fs.readdirSync(path.join(docs, 'en/channels'))) {
    if (!name.endsWith('.md')) continue;
    const translated = path.join(docs, 'zh/channels', name);
    const target = fs.existsSync(translated) ? translated : path.join(docs, 'en/channels', name);
    assert.ok(links.has(target), 'Missing channel guide link to ' + target);
  }
});
