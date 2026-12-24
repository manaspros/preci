// The npm step of release.yml. Publishes packages/npm as `preci`, or says why not.
//
//   VERSION=1.2.3 NODE_AUTH_TOKEN=... node packaging/scripts/publish-npm.mjs
//
// Run from packages/npm. Writes `package=preci` to GITHUB_OUTPUT when that
// version is on npm, so the verify job knows whether to try npx.

import { spawnSync } from 'node:child_process';
import fs from 'node:fs';
import { fileURLToPath } from 'node:url';

const NAME = 'preci';

export function publishNpm({ version, repo, token, run }) {
  if (!token) {
    return skip('npm publish skipped: the NPM_TOKEN secret is not set. Next: gh secret set NPM_TOKEN, then re-run this job.');
  }
  const prerelease = version.includes('-');

  const view = run(['view', NAME, 'repository.url', 'versions', '--json']);
  let found = {};
  try {
    found = JSON.parse(view.stdout || '{}');
  } catch {
    // Reported below with npm's own output.
  }
  const exists = view.status === 0;
  if (!exists && found.error?.code !== 'E404') {
    throw new Error(`could not ask npm about ${NAME} (${found.error?.code ?? view.stderr.trim()}). Nothing was published. Next: re-run this job`);
  }

  if (exists) {
    const url = found['repository.url'] ?? '';
    const mine = new RegExp(`github\\.com[/:]${repo.replaceAll('.', '\\.')}(\\.git)?$`, 'i');
    if (!mine.test(url)) {
      throw new Error(
        `the npm name ${NAME} already belongs to another project (${url || 'no repository listed'}). Nothing was published. ` +
          'Next: choose a name you own and change it in packages/npm/package.json, packaging/scripts/publish-npm.mjs and README.md',
      );
    }
    if ([found.versions].flat().includes(version)) {
      return { package: NAME, notice: `npm already has ${NAME}@${version}; nothing to publish.` };
    }
  } else if (prerelease) {
    // npm gives a new package's first version the `latest` tag, so a plain
    // `npm install preci` would get the pre-release.
    return skip(`npm publish skipped: ${version} is a pre-release and ${NAME} has no published version yet. The first stable release publishes it.`);
  }

  const must = (args) => {
    const res = run(args);
    if (res.status !== 0) throw new Error(`npm ${args[0]} failed. ${res.stderr.trim()}\nNext: fix the cause, then re-run this job`);
  };
  must(['pkg', 'set', `name=${NAME}`, `version=${version}`, `repository.url=git+https://github.com/${repo}.git`]);
  must(['publish', '--provenance', '--access', 'public', '--tag', prerelease ? 'next' : 'latest']);
  return { package: NAME, notice: '' };
}

const skip = (notice) => ({ package: '', notice });

if (process.argv[1] === fileURLToPath(import.meta.url)) {
  const run = (args) => {
    const res = spawnSync('npm', args, { encoding: 'utf8' });
    if (args[0] !== 'view') process.stderr.write(`${res.stdout ?? ''}${res.stderr ?? ''}`);
    return { status: res.status, stdout: res.stdout ?? '', stderr: res.stderr ?? String(res.error ?? '') };
  };
  try {
    fs.copyFileSync('../../LICENSE', 'LICENSE');
    const result = publishNpm({
      version: process.env.VERSION,
      repo: process.env.GITHUB_REPOSITORY,
      token: process.env.NODE_AUTH_TOKEN,
      run,
    });
    if (result.notice) console.log(`::notice::${result.notice}`);
    if (result.package) fs.appendFileSync(process.env.GITHUB_OUTPUT, `package=${result.package}\n`);
  } catch (error) {
    console.log(`::error::${error.message.replaceAll('\n', ' ')}`);
    process.exitCode = 1;
  }
}
