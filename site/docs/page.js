// Everything here is extra: without it the pages, the menu and all links still work.
const up = document.body.dataset.up;

// ---- copy buttons ----
const said = document.createElement('p');
said.className = 'said';
said.setAttribute('role', 'status');
document.body.append(said);
for (const box of document.querySelectorAll('.code')) {
  const b = document.createElement('button');
  b.type = 'button';
  b.className = 'copy';
  b.textContent = 'Copy';
  b.addEventListener('click', async () => {
    const code = box.querySelector('code');
    try { await navigator.clipboard.writeText(code.textContent); b.textContent = 'Copied'; } catch { getSelection().selectAllChildren(code); b.textContent = 'Selected'; }
    said.textContent = b.textContent;
    setTimeout(() => { b.textContent = 'Copy'; said.textContent = ''; }, 2000);
  });
  box.append(b);
}

// ---- light and dark ----
const button = document.querySelector('.theme');
const system = matchMedia('(prefers-color-scheme: dark)');
const root = document.documentElement;
function show() {
  const dark = root.dataset.theme ? root.dataset.theme === 'dark' : system.matches;
  button.textContent = dark ? 'Light' : 'Dark';
  button.setAttribute('aria-label', `Use the ${dark ? 'light' : 'dark'} theme`);
  // <picture> only knows the system's choice, so tell it about this one.
  for (const s of document.querySelectorAll('picture source')) {
    s.dataset.media ??= s.media;
    if (root.dataset.theme) s.media = s.dataset.media.replace(/\(prefers-color-scheme: ?dark\)/, dark ? '(min-width: 0)' : '(max-width: 0)');
  }
}
button.hidden = false;
button.addEventListener('click', () => {
  root.dataset.theme = button.textContent.toLowerCase();
  try { localStorage.setItem('theme', root.dataset.theme); } catch { /* lasts for this page only */ }
  show();
});
system.addEventListener('change', show);
show();

// ---- the menu keeps the current page in sight ----
document.querySelector('nav [aria-current]')?.scrollIntoView({ block: 'nearest' });

// ---- "On this page" follows the reading ----
const marks = new Map([...document.querySelectorAll('.toc a')].map((a) => [decodeURIComponent(a.hash.slice(1)), a]));
if (marks.size) {
  const heads = [...document.querySelectorAll('article h2, article h3')].filter((h) => marks.has(h.id));
  let waiting = false;
  const follow = () => {
    waiting = false;
    const now = heads.filter((h) => h.getBoundingClientRect().top < 140).at(-1) ?? heads[0];
    for (const [id, a] of marks) a.toggleAttribute('data-now', id === now?.id);
  };
  addEventListener('scroll', () => { if (!waiting) { waiting = true; requestAnimationFrame(follow); } }, { passive: true });
  follow();
}

// ---- search ----
let index;
const load = () => (index ??= fetch(`${up}assets/search.json`).then((r) => r.json()).then((all) => all.map((s) => ({ ...s, t: s.title.toLowerCase(), h: s.heading.toLowerCase(), x: s.text.toLowerCase() }))).catch((e) => { index = undefined; throw e; }));
const SMALL = new Set('a an and are at be can do does for from get how i in is it me my of on or our so that the this to was we what when where which why will with you your'.split(' '));
const words = (q) => {
  const all = q.toLowerCase().split(/[^\p{L}\p{N}_.-]+/u).filter(Boolean);
  const telling = all.filter((w) => !SMALL.has(w));
  return telling.length ? telling : all;
};

function rank(all, query) {
  const wanted = words(query);
  if (!wanted.length) return [];
  const whole = query.trim().toLowerCase();
  const found = [];
  for (const s of all) {
    let score = 0;
    let hit = 0;
    for (const w of wanted) {
      const starts = (text) => new RegExp(`(^|[^\\p{L}\\p{N}])${w.replace(/[.*+?^${}()|[\]\\]/g, '\\$&')}`, 'u').test(text);
      const n = (s.h.includes(w) ? (starts(s.h) ? 12 : 5) : 0) + (s.t.includes(w) ? (starts(s.t) ? 6 : 3) : 0) + (s.x.includes(w) ? (starts(s.x) ? 3 : 1) : 0);
      score += n;
      hit += n > 0;
    }
    // A question rarely has only words of the page: most of them are enough, all of them are better.
    if (hit < Math.ceil(wanted.length * 0.6)) continue;
    score *= (hit / wanted.length) ** 2;
    if (s.h.includes(whole)) score += 12;
    if (wanted.length > 1 && s.x.includes(whole)) score += 10;
    if (!s.heading) score += 2;
    if (/^reference\/(api|policy)/.test(s.page)) score /= 3;
    found.push({ s, score });
  }
  return found.sort((a, b) => b.score - a.score).slice(0, 12).map((f) => f.s);
}

