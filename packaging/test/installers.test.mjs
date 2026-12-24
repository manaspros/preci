// Installer tests. No network and no publishing: they build the archive for this
// machine, serve it from a local HTTP server and run each installer against it.
//
//   node --test packaging/test/installers.test.mjs
//
// PRECI_TEST_BINARY=<path> skips the cargo build.
// Everything is written under target/tmp/installer-test; HOME, the npm prefix,
// the npm cache and the Windows PATH registry key are all throwaway.

import assert from 'node:assert/strict';
import { execFileSync, spawn } from 'node:child_process';
import { createHash } from 'node:crypto';
import fs from 'node:fs';
import http from 'node:http';
import path from 'node:path';
import { after, before, describe, test } from 'node:test';
import { fileURLToPath } from 'node:url';

import { hostTarget, packageBinary, TARGETS } from '../scripts/package.mjs';
import { renderAll } from '../scripts/render.mjs';

const root = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '..', '..');
const work = path.join(root, 'target', 'tmp', 'installer-test');
const windows = process.platform === 'win32';
const exe = windows ? 'preci.exe' : 'preci';
const version = /^version = "(.+)"$/m.exec(fs.readFileSync(path.join(root, 'Cargo.toml'), 'utf8'))[1];
const target = hostTarget();
const archive = `preci-${target}.${windows ? 'zip' : 'tar.gz'}`;

let server;
let base;
const regKeys = [];

function shell() {
  if (!windows) return 'sh';
  // Git Bash, not whatever `bash` is first on PATH (that may be WSL).
  const execPath = execFileSync('git', ['--exec-path'], { encoding: 'utf8' }).trim();
  return path.resolve(execPath, '..', '..', '..', 'bin', 'bash.exe');
}

// Async, because the HTTP server runs in this process.
function run(cmd, args, env = {}, input) {
  return new Promise((resolve, reject) => {
    const merged = { ...process.env };
    for (const [key, value] of Object.entries(env)) {
      for (const old of Object.keys(merged)) {
        if (old === key || (windows && old.toLowerCase() === key.toLowerCase())) delete merged[old];
      }
      if (value !== undefined) merged[key] = value;
    }
    const child = spawn(cmd, args, { env: merged, cwd: work, windowsHide: true });
    if (input !== undefined) child.stdin.end(input);
    let out = '';
    child.stdout.on('data', (d) => (out += d));
    child.stderr.on('data', (d) => (out += d));
    child.on('error', reject);
    child.on('close', (code) => resolve({ code, out }));
  });
}

function fresh(name) {
  const dir = path.join(work, name);
  fs.rmSync(dir, { recursive: true, force: true });
  fs.mkdirSync(dir, { recursive: true });
  return dir;
}

function files(dir) {
  if (!fs.existsSync(dir)) return [];
  return fs.readdirSync(dir, { recursive: true }).filter((f) => fs.statSync(path.join(dir, f)).isFile());
}

function hasCurl() {
  try {
    execFileSync(shell(), ['-c', 'command -v curl']);
    return true;
  } catch {
    return false;
  }
}

const lastLine = (out) => out.trim().split(/\r?\n/).at(-1).trim();
const count = (text, needle) => text.split(needle).length - 1;

before(async () => {
  fs.mkdirSync(work, { recursive: true });
  let binary = process.env.PRECI_TEST_BINARY;
  if (!binary) {
    execFileSync('cargo', ['build', '-p', 'preci-cli'], { cwd: root, stdio: 'inherit' });
    binary = path.join(process.env.CARGO_TARGET_DIR ?? path.join(root, 'target'), 'debug', exe);
  }
  const good = fresh('dist/good');
  packageBinary({ target, binary: path.resolve(binary), outDir: good });

  // Same checksum file, one byte of the archive changed.
  const corrupt = fresh('dist/corrupt');
  fs.cpSync(good, corrupt, { recursive: true });
  const bytes = fs.readFileSync(path.join(corrupt, archive));
  bytes[Math.floor(bytes.length / 2)] ^= 0xff;
  fs.writeFileSync(path.join(corrupt, archive), bytes);

  const nosum = fresh('dist/nosum');
  fs.copyFileSync(path.join(good, archive), path.join(nosum, archive));

  server = http.createServer((req, res) => {
    // /hang/... never answers; /redirect/... is a mirror that sends the client elsewhere.
    if (req.url.startsWith('/hang/')) return;
    if (req.url.startsWith('/redirect/')) {
      res.writeHead(302, { location: `${base}/good/${req.url.slice('/redirect/'.length)}` }).end();
      return;
    }
    const file = path.join(work, 'dist', ...decodeURIComponent(req.url).split('/').filter((p) => p && p !== '..'));
    if (!fs.existsSync(file) || !fs.statSync(file).isFile()) {
      res.writeHead(404).end('not found');
      return;
    }
    res.writeHead(200, { 'content-length': fs.statSync(file).size });
    fs.createReadStream(file).pipe(res);
  });
  await new Promise((resolve) => server.listen(0, '127.0.0.1', resolve));
  base = `http://127.0.0.1:${server.address().port}`;
});

