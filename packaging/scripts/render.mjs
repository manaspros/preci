// Fills the Homebrew formula, the Scoop manifest and the installers for one release.
//
//   node packaging/scripts/render.mjs --version 1.2.3 --repo owner/name --dist <dir> --out <dir>
//
// <dist> holds the .sha256 files of the release archives.

import fs from 'node:fs';
import path from 'node:path';
import { fileURLToPath } from 'node:url';
import { parseArgs } from 'node:util';

import { archiveName, TARGETS } from './package.mjs';

const root = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '..', '..');

export function renderAll({ version, repo, distDir, outDir }) {
  if (!/^\d+\.\d+\.\d+(-[0-9A-Za-z.-]+)?$/.test(version)) throw new Error(`bad version ${version}`);
  if (!/^[\w.-]+\/[\w.-]+$/.test(repo)) throw new Error(`bad repo ${repo}`);

  const sums = Object.fromEntries(
    TARGETS.map((target) => {
      const file = path.join(distDir, `${archiveName(target)}.sha256`);
      const hash = fs.existsSync(file) ? fs.readFileSync(file, 'utf8').split(/\s/)[0] : '';
      if (!/^[0-9a-f]{64}$/.test(hash)) throw new Error(`no sha256 for ${target}: expected it in ${file}`);
      return [target, hash];
    }),
  );

  const fill = (text) =>
    text
      .replaceAll('{{VERSION}}', version)
      .replaceAll('{{REPO}}', repo)
      .replace(/\{\{SHA256:([\w-]+)\}\}/g, (_, target) => {
        if (!sums[target]) throw new Error(`template asks for unknown target ${target}`);
        return sums[target];
      });
  // The installers work unrendered too; a release pins their repo and version.
  const stamp = (text, line, value) => {
    if (!line.test(text)) throw new Error(`installer line not found: ${line}`);
    return text.replace(line, value);
  };

  fs.mkdirSync(outDir, { recursive: true });
  const read = (file) => fs.readFileSync(path.join(root, file), 'utf8');
  const write = (name, text) => fs.writeFileSync(path.join(outDir, name), text);

  write('preci.rb', fill(read('packaging/homebrew/preci.rb')));
  write('preci.json', fill(read('packaging/scoop/preci.json')));
  let sh = read('install/install.sh').replaceAll('\r\n', '\n');
  sh = stamp(sh, /^REPO=".*"$/m, `REPO="${repo}"`);
  sh = stamp(sh, /^DEFAULT_VERSION=".*"$/m, `DEFAULT_VERSION="${version}"`);
  write('install.sh', sh);
  let ps1 = read('install/install.ps1').replaceAll('\r\n', '\n');
  ps1 = stamp(ps1, /^\$Repo = '.*'$/m, `$Repo = '${repo}'`);
  ps1 = stamp(ps1, /^\$DefaultVersion = '.*'$/m, `$DefaultVersion = '${version}'`);
  write('install.ps1', ps1);
}

if (process.argv[1] === fileURLToPath(import.meta.url)) {
  const { values } = parseArgs({
    options: {
      version: { type: 'string' },
      repo: { type: 'string' },
      dist: { type: 'string' },
      out: { type: 'string' },
    },
  });
  renderAll({ version: values.version, repo: values.repo, distDir: values.dist, outDir: values.out });
}
