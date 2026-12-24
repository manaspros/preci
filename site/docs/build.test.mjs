import assert from 'node:assert/strict';
import { existsSync, readFileSync, readdirSync } from 'node:fs';
import { dirname, join, resolve } from 'node:path';
import { fileURLToPath } from 'node:url';
import { test } from 'node:test';
import { build, colour, menu, plain, slug } from './build.mjs';

const ROOT = resolve(dirname(fileURLToPath(import.meta.url)), '../..');

test('anchors are the ones GitHub gives', () => {
  assert.equal(slug('Something is wrong in .preci.yml'), 'something-is-wrong-in-preciyml');
  assert.equal(slug('org, team & repo'), 'org-team--repo');
  assert.equal(slug(plain('A check (`checks.<name>`)')), 'a-check-checksname');
  assert.equal(plain('**b** ``x `y` z`` <br>[l](m)'), 'b x `y` z l');
  const seen = new Map();
  assert.deepEqual(['host', 'host'].map((h) => slug(h, seen)), ['host', 'host-1']);
});

test('the menu comes from the start page', () => {
  assert.deepEqual(menu('intro\n- [no](no.md)\n\n## Start\n\n- [`a` b](x/a.md): what\n  you get\n- [out](https://x.y)\n'), [
    { title: 'Start', pages: [{ title: 'a b', path: 'x/a.md', about: 'what you get' }] },
  ]);
});

test('code is escaped, also where it gets colour', () => {
  assert.equal(colour('a < b # <i>', 'sh'), 'a &lt; b <i># &lt;i&gt;</i>');
  assert.equal(colour('run: "<x>"', 'yaml'), '<b>run</b>: &quot;&lt;x&gt;&quot;');
});

// A page that quotes a message nobody prints any more sends people the wrong way.
test('every message in docs/troubleshooting.md is in the code', () => {
  const sources = (dir) => readdirSync(dir, { withFileTypes: true }).flatMap((e) => {
    const full = join(dir, e.name);
    if (e.isDirectory()) return e.name === 'tests' || e.name === 'target' ? [] : sources(full);
    return e.name.endsWith('.rs') ? [readFileSync(full, 'utf8')] : [];
  });
  // Texts in Rust run over several lines with a `\`, and have quotes escaped.
  const code = sources(join(ROOT, 'crates')).join('\n').replace(/\\\r?\n\s*/g, '').replaceAll('\\"', '"');
  const page = readFileSync(join(ROOT, 'docs/troubleshooting.md'), 'utf8').replaceAll('\r\n', '\n');
  const quoted = [
    ...[...page.matchAll(/^### (`.*`)$/gm)].map((m) => m[1]),
    ...page.split('\n').filter((l) => /^\| `/.test(l)).map((l) => l.split(' | ')[0].slice(2)),
  ].map((t) => (t.startsWith('``') ? t.replace(/^`` ?| ?``$/g, '') : t.slice(1, -1)));
  assert.ok(quoted.length > 40, `only ${quoted.length} messages found`);
  const missing = quoted.filter((text) => text.split(/<[^>]*>/).map((p) => p.trim()).filter((p) => p.length > 3).some((p) => !code.includes(p)));
  assert.deepEqual(missing, []);
});

test('the plain files have no link that leads nowhere', () => {
  build();
  const out = join(ROOT, 'target/site/docs');
  for (const file of readdirSync(out, { recursive: true }).map(String).filter((f) => f.endsWith('.md'))) {
    for (const [, href] of readFileSync(join(out, file), 'utf8').matchAll(/\]\((?![a-z]+:|#)([^)\s#]+)[^)]*\)/gi)) {
      assert.ok(existsSync(join(out, file, '..', href)), `${file}: ${href}`);
    }
  }
});