after(async () => {
  server?.closeAllConnections();
  server?.close();
  for (const key of regKeys) await run('reg', ['delete', `HKCU\\${key}`, '/f']);
});

describe('packaging', () => {
  test('the six release targets', () => {
    assert.deepEqual([...TARGETS].sort(), [
      'aarch64-apple-darwin',
      'aarch64-pc-windows-msvc',
      'aarch64-unknown-linux-musl',
      'x86_64-apple-darwin',
      'x86_64-pc-windows-msvc',
      'x86_64-unknown-linux-musl',
    ]);
  });

  test('the .sha256 file matches the archive', () => {
    const dir = path.join(work, 'dist', 'good');
    const [hash, name] = fs.readFileSync(path.join(dir, `${archive}.sha256`), 'utf8').trim().split(/\s+/);
    assert.equal(name, archive);
    assert.equal(hash, createHash('sha256').update(fs.readFileSync(path.join(dir, archive))).digest('hex'));
  });

  test('release templates are filled from the checksum files', () => {
    const dist = fresh('render/dist');
    const sums = {};
    for (const [i, t] of TARGETS.entries()) {
      const name = `preci-${t}.${t.includes('windows') ? 'zip' : 'tar.gz'}`;
      sums[t] = String(i + 1).repeat(64);
      fs.writeFileSync(path.join(dist, `${name}.sha256`), `${sums[t]}  ${name}\n`);
    }
    const out = fresh('render/out');
    renderAll({ version: '1.2.3', repo: 'someone/fork', distDir: dist, outDir: out });

    const scoop = JSON.parse(fs.readFileSync(path.join(out, 'preci.json'), 'utf8'));
    assert.equal(scoop.version, '1.2.3');
    assert.equal(scoop.architecture['64bit'].hash, sums['x86_64-pc-windows-msvc']);
    assert.equal(scoop.architecture.arm64.hash, sums['aarch64-pc-windows-msvc']);

    const brew = fs.readFileSync(path.join(out, 'preci.rb'), 'utf8');
    for (const t of TARGETS.filter((t) => !t.includes('windows'))) assert.ok(brew.includes(sums[t]), t);

    assert.match(fs.readFileSync(path.join(out, 'install.sh'), 'utf8'), /^DEFAULT_VERSION="1\.2\.3"$/m);
    assert.match(fs.readFileSync(path.join(out, 'install.sh'), 'utf8'), /^REPO="someone\/fork"$/m);
    assert.match(fs.readFileSync(path.join(out, 'install.ps1'), 'utf8'), /^\$DefaultVersion = '1\.2\.3'\r?$/m);
    assert.match(fs.readFileSync(path.join(out, 'install.ps1'), 'utf8'), /^\$Repo = 'someone\/fork'\r?$/m);
    for (const f of files(out)) assert.doesNotMatch(fs.readFileSync(path.join(out, f), 'utf8'), /\{\{[A-Z]/, f);
  });

  test('a missing checksum file stops the render', () => {
    const empty = fresh('render/empty');
    assert.throws(() => renderAll({ version: '1.2.3', repo: 'a/b', distDir: empty, outDir: empty }), /sha256/);
  });
});

describe('install.sh', () => {
  const script = path.join(root, 'install', 'install.sh').replaceAll('\\', '/');
  const install = (home, dist, env = {}) =>
    run(shell(), [script], {
      HOME: home,
      ZDOTDIR: undefined,
      SHELL: '/bin/bash',
      PRECI_DOWNLOAD_BASE: `${base}/${dist}`,
      PRECI_INSTALL_DIR: undefined,
      ...env,
    });
  const profiles = (home) => files(home).filter((f) => path.basename(f).startsWith('.'));

  test('installs, puts preci on PATH once, and ends with the version', async () => {
    const home = fresh('sh/home');
    const first = await install(home, 'good');
    assert.equal(first.code, 0, first.out);
    assert.equal(lastLine(first.out), `preci ${version}`);
    assert.ok(fs.existsSync(path.join(home, '.local', 'bin', exe)), first.out);
    assert.match(first.out, /To undo/);

    const second = await install(home, 'good');
    assert.equal(second.code, 0, second.out);
    const edited = profiles(home);
    assert.equal(edited.length, 1, edited.join());
    const text = fs.readFileSync(path.join(home, edited[0]), 'utf8');
    assert.equal(count(text, '# >>> preci installer >>>'), 1, text);
    assert.ok(first.out.includes(edited[0]), 'says which file changed');

    // A new shell that reads the profile finds preci.
    const found = await run(shell(), ['-c', `. "$HOME/${edited[0]}" && preci --version`], { HOME: home });
    assert.equal(lastLine(found.out), `preci ${version}`, found.out);
  });

  // Git for Windows 2.56 ships no unzip.
  test('installs on a Git Bash without unzip', { skip: !windows }, async () => {
    const home = fresh('sh/nounzip');
    const hide = path.join(fresh('sh/hide'), 'no-unzip.sh');
    fs.writeFileSync(hide, 'command() { [ "$*" != "-v unzip" ] && builtin command "$@"; }\nunzip() { return 127; }\n');
    const res = await install(home, 'good', { BASH_ENV: hide.replaceAll('\\', '/'), PRECI_NO_MODIFY_PATH: '1' });
    assert.equal(res.code, 0, res.out);
    assert.equal(lastLine(res.out), `preci ${version}`);
  });

  test('leaves PATH alone when asked', async () => {
    const home = fresh('sh/nopath');
    const res = await install(home, 'good', { PRECI_NO_MODIFY_PATH: '1' });
    assert.equal(res.code, 0, res.out);
    assert.deepEqual(profiles(home), []);
  });

  test('a relative install directory with CDPATH set stays one path', async () => {
    fresh('sh/cdpath');
    const home = fresh('sh/cdpath/home');
    const res = await install(home, 'good', {
      CDPATH: '.',
      PRECI_INSTALL_DIR: 'sh/cdpath/bin',
      PRECI_NO_MODIFY_PATH: '1',
    });
    assert.equal(res.code, 0, res.out);
    assert.match(res.out, /^Installed \/.*\/sh\/cdpath\/bin\/preci(\.exe)?\r?$/m, res.out);
  });

  test('a profile that cannot be written still ends with the next command', async () => {
    const home = fresh('sh/badprofile');
    fs.writeFileSync(path.join(home, 'config'), 'a file where a directory is needed');
    const res = await install(home, 'good', { SHELL: '/usr/bin/fish', XDG_CONFIG_HOME: path.join(home, 'config').replaceAll('\\', '/') });
    assert.notEqual(res.code, 0, res.out);
    assert.match(res.out, /preci is installed, but/);
    assert.match(lastLine(res.out), /^Next: /);
  });

  // As on Alpine: `command -v curl` finds nothing.
  test('the next command uses wget when there is no curl', async () => {
    const stubs = 'command() { [ "$*" != "-v curl" ]; }\nwget() { return 1; }\n';
    const text = fs.readFileSync(script, 'utf8').replaceAll('\r\n', '\n');
    const res = await run(shell(), ['-s'], { HOME: fresh('sh/wget'), PRECI_DOWNLOAD_BASE: `${base}/absent` }, stubs + text);
    assert.equal(res.code, 1, res.out);
    assert.match(lastLine(res.out), /^Next: wget -qO- https:\/\/github\.com\/manaspros\/preci\/releases\/.*install\.sh \| sh$/);
  });

  // The test server is http, so any redirect from it stands for a redirect away from https.
  test('does not follow a redirect to http', { skip: !hasCurl() }, async () => {
    const home = fresh('sh/redirect');
    const res = await install(home, 'redirect');
    assert.notEqual(res.code, 0, res.out);
    assert.match(res.out, /could not download/i);
    assert.deepEqual(files(home), []);
  });

  for (const [dist, message] of [
    ['corrupt', /checksum mismatch/i],
    ['nosum', /checksum/i],
    ['absent', /could not download/i],
  ]) {
    test(`refuses a ${dist} download and changes nothing`, async () => {
      const home = fresh(`sh/${dist}`);
      const res = await install(home, dist);
      assert.notEqual(res.code, 0, res.out);
      assert.match(res.out, message);
      assert.match(lastLine(res.out), /^Next: /);
      assert.deepEqual(files(home), []);
    });
  }
});

describe('install.ps1', { skip: !windows }, () => {
  const script = path.join(root, 'install', 'install.ps1');
  function scratchKey(name) {
    const key = `Software\\preci-installer-test-${process.pid}-${name}`;
    regKeys.push(key);
    return key;
  }
  const install = (dir, dist, key, env = {}) =>
    run('powershell.exe', ['-NoProfile', '-NonInteractive', '-ExecutionPolicy', 'Bypass', '-File', script], {
      PSModulePath: undefined,
      PRECI_DOWNLOAD_BASE: `${base}/${dist}`,
      PRECI_INSTALL_DIR: dir,
      PRECI_PATH_REGISTRY_KEY: key,
      ...env,
    });
  const userPath = async (key) => (await run('reg', ['query', `HKCU\\${key}`, '/v', 'Path'])).out;

  test('installs, adds PATH once, and ends with the version', async () => {
    const dir = path.join(fresh('ps1/home'), 'bin');
    const key = scratchKey('good');
    // An existing expandable entry must survive unexpanded.
    await run('reg', ['add', `HKCU\\${key}`, '/v', 'Path', '/t', 'REG_EXPAND_SZ', '/d', '%USERPROFILE%\\x', '/f']);
    for (let i = 0; i < 2; i++) {
      const res = await install(dir, 'good', key);
      assert.equal(res.code, 0, res.out);
      assert.equal(lastLine(res.out), `preci ${version}`);
      assert.match(res.out, /To undo/);
    }
    assert.deepEqual(files(dir), [exe]);
    const value = await userPath(key);
    assert.match(value, /REG_EXPAND_SZ/);
    assert.ok(value.includes('%USERPROFILE%\\x'), value);
    assert.equal(count(value, dir), 1, value);
  });

  const iex = (dir, dist, switches, input) =>
    run('powershell.exe', ['-NoProfile', ...switches, '-Command', `Get-Content -Raw '${script}' | Invoke-Expression`], {
      PSModulePath: undefined,
      PRECI_DOWNLOAD_BASE: `${base}/${dist}`,
      PRECI_INSTALL_DIR: dir,
      PRECI_NO_MODIFY_PATH: '1',
    }, input);

  // A Dockerfile or CI step must not carry on after a refused install.
  for (const switches of [[], ['-NonInteractive']]) {
    test(`a refused install run as a command exits non-zero ${switches.join()}`, async () => {
      const res = await iex(path.join(fresh('ps1/command'), 'bin'), 'corrupt', switches);
      assert.match(res.out, /checksum mismatch/i);
      assert.equal(res.code, 1, res.out);
    });
  }

  test('a refused install does not close a window that stays open', async () => {
    const res = await iex(path.join(fresh('ps1/noexit'), 'bin'), 'corrupt', ['-NoExit'], "'still open'\nexit 7\n");
    assert.match(res.out, /still open/);
    assert.equal(res.code, 7, res.out);
  });

  test('upgrades twice while the first preci is still running', async () => {
    const home = fresh('ps1/running');
    const dir = path.join(home, 'bin');
    const env = { PRECI_NO_MODIFY_PATH: '1' };
    const first = await install(dir, 'good', 'unused', env);
    assert.equal(first.code, 0, first.out);
    // As an agent does: `preci mcp` stays alive as long as its stdin is open.
    const agent = spawn(path.join(dir, exe), ['mcp'], {
      cwd: home,
      env: { ...process.env, HOME: home, USERPROFILE: home, PRECI_HOME: home, PRECI_CONFIG_DIR: home },
      windowsHide: true,
    });
    try {
      for (let i = 0; i < 2; i++) {
        const res = await install(dir, 'good', 'unused', env);
        assert.equal(res.code, 0, res.out);
        assert.equal(lastLine(res.out), `preci ${version}`);
      }
      assert.equal(agent.exitCode, null, 'the running preci was left alone');
    } finally {
      const closed = new Promise((resolve) => agent.on('close', resolve));
      agent.kill();
      await closed;
    }
  });

  test('irm | iex style leaves the shell open', async () => {
    const dir = path.join(fresh('ps1/iex'), 'bin');
    const command = `Get-Content -Raw '${script}' | Invoke-Expression; 'still here'`;
    const res = await run('powershell.exe', ['-NoProfile', '-NonInteractive', '-Command', command], {
      PSModulePath: undefined,
      PRECI_DOWNLOAD_BASE: `${base}/corrupt`,
      PRECI_INSTALL_DIR: dir,
      PRECI_NO_MODIFY_PATH: '1',
    });
    assert.match(res.out, /checksum mismatch/i);
    assert.equal(lastLine(res.out), 'still here');
  });

  for (const [dist, message] of [
    ['corrupt', /checksum mismatch/i],
    ['nosum', /checksum/i],
    ['absent', /could not download/i],
  ]) {
    test(`refuses a ${dist} download and changes nothing`, async () => {
      const home = fresh(`ps1/${dist}`);
      const key = scratchKey(dist);
      const res = await install(path.join(home, 'bin'), dist, key);
      assert.notEqual(res.code, 0, res.out);
      assert.match(res.out, message);
      assert.match(lastLine(res.out), /^Next: /);
      assert.deepEqual(files(home), []);
      assert.match(await userPath(key), /unable to find|ERROR/i);
    });
  }
});

// The two short scripts on preci.manaschoudhary.dev. They fetch the installer of the newest
// release. Stand-ins take the place of curl, wget and Invoke-RestMethod: nothing is downloaded.
describe('site/install.sh', () => {
  const script = fs.readFileSync(path.join(root, 'site', 'install.sh'), 'utf8').replaceAll('\r\n', '\n');
  const site = (stubs) => run(shell(), ['-s'], {}, stubs + script);
  // `command -v curl` finds nothing, as on Alpine.
  const noCurl = 'command() { [ "$*" != "-v curl" ]; }\ncurl() { echo "curl: not found" >&2; return 127; }\n';

  test('runs the installer it downloaded', async () => {
    const res = await site('curl() { echo "echo the release installer ran"; }\n');
    assert.equal(res.code, 0, res.out);
    assert.equal(lastLine(res.out), 'the release installer ran');
  });

  test('works with wget when there is no curl', async () => {
    const res = await site(noCurl + 'wget() { echo "echo the release installer ran"; }\n');
    assert.equal(res.code, 0, res.out);
    assert.equal(lastLine(res.out), 'the release installer ran');
  });

  test('a failed download says where the releases are', async () => {
    const res = await site('curl() { return 22; }\n');
    assert.equal(res.code, 1, res.out);
    assert.match(res.out, /could not be downloaded/);
    assert.match(lastLine(res.out), /^Next: .*https:\/\/github\.com\/manaspros\/preci\/releases/);
  });
});

describe('site/install.ps1', { skip: !windows }, () => {
  const script = path.join(root, 'site', 'install.ps1');
  const site = (switches, after = '', input) => {
    const command = `function Invoke-RestMethod { throw 'Not Found' }; Get-Content -Raw '${script}' | Invoke-Expression${after}`;
    return run('powershell.exe', ['-NoProfile', ...switches, '-Command', command], { PSModulePath: undefined }, input);
  };

  test('a failed download run as a command exits non-zero and says where the releases are', async () => {
    const res = await site(['-NonInteractive']);
    assert.equal(res.code, 1, res.out);
    assert.match(res.out, /could not be downloaded/);
    assert.match(lastLine(res.out), /^Next: .*https:\/\/github\.com\/manaspros\/preci\/releases/);
  });

  test('a failed download does not close a window that stays open', async () => {
    const res = await site(['-NoExit'], '', "'still open'\nexit 7\n");
    assert.match(res.out, /still open/);
    assert.equal(res.code, 7, res.out);
  });
});

describe('npm package', () => {
  let tarball;
  const npm = (args, env) => {
    // npm is a .cmd on Windows; run its JS entry point with node instead.
    if (!windows) return run('npm', args, env);
    return run(process.execPath, [path.join(path.dirname(process.execPath), 'node_modules', 'npm', 'bin', 'npm-cli.js'), ...args], env);
  };
  const npmEnv = (dir, dist) => ({
    PRECI_DOWNLOAD_BASE: `${base}/${dist}`,
    npm_config_cache: path.join(dir, 'cache'),
    npm_config_userconfig: path.join(dir, 'npmrc'),
    npm_config_prefix: path.join(dir, 'prefix'),
    npm_config_audit: 'false',
    npm_config_fund: 'false',
    npm_config_update_notifier: 'false',
    npm_config_foreground_scripts: 'true',
  });
  const installed = (dir) =>
    windows ? path.join(dir, 'prefix', 'node_modules', 'preci') : path.join(dir, 'prefix', 'lib', 'node_modules', 'preci');

  before(async () => {
    const source = fresh('npm/source');
    fs.cpSync(path.join(root, 'packages', 'npm'), source, { recursive: true, filter: (f) => path.basename(f) !== 'vendor' });
    const manifest = JSON.parse(fs.readFileSync(path.join(source, 'package.json'), 'utf8'));
    assert.equal(manifest.version, version, 'packages/npm version matches the workspace');
    const res = await npm(['pack', source, '--pack-destination', source], npmEnv(source, 'good'));
    assert.equal(res.code, 0, res.out);
    tarball = path.join(source, `preci-${version}.tgz`);
  });

  test('npm install into a temp prefix gives a working preci', async () => {
    const dir = fresh('npm/good');
    const res = await npm(['install', '--global', tarball], npmEnv(dir, 'good'));
    assert.equal(res.code, 0, res.out);
    const out = await run(process.execPath, [path.join(installed(dir), 'bin', 'preci.js'), '--version'], npmEnv(dir, 'absent'));
    assert.equal(out.out.trim(), `preci ${version}`);
    assert.equal(out.code, 0);
  });

  test('npx-style run works, and passes the exit code through', async () => {
    const dir = fresh('npm/npx');
    const args = ['exec', '--yes', `--package=${tarball}`, '--', 'preci'];
    const ok = await npm([...args, '--version'], npmEnv(dir, 'good'));
    assert.equal(ok.code, 0, ok.out);
    assert.equal(lastLine(ok.out), `preci ${version}`);
    const bad = await npm([...args, 'no-such-command'], npmEnv(dir, 'good'));
    assert.equal(bad.code, 2, bad.out);
  });

  test('with install scripts disabled, the first run downloads and stdout stays clean', async () => {
    const dir = fresh('npm/noscripts');
    const res = await npm(['install', '--global', '--ignore-scripts', tarball], npmEnv(dir, 'good'));
    assert.equal(res.code, 0, res.out);
    const out = execRun(path.join(installed(dir), 'bin', 'preci.js'), npmEnv(dir, 'good'));
    const { stdout, code } = await out;
    assert.equal(code, 0);
    assert.equal(stdout.trim(), `preci ${version}`);
  });

  for (const [dist, message] of [
    ['corrupt', /checksum mismatch/i],
    ['nosum', /checksum/i],
  ]) {
    test(`refuses a ${dist} download and installs no binary`, async () => {
      const dir = fresh(`npm/${dist}`);
      const res = await npm(['install', '--global', tarball], npmEnv(dir, dist));
      assert.notEqual(res.code, 0, res.out);
      assert.match(res.out, message);
      assert.match(res.out, /Next: /);
      // A command left behind would fail later with an obscure "cannot find module".
      assert.deepEqual(shims(dir), [], 'no command left behind');
      assert.ok(!files(path.join(dir, 'prefix')).some((f) => path.basename(f) === exe), 'no binary left behind');
    });
  }

  // Node's fetch ignores HTTPS_PROXY, so behind a proxy a download can simply hang.
  test('a download that never answers times out and says what to do', async () => {
    const dir = fresh('npm/hang');
    const res = await npm(['install', '--global', tarball], { ...npmEnv(dir, 'hang'), PRECI_DOWNLOAD_TIMEOUT: '2' });
    assert.notEqual(res.code, 0, res.out);
    assert.match(res.out, /no answer within 2 seconds/);
    assert.match(res.out, /proxy/i);
    assert.match(res.out, /install\.(sh|ps1)/);
    assert.match(res.out, /Next: /);
  });

  // Stands a shell script in for the binary, so Unix only.
  describe('the wrapper and signals', { skip: windows }, () => {
    function wrapper(name, body) {
      const dir = fresh(`npm/${name}`);
      fs.cpSync(path.join(root, 'packages', 'npm'), dir, { recursive: true, filter: (f) => path.basename(f) !== 'vendor' });
      fs.mkdirSync(path.join(dir, 'vendor'));
      fs.writeFileSync(path.join(dir, 'vendor', 'preci'), `#!/bin/sh\n${body}\n`, { mode: 0o755 });
      return spawn(process.execPath, [path.join(dir, 'bin', 'preci.js')], { stdio: ['ignore', 'pipe', 'inherit'] });
    }
    const closed = (child) => new Promise((resolve) => child.on('close', (code, signal) => resolve({ code, signal })));

    for (const signal of ['SIGTERM', 'SIGHUP']) {
      test(`${signal} sent to the wrapper reaches preci`, async () => {
        const child = wrapper(signal, `trap 'exit 42' ${signal.slice(3)}\necho ready\ni=0; while [ $i -lt 100 ]; do sleep 0.1; i=$((i+1)); done`);
        const end = closed(child);
        await new Promise((resolve) => child.stdout.once('data', resolve));
        child.kill(signal);
        assert.deepEqual(await end, { code: 42, signal: null });
      });
    }

    // SIGPIPE is one Node ignores, so re-raising it would not end the wrapper.
    for (const [signal, code] of [['PIPE', 141], ['TERM', 143]]) {
      test(`preci killed by SIG${signal} exits ${code}`, async () => {
        const child = wrapper(`killed-${signal}`, `kill -${signal} $$`);
        assert.deepEqual(await closed(child), { code, signal: null });
      });
    }
  });

  test('a refused upgrade keeps the installed command working', async () => {
    const dir = fresh('npm/upgrade');
    const first = await npm(['install', '--global', tarball], npmEnv(dir, 'good'));
    assert.equal(first.code, 0, first.out);
    const before = shims(dir);
    const res = await npm(['install', '--global', tarball], npmEnv(dir, 'corrupt'));
    assert.notEqual(res.code, 0, res.out);
    assert.deepEqual(shims(dir), before);
    const out = await run(process.execPath, [path.join(installed(dir), 'bin', 'preci.js'), '--version'], npmEnv(dir, 'absent'));
    assert.equal(out.out.trim(), `preci ${version}`);
  });
});

// The commands npm created in the prefix, dangling symlinks included.
function shims(dir) {
  const bin = windows ? path.join(dir, 'prefix') : path.join(dir, 'prefix', 'bin');
  if (!fs.existsSync(bin)) return [];
  return fs.readdirSync(bin).filter((f) => /^preci(\.cmd|\.ps1)?$/.test(f)).sort();
}

// Runs the npm shim keeping stdout apart from stderr.
function execRun(script, env) {
  return new Promise((resolve, reject) => {
    const child = spawn(process.execPath, [script, '--version'], { env: { ...process.env, ...env }, windowsHide: true });
    let stdout = '';
    child.stdout.on('data', (d) => (stdout += d));
    child.stderr.resume();
    child.on('error', reject);
    child.on('close', (code) => resolve({ stdout, code }));
  });
}
