// Tests for the two publishing steps of release.yml. Nothing is published: npm and
// gh are stand-ins that record what they were asked to do.
//
//   node --test packaging/test/release.test.mjs

import assert from 'node:assert/strict';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import { describe, test } from 'node:test';

import { createRelease } from '../scripts/github-release.mjs';
import { publishNpm } from '../scripts/publish-npm.mjs';

const ok = (stdout = '') => ({ status: 0, stdout, stderr: '' });
const failed = (stdout, stderr = '') => ({ status: 1, stdout, stderr });
const e404 = failed(JSON.stringify({ error: { code: 'E404' } }));

function fakeNpm(view) {
  const calls = [];
  const run = (args) => {
    calls.push(args);
    return args[0] === 'view' ? view : ok();
  };
  return { run, calls, publishes: () => calls.filter((c) => c[0] === 'publish') };
}

const published = (url, versions) => ok(JSON.stringify({ 'repository.url': url, versions }));
const ours = 'git+https://github.com/someone/fork.git';
const args = { repo: 'someone/fork', token: 't' };

describe('npm publish', () => {
  test('without a token nothing is asked of npm', () => {
    const npm = fakeNpm(e404);
    const res = publishNpm({ ...args, token: '', version: '1.0.0', run: npm.run });
    assert.match(res.notice, /NPM_TOKEN/);
    assert.equal(res.package, '');
    assert.deepEqual(npm.calls, []);
  });

  // npm gives the first version of a new package the `latest` tag, whatever --tag says.
  test('a pre-release is not the first version on npm', () => {
    const npm = fakeNpm(e404);
    const res = publishNpm({ ...args, version: '0.1.0-rc.1', run: npm.run });
    assert.match(res.notice, /skipped.*pre-release/i);
    assert.equal(res.package, '');
    assert.deepEqual(npm.publishes(), []);
  });

  test('the first stable release is published as latest', () => {
    const npm = fakeNpm(e404);
    const res = publishNpm({ ...args, version: '0.1.0', run: npm.run });
    assert.equal(res.package, 'preci');
    assert.deepEqual(npm.publishes(), [['publish', '--provenance', '--access', 'public', '--tag', 'latest']]);
  });

  test('a later pre-release goes to the next tag', () => {
    const npm = fakeNpm(published(ours, ['0.1.0']));
    publishNpm({ ...args, version: '0.2.0-rc.1', run: npm.run });
    assert.equal(npm.publishes()[0].at(-1), 'next');
  });

  for (const url of ['git+https://github.com/other/preci.git', 'git+https://github.com/someone/fork-2.git', undefined]) {
    test(`a name owned elsewhere (${url}) fails and publishes nothing`, () => {
      const npm = fakeNpm(published(url, '1.0.0'));
      assert.throws(() => publishNpm({ ...args, version: '1.0.0', run: npm.run }), /already belongs.*Next: /s);
      assert.deepEqual(npm.publishes(), []);
    });
  }

  test('a version that is already there is not published again', () => {
    const npm = fakeNpm(published(ours, ['0.1.0']));
    const res = publishNpm({ ...args, version: '0.1.0', run: npm.run });
    assert.equal(res.package, 'preci');
    assert.match(res.notice, /already/);
    assert.deepEqual(npm.publishes(), []);
  });

  test('a registry error is not read as a free name', () => {
    const npm = fakeNpm(failed(JSON.stringify({ error: { code: 'E500' } })));
    assert.throws(() => publishNpm({ ...args, version: '1.0.0', run: npm.run }), /E500.*Next: /s);
    assert.deepEqual(npm.publishes(), []);
  });
});

