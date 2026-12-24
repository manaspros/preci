// The release step of release.yml. Creates the GitHub release, or finishes one a
// failed run left behind. An existing asset is never overwritten: if any differs
// from this build, nothing is changed.
//
//   node packaging/scripts/github-release.mjs --tag v1.2.3 --repo owner/name <file>...

import { spawnSync } from 'node:child_process';
import { createHash } from 'node:crypto';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import { fileURLToPath } from 'node:url';
import { parseArgs } from 'node:util';

export function createRelease({ tag, repo, files, run }) {
  const gh = (args) => {
    const res = run(['release', ...args, '--repo', repo]);
    if (res.status !== 0) throw new Error(`gh release ${args[0]} failed: ${res.stderr.trim()}. Next: re-run this job`);
    return res.stdout;
  };

  const view = run(['release', 'view', tag, '--json', 'assets,isDraft', '--repo', repo]);
  if (view.status !== 0) {
    if (!/release not found/i.test(view.stderr)) {
      throw new Error(`could not look for release ${tag}: ${view.stderr.trim()}. Next: re-run this job`);
    }
    const prerelease = tag.includes('-') ? ['--prerelease'] : [];
    gh(['create', tag, ...files, '--verify-tag', '--title', tag, '--generate-notes', ...prerelease]);
    return;
  }

  const { assets, isDraft } = JSON.parse(view.stdout);
  const local = new Map(files.map((file) => [path.basename(file), file]));
  const present = new Set(assets.map((asset) => asset.name));
  if (present.size) {
    const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'preci-assets-'));
    try {
      gh(['download', tag, '--dir', dir]);
      const hash = (file) => createHash('sha256').update(fs.readFileSync(file)).digest('hex');
      const different = [...present].filter((name) => !local.has(name) || hash(local.get(name)) !== hash(path.join(dir, name)));
      if (different.length) {
        throw new Error(
          `release ${tag} already has assets that differ from this build (${different.join(', ')}). Nothing was changed. ` +
            'A rebuild does not give identical files. Next: use "Re-run failed jobs" on the run that made the release, or tag a new version',
        );
      }
    } finally {
      fs.rmSync(dir, { recursive: true, force: true });
    }
  }
  const missing = [...local].filter(([name]) => !present.has(name)).map(([, file]) => file);
  if (missing.length) gh(['upload', tag, ...missing]);
  if (isDraft) gh(['edit', tag, '--draft=false']);
  console.log(`::notice::release ${tag} already existed and matches this build.`);
}

if (process.argv[1] === fileURLToPath(import.meta.url)) {
  const { values, positionals } = parseArgs({
    options: { tag: { type: 'string' }, repo: { type: 'string' } },
    allowPositionals: true,
  });
  const run = (args) => {
    const res = spawnSync('gh', args, { encoding: 'utf8' });
    return { status: res.status, stdout: res.stdout ?? '', stderr: res.stderr ?? String(res.error ?? '') };
  };
  try {
    createRelease({ tag: values.tag, repo: values.repo, files: positionals, run });
  } catch (error) {
    console.log(`::error::${error.message}`);
    process.exitCode = 1;
  }
}
