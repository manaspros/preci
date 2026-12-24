// Builds https://preci.manaschoudhary.dev from this repo into target/site: the files in site/ as they
// are, and docs/**/*.md as web pages under /docs/.
//
//   npm start --prefix site/docs        build, then serve on http://localhost:4000 and rebuild on change
//   npm run build --prefix site/docs    build only. Fails on a dead link, a dead anchor or a lost page
//
// docs/README.md is the start page and also the menu: each `## ` heading is a group, each
// `- [Title](page.md): what you get` below it is an entry. A page that isn't listed there fails the build.
// The Markdown stays plain GitHub Markdown, so GitHub and the website show the same text.
import { cpSync, existsSync, mkdirSync, readFileSync, readdirSync, rmSync, statSync, watch, writeFileSync } from 'node:fs';
import { createServer } from 'node:http';
import { dirname, extname, join, posix, relative, resolve } from 'node:path';
import { fileURLToPath, pathToFileURL } from 'node:url';
import { Marked } from 'marked';

const HERE = dirname(fileURLToPath(import.meta.url));
const ROOT = resolve(HERE, '../..');
// The preview and the tests have folders of their own, so that a build beside them clears nothing they use.
const AS_PROGRAM = import.meta.url === pathToFileURL(process.argv[1] ?? '').href;
export const OUT = join(ROOT, !AS_PROGRAM ? 'target/site-test' : process.argv.includes('--serve') ? 'target/site-preview' : 'target/site');
const SITE = 'https://preci.manaschoudhary.dev';
const REPO = 'https://github.com/manaspros/preci';
// In the repo, but not for people who use preci.
const NOT_ON_THE_SITE = ['design/'];