const dialog = document.createElement('dialog');
dialog.className = 'search';
dialog.setAttribute('aria-label', 'Search the docs');
dialog.innerHTML = `<div class="ask"><input type="search" role="combobox" aria-expanded="false" aria-controls="hits" aria-autocomplete="list" aria-label="Search the docs" placeholder="A question, a command or a message of preci" autocomplete="off" spellcheck="false" enterkeyhint="go"><button type="button">Close</button></div><ul id="hits" role="listbox" aria-label="Results"></ul><p role="status"></p>`;
document.body.append(dialog);
const input = dialog.querySelector('input');
const hits = dialog.querySelector('ul');
const status = dialog.querySelector('[role=status]');
let at = -1;

function pick(n) {
  const all = [...hits.querySelectorAll('a')];
  at = all.length ? (n + all.length) % all.length : -1;
  all.forEach((a, i) => a.setAttribute('aria-selected', String(i === at)));
  if (at >= 0) { input.setAttribute('aria-activedescendant', all[at].id); all[at].scrollIntoView({ block: 'nearest' }); } else input.removeAttribute('aria-activedescendant');
}

/** The words around the first match, with the matches marked. No HTML from the index is ever parsed. */
function excerpt(s, query) {
  const wanted = words(query);
  const p = document.createElement('span');
  p.className = 'text';
  const whole = s.x.indexOf(query.trim().toLowerCase());
  const first = whole >= 0 ? whole : Math.min(...wanted.map((w) => s.x.indexOf(w)).filter((i) => i >= 0), Infinity);
  const from = Number.isFinite(first) ? Math.max(0, s.text.lastIndexOf(' ', Math.max(0, first - 40)) + 1) : 0;
  const text = (from ? '… ' : '') + s.text.slice(from, from + 160);
  const re = new RegExp(`(${wanted.map((w) => w.replace(/[.*+?^${}()|[\]\\]/g, '\\$&')).join('|')})`, 'giu');
  text.split(re).forEach((part, i) => { if (i % 2) { const m = document.createElement('mark'); m.textContent = part; p.append(m); } else p.append(part); });
  return p;
}

async function look() {
  const query = input.value;
  let found;
  try { found = rank(await load(), query); } catch { status.textContent = 'The search could not be loaded. Check your connection.'; return; }
  if (query !== input.value) return;
  hits.replaceChildren(...found.map((s, i) => {
    const li = document.createElement('li');
    li.setAttribute('role', 'presentation');
    const a = document.createElement('a');
    a.id = `hit-${i}`;
    a.setAttribute('role', 'option');
    a.href = `${up}${s.page}${s.id ? `#${s.id}` : ''}`;
    a.tabIndex = -1;
    const name = document.createElement('strong');
    name.textContent = s.heading || s.title;
    a.append(name);
    if (s.heading) { const where = document.createElement('span'); where.className = 'where'; where.textContent = s.title; a.append(where); }
    a.append(excerpt(s, query));
    li.append(a);
    return li;
  }));
  input.setAttribute('aria-expanded', String(found.length > 0));
  const asked = words(query).length > 0;
  status.textContent = !asked ? '' : found.length ? `${found.length} result${found.length === 1 ? '' : 's'}` : 'Nothing found. Try fewer words, or one word of the message.';
  pick(found.length ? 0 : -1);
}
input.addEventListener('input', look);
input.addEventListener('keydown', (e) => {
  if (e.key === 'ArrowDown') { e.preventDefault(); pick(at + 1); }
  if (e.key === 'ArrowUp') { e.preventDefault(); pick(at - 1); }
  if (e.key === 'Enter' && at >= 0) { e.preventDefault(); hits.children[at].querySelector('a').click(); }
});
hits.addEventListener('click', (e) => { if (e.target.closest('a')) dialog.close(); });
dialog.querySelector('button').addEventListener('click', () => dialog.close());
dialog.addEventListener('click', (e) => { if (e.target === dialog) dialog.close(); });

const find = document.querySelector('.find');
const open = () => { if (!dialog.open) { dialog.showModal(); input.select(); load().catch(() => {}); } };
find.hidden = false;
find.addEventListener('click', open);
addEventListener('keydown', (e) => {
  const typing = /^(input|textarea|select)$/i.test(e.target.tagName) || e.target.isContentEditable;
  if ((e.key === '/' && !typing && !e.ctrlKey && !e.metaKey && !e.altKey) || (e.key.toLowerCase() === 'k' && (e.ctrlKey || e.metaKey))) { e.preventDefault(); open(); }
});