describe('GitHub release', () => {
  function files(contents) {
    const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'preci-release-'));
    return Object.entries(contents).map(([name, text]) => {
      fs.writeFileSync(path.join(dir, name), text);
      return path.join(dir, name);
    });
  }

  // `existing` is null, or { draft, assets: { name: contents } }.
  function fakeGh(existing) {
    const calls = [];
    const run = (a) => {
      calls.push(a);
      if (a[1] === 'view') {
        if (!existing) return failed('', 'release not found');
        const assets = Object.keys(existing.assets).map((name) => ({ name }));
        return ok(JSON.stringify({ isDraft: existing.draft, assets }));
      }
      if (a[1] === 'download') {
        const dir = a[a.indexOf('--dir') + 1];
        for (const [name, text] of Object.entries(existing.assets)) fs.writeFileSync(path.join(dir, name), text);
      }
      return ok();
    };
    return { run, calls, of: (verb) => calls.filter((c) => c[1] === verb) };
  }

  const local = () => files({ 'a.zip': 'A', 'a.zip.sha256': 'sum' });
  const release = (gh, tag = 'v1.0.0') => createRelease({ tag, repo: 'someone/fork', files: local(), run: gh.run });

  test('creates the release, marking a pre-release', () => {
    const gh = fakeGh(null);
    release(gh, 'v1.0.0-rc.1');
    const [create] = gh.of('create');
    assert.ok(create.includes('--prerelease') && create.includes('--verify-tag'), create.join(' '));
    assert.equal(create.filter((a) => a.includes('a.zip')).length, 2);
  });

  test('reuses a release whose assets match, and uploads nothing', () => {
    const gh = fakeGh({ draft: false, assets: { 'a.zip': 'A', 'a.zip.sha256': 'sum' } });
    release(gh);
    assert.deepEqual([...gh.of('create'), ...gh.of('upload'), ...gh.of('edit')], []);
  });

  test('completes a half-made release and publishes the draft', () => {
    const gh = fakeGh({ draft: true, assets: { 'a.zip': 'A' } });
    release(gh);
    const [upload] = gh.of('upload');
    assert.deepEqual(upload.filter((a) => a.includes('a.zip')).map((a) => path.basename(a)), ['a.zip.sha256']);
    assert.ok(!upload.includes('--clobber'));
    assert.ok(gh.of('edit')[0].includes('--draft=false'));
  });

  for (const [what, assets] of [
    ['different contents', { 'a.zip': 'B', 'a.zip.sha256': 'sum' }],
    ['an asset this build does not have', { 'a.zip': 'A', 'b.zip': 'B' }],
  ]) {
    test(`refuses a release with ${what} and changes nothing`, () => {
      const gh = fakeGh({ draft: true, assets });
      assert.throws(() => release(gh), /Next: /);
      assert.deepEqual([...gh.of('create'), ...gh.of('upload'), ...gh.of('edit')], []);
    });
  }

  test('an error other than "not found" stops the release', () => {
    const calls = [];
    const run = (a) => {
      calls.push(a);
      return failed('', 'HTTP 502');
    };
    assert.throws(() => release({ run }), /HTTP 502/);
    assert.equal(calls.length, 1);
  });
});

// An environment can ask a person before a job starts, so a pushed tag alone publishes nothing.
test('every job that publishes is in the release environment', () => {
  const text = fs.readFileSync(new URL('../../.github/workflows/release.yml', import.meta.url), 'utf8');
  const jobs = text.replaceAll('\r\n', '\n').split(/^jobs:\n/m)[1].split(/^(?=  [\w-]+:\n)/m);
  const publishes = jobs.filter((job) => /secrets\.|contents: write/.test(job));
  assert.deepEqual(
    publishes.map((job) => job.match(/^  ([\w-]+):/)[1]),
    ['release', 'publish-npm', 'publish-homebrew', 'publish-scoop'],
  );
  for (const job of publishes) assert.match(job, /^    environment: release( #.*)?$/m);
});

const workflow = (name) => fs.readFileSync(new URL(`../../.github/workflows/${name}`, import.meta.url), 'utf8').replaceAll('\r\n', '\n');
const jobsOf = (name) => Object.fromEntries(
  workflow(name)
    .split(/^jobs:\n/m)[1]
    .split(/^(?=  [\w-]+:\n)/m)
    .map((job) => [job.match(/^  ([\w-]+):/m)?.[1], job])
    .filter(([name]) => name),
);

// A job that `needs` a failed or skipped job is skipped. That holds only without an `if:` that says
// otherwise, and a skipped job inside a called workflow does not fail the call.
test('nothing is published unless everything ran and was green', () => {
  const release = jobsOf('release.yml');
  assert.match(release['before-release'], /uses: \.\/\.github\/workflows\/before-release\.yml/);
  assert.doesNotMatch(release['before-release'], /^    if:/m);
  assert.match(release.release, /^    needs: \[assemble, installers, before-release\]$/m);
  assert.doesNotMatch(workflow('release.yml'), /always\(\)|!cancelled\(\)/);
  for (const job of ['publish-npm', 'publish-homebrew', 'publish-scoop', 'verify']) assert.match(release[job], /^    needs: \[.*\brelease\b.*\]$/m);
  for (const [name, job] of Object.entries(jobsOf('before-release.yml'))) assert.doesNotMatch(job, /^    if:/m, name);
});

// Every `if:` of ci.yml that can skip a job or a check is true when the event is not a pull request,
// so none of them can skip for a release.
test('a release run of ci.yml skips nothing', () => {
  for (const [, condition] of workflow('ci.yml').matchAll(/^ {4}(?: {4})?(?:- )?if: (.*)$/gm)) {
    assert.match(condition, /github\.event_name != 'pull_request'|env\.ALL == 'true'|!cancelled\(\)/);
  }
});