export const escape = (s) => s.replace(/&/g, '&amp;').replace(/</g, '&lt;').replace(/>/g, '&gt;').replace(/"/g, '&quot;');

/** The anchor GitHub gives a heading. `seen` counts repeated ones on a page. */
export function slug(text, seen = new Map()) {
  const base = text.trim().toLowerCase().replace(/[^\p{L}\p{N}\p{M}_\- ]/gu, '').replace(/ /g, '-');
  const n = seen.get(base) ?? 0;
  seen.set(base, n + 1);
  return n ? `${base}-${n}` : base;
}

/** What a reader sees of inline Markdown, without the markup. */
export const plain = (md) => md
  .replace(/!\[[^\]]*\]\([^)]*\)/g, '')
  .replace(/\[([^\]]*)\]\([^)]*\)/g, '$1')
  // Code keeps its `<name>`. Outside of code that is a tag.
  .split(/(``.+?``|`[^`]+`)/)
  .map((part, i) => (i % 2
    ? part.replace(/^(`+) ?(.*?) ?\1$/, '$2')
    : part.replace(/<[a-z/][^>]*>/gi, '').replace(/\*\*/g, '').replace(/\\([|_*`\\])/g, '$1')))
  .join('');

/** The menu, read from docs/README.md. */
export function menu(readme) {
  const groups = [];
  for (const line of readme.split('\n').map((l, i, all) => (/^\s{2,}\S/.test(all[i + 1] ?? '') && /^- \[/.test(l) ? `${l} ${all[i + 1].trim()}` : l))) {
    const heading = /^## (.+)$/.exec(line);
    if (heading) groups.push({ title: heading[1], pages: [] });
    const entry = /^- \[(.+?)\]\(([^)#]+\.md)\)(?:: (.*))?$/.exec(line);
    if (entry && groups.length) groups.at(-1).pages.push({ title: plain(entry[1]), path: entry[2], about: plain(entry[3] ?? '') });
  }
  return groups.filter((g) => g.pages.length);
}

/** `agents/codex.md` is served at `agents/codex/`, and docs/README.md at the top. */
const address = (path) => (path === 'README.md' ? '' : path.replace(/\.md$/, '/'));

function markdownFiles(dir, base = dir) {
  return readdirSync(dir, { withFileTypes: true }).flatMap((e) => {
    const full = join(dir, e.name);
    if (e.isDirectory()) return markdownFiles(full, base);
    return e.name.endsWith('.md') ? [relative(base, full).replaceAll('\\', '/')] : [];
  });
}

/** Just enough colour to read a block: comments, YAML keys, and preci's own marks. */
export function colour(code, lang) {
  const html = escape(code);
  if (lang === 'sh') return html.replace(/(^|\s)(#.*)$/gm, '$1<i>$2</i>');
  if (lang === 'yaml') return html.replace(/(^|\s)(#.*)$/gm, '$1<i>$2</i>').replace(/^(\s*(?:- )?)([\w.-]+)(?=:(?:\s|$))/gm, '$1<b>$2</b>');
  if (lang === 'text') return html.replace(/✗|NOT CHECKED|\bNEW\b/g, '<em>$&</em>').replace(/✓/g, '<b>$&</b>');
  return html;
}

const KIND = { sh: 'Command', yaml: 'YAML', json: 'JSON', text: 'Text', powershell: 'PowerShell' };

export function build() {
  const problems = [];
  const docs = join(ROOT, 'docs');
  const read = (path) => readFileSync(join(docs, path), 'utf8').replaceAll('\r\n', '\n');
  const paths = markdownFiles(docs).filter((p) => !NOT_ON_THE_SITE.some((d) => p.startsWith(d)));
  const groups = menu(read('README.md'));
  const listed = groups.flatMap((g) => g.pages);
  for (const p of listed) if (!paths.includes(p.path)) problems.push(`docs/README.md lists ${p.path}, which doesn't exist`);
  for (const p of paths) if (p !== 'README.md' && !listed.some((l) => l.path === p)) problems.push(`docs/${p} isn't listed in docs/README.md`);

  // Every anchor first, so that links can be checked while the pages are made.
  const anchors = new Map();
  const headings = (md) => {
    const seen = new Map();
    return new Marked().lexer(md).filter((t) => t.type === 'heading').map((t) => ({ depth: t.depth, text: plain(t.text), id: slug(plain(t.text), seen) }));
  };
  for (const p of paths) anchors.set(p, headings(read(p)));
  for (const f of ['README.md', 'CONTRIBUTING.md', 'SECURITY.md']) {
    for (const [, target] of readFileSync(join(ROOT, f), 'utf8').matchAll(/\]\((docs\/[^)\s]+)\)/g)) checkLink(f, target, '..');
  }

  function checkLink(from, href, base = dirname(from)) {
    const [file, anchor] = href.split('#');
    const target = file ? posix.normalize(posix.join(base === '..' ? '..' : base.replaceAll('\\', '/'), file)) : from;
    if (!existsSync(join(docs, target))) return problems.push(`${from}: ${href} doesn't exist`), target;
    if (anchor && anchors.has(target.replace(/^\.\.\/docs\//, '')) && !anchors.get(target.replace(/^\.\.\/docs\//, '')).some((h) => h.id === anchor)) {
      problems.push(`${from}: there is no heading #${anchor} in ${file || from}`);
    }
    return target;
  }

  rmSync(OUT, { recursive: true, force: true });
  mkdirSync(join(OUT, 'docs/assets'), { recursive: true });
  for (const f of readdirSync(join(ROOT, 'site'), { withFileTypes: true })) if (f.isFile()) cpSync(join(ROOT, 'site', f.name), join(OUT, f.name));
  for (const f of readdirSync(join(docs, 'assets'))) {
    cpSync(join(docs, 'assets', f), join(OUT, 'docs/assets', f));
    if (f.startsWith('hero-')) cpSync(join(docs, 'assets', f), join(OUT, f)); // the front page shows it
  }
  for (const f of ['page.css', 'page.js', 'theme.js', 'archivo-wide.woff2', 'archivo-OFL.txt']) cpSync(join(HERE, f), join(OUT, 'docs/assets', f));

  const search = [];
  const pages = [{ path: 'README.md', title: 'preci docs', about: '' }, ...listed.filter((p) => paths.includes(p.path))];
  for (const page of pages) {
    const { path } = page;
    const md = read(path);
    const up = '../'.repeat(address(path).split('/').length - 1) || './';
    const seen = new Map();
    let section = { page: address(path), title: page.title, heading: '', id: '', text: '' };
    search.push(section);
    const heard = (text) => { section.text += ` ${plain(text)}`; };

    const link = (href) => {
      if (/^[a-z]+:/i.test(href)) return href;
      const target = checkLink(path, href);
      const anchor = href.includes('#') ? `#${href.split('#')[1]}` : '';
      if (href.startsWith('#')) return href;
      if (paths.includes(target)) return `${up}${address(target)}${anchor}`;
      if (target.startsWith('../')) return `${REPO}/blob/main/${target.slice(3)}${anchor}`;
      return NOT_ON_THE_SITE.some((d) => target.startsWith(d)) ? `${REPO}/blob/main/docs/${target}${anchor}` : `${up}${target}`;
    };
    // Pictures in <picture> are plain HTML in the Markdown.
    const inHtml = (html) => html.replace(/\b(src|srcset)="((?!https?:|data:)[^"]+)"/g, (_, a, href) => `${a}="${link(href)}"`);

    let last = 0;
    const marked = new Marked({
      gfm: true,
      renderer: {
        heading({ tokens, depth, text }) {
          const id = slug(plain(text), seen);
          const inner = this.parser.parseInline(tokens);
          // The generated reference jumps from h2 to h6. A screen reader expects no gap.
          const level = Math.min(depth, last + 1);
          last = level;
          if (depth === 1) return `<h1>${inner}</h1>\n`;
          section = { page: address(path), title: page.title, heading: plain(text), id, text: '' };
          search.push(section);
          return `<h${level} id="${id}">${inner}<a class="here" href="#${id}" aria-label="Link to ${escape(plain(text))}"></a></h${level}>\n`;
        },
        paragraph({ tokens, text }) { heard(text); return `<p>${this.parser.parseInline(tokens)}</p>\n`; },
        text(token) {
          if (token.tokens) { heard(token.text); return this.parser.parseInline(token.tokens); }
          return token.escaped ? token.text : escape(token.text);
        },
        code({ text, lang }) {
          const kind = (lang ?? 'text').split(' ')[0];
          heard(text);
          return `<div class="code ${escape(kind)}"><pre tabindex="0" role="group" aria-label="${KIND[kind] ?? 'Code'}"><code>${colour(text, kind)}</code></pre></div>\n`;
        },
        table({ header, rows, align }) {
          const cell = (tag) => (c, i) => `<${tag}${tag === 'th' ? ' scope="col"' : ''}${align[i] ? ` class="${align[i]}"` : ''}>${this.parser.parseInline(c.tokens)}</${tag}>`;
          for (const row of rows) heard(row.map((c) => c.text).join(' '));
          return `<div class="table" tabindex="0" role="group" aria-label="Table"><table><thead><tr>${header.map(cell('th')).join('')}</tr></thead><tbody>${rows.map((r) => `<tr>${r.map(cell('td')).join('')}</tr>`).join('')}</tbody></table></div>\n`;
        },
        link({ href, tokens }) { return `<a href="${escape(link(href))}">${this.parser.parseInline(tokens)}</a>`; },
        image({ href, text }) { return `<img src="${escape(link(href))}" alt="${escape(text)}">`; },
        // Comments carry the run markers. No reader needs them.
        html({ text }) { return /^\s*<!--[\s\S]*?-->\s*$/.test(text) ? '' : inHtml(text); },
      },
    });
    const body = marked.parse(md);
    const tokens = new Marked().lexer(md);
    const first = tokens.find((t) => t.type === 'paragraph');
    const about = page.about || plain(first?.text ?? '').replace(/\s+/g, ' ');
    const h1 = plain(tokens.find((t) => t.type === 'heading' && t.depth === 1)?.text ?? page.title);
    if (!tokens.some((t) => t.type === 'heading' && t.depth === 1)) problems.push(`docs/${path} has no title`);
    const dir = join(OUT, 'docs', address(path));
    mkdirSync(dir, { recursive: true });
    writeFileSync(join(dir, 'index.html'), html({ path, up, body, about, title: h1, groups, toc: anchors.get(path).filter((h) => h.depth === 2 || (h.depth === 3 && !/^(reference\/|troubleshooting)/.test(path))) }));

    // The same page for agents: no markers, and links that work from the website.
    const text = md.replace(/^<!--.*?-->\n+/gms, '').replace(/\]\(((?!https?:|#)[^)\s]+)\)/g, (all, href) => {
      const target = posix.normalize(posix.join(dirname(path), href.split('#')[0]));
      return target.startsWith('../') ? `](${REPO}/blob/main/${target.slice(3)})` : NOT_ON_THE_SITE.some((d) => target.startsWith(d)) ? `](${REPO}/blob/main/docs/${target})` : all;
    });
    const raw = join(OUT, 'docs', path === 'README.md' ? 'index.md' : path);
    mkdirSync(dirname(raw), { recursive: true });
    writeFileSync(raw, text);
    if (path === 'README.md') writeFileSync(join(OUT, 'docs/README.md'), text); // pages link to it by this name
  }

  writeFileSync(join(OUT, 'docs/assets/search.json'), JSON.stringify(search.map((s) => ({ ...s, text: s.text.replace(/\s+/g, ' ').trim() }))));
  writeFileSync(join(OUT, 'llms.txt'), llms(groups));
  writeFileSync(join(OUT, 'sitemap.xml'), `<?xml version="1.0" encoding="UTF-8"?>\n<urlset xmlns="http://www.sitemaps.org/schemas/sitemap/0.9">\n${['', ...pages.map((p) => `docs/${address(p.path)}`)].map((p) => `<url><loc>${SITE}/${p}</loc></url>`).join('\n')}\n</urlset>\n`);
  writeFileSync(join(OUT, '404.html'), notFound());
  return { problems, count: pages.length };
}

const llms = (groups) => `# preci

> A free command line tool that runs a repo's CI checks on the laptop before a push, gives a coding agent only what failed, and lets hosted CI skip what passed. No account, no server.

Every page is plain Markdown at the address below. To install preci for a person, read agents/install.md. When a message of preci stops you, read troubleshooting.md.

${groups.map((g) => `## ${g.title}\n\n${g.pages.map((p) => `- [${p.title}](${SITE}/docs/${p.path})${p.about ? `: ${p.about}` : ''}`).join('\n')}`).join('\n\n')}
`;

const WORDMARK = '<span class="pre">pre</span><span class="ci">ci</span>';

function head(title, about, up, canonical) {
  return `<!doctype html>
<html lang="en">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1">
<title>${escape(title)}</title>
<meta name="description" content="${escape(about)}">
<meta name="color-scheme" content="light dark">
<meta http-equiv="Content-Security-Policy" content="default-src 'self'; img-src 'self' data:; object-src 'none'; base-uri 'none'">
${canonical ? `<link rel="canonical" href="${canonical}">\n<meta property="og:title" content="${escape(title)}">\n<meta property="og:description" content="${escape(about)}">\n<meta property="og:url" content="${canonical}">\n` : ''}<link rel="preload" href="${up}assets/archivo-wide.woff2" as="font" type="font/woff2" crossorigin>
<link rel="stylesheet" href="${up}assets/page.css">
<script src="${up}assets/theme.js"></script>`;
}

function html({ path, up, body, about, title, groups, toc }) {
  const nav = groups.map((g) => `<section><h2>${escape(g.title)}</h2><ul>${g.pages.map((p) => `<li><a href="${up}${address(p.path)}"${p.path === path ? ' aria-current="page"' : ''}>${escape(p.title)}</a></li>`).join('')}</ul></section>`).join('\n');
  const list = `<ul>${toc.map((h) => `<li class="d${h.depth}"><a href="#${h.id}">${escape(h.text)}</a></li>`).join('')}</ul>`;
  const wantsToc = toc.length > 2 && path !== 'README.md';
  const raw = path === 'README.md' ? 'index.md' : path;
  return `${head(path === 'README.md' ? 'preci docs' : `${title} | preci docs`, about, up, `${SITE}/docs/${address(path)}`)}
<link rel="alternate" type="text/markdown" href="${up}${raw}">
<script src="${up}assets/page.js" defer></script>
</head>
<body data-up="${up}">
<a class="skip" href="#main">Skip to the text</a>
<header>
  <button class="menu" type="button" popovertarget="nav">Menu</button>
  <a class="mark" href="${up}../" aria-label="preci, front page">${WORDMARK}</a>
  <a class="docs" href="${up}">Docs</a>
  <button class="find" type="button" hidden><span>Search</span><kbd>/</kbd></button>
  <button class="theme" type="button" hidden></button>
  <a class="github" href="${REPO}">GitHub</a>
</header>
<div class="page">
<nav id="nav" popover aria-label="Docs">
${nav}
</nav>
<main id="main" tabindex="-1">
${wantsToc ? `<details class="toc-small"><summary>On this page</summary>${list}</details>\n` : ''}<article>
${body}</article>
<footer><a href="${REPO}/edit/main/docs/${path}">Change this page</a><a href="${up}${raw}">Read it as Markdown</a></footer>
</main>
${wantsToc ? `<aside class="toc" aria-label="On this page"><h2>On this page</h2>${list}</aside>` : ''}
</div>
</body>
</html>
`;
}

function notFound() {
  return `${head('Not found | preci docs', 'This page does not exist.', '/docs/', '')}
</head>
<body>
<header><a class="mark" href="/" aria-label="preci, front page">${WORDMARK}</a><a class="docs" href="/docs/">Docs</a></header>
<div class="page"><main id="main"><article><h1>There is no page here</h1><p>The address may be old or mistyped. <a href="/docs/">All pages of the docs</a> are one click away.</p></article></main></div>
</body>
</html>
`;
}

const TYPES = { '.html': 'text/html', '.css': 'text/css', '.js': 'text/javascript', '.json': 'application/json', '.svg': 'image/svg+xml', '.woff2': 'font/woff2', '.md': 'text/markdown', '.txt': 'text/plain', '.xml': 'text/xml', '.sh': 'text/plain', '.ps1': 'text/plain' };

function serve(port) {
  createServer((req, res) => {
    let file = join(OUT, decodeURIComponent(new URL(req.url, 'http://x').pathname));
    if (!file.startsWith(OUT)) file = OUT;
    if (existsSync(file) && statSync(file).isDirectory()) {
      if (!req.url.split('?')[0].endsWith('/')) return res.writeHead(301, { location: `${req.url}/` }).end();
      file = join(file, 'index.html');
    }
    const found = existsSync(file);
    if (!found) file = join(OUT, '404.html');
    res.writeHead(found ? 200 : 404, { 'content-type': `${TYPES[extname(file)] ?? 'application/octet-stream'}; charset=utf-8`, 'cache-control': 'no-store' }).end(readFileSync(file));
  }).listen(port, '127.0.0.1', () => console.log(`docs: http://localhost:${port}/docs/`));
}

function report() {
  const { problems, count } = build();
  for (const p of problems) console.error(`docs site: ${p}`);
  if (!problems.length) console.log(`docs site: ${count} pages in ${relative(process.cwd(), OUT) || OUT}`);
  return problems.length;
}

if (AS_PROGRAM) {
  const bad = report();
  if (process.argv.includes('--serve')) {
    serve(Number(process.env.PORT ?? 4000));
    let timer;
    for (const dir of ['docs', 'site']) watch(join(ROOT, dir), { recursive: true }, () => { clearTimeout(timer); timer = setTimeout(report, 200); });
  } else if (bad) process.exit(1);
}
