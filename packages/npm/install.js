// Downloads the preci binary for this machine and verifies its SHA-256 before
// putting it in vendor/. Runs as postinstall, and from bin/preci.js when install
// scripts were disabled. Writes only to stderr: stdout belongs to preci.
//
// PRECI_DOWNLOAD_BASE overrides the URL of the directory holding the archives.
// PRECI_DOWNLOAD_TIMEOUT is how many seconds one download may take (default 300).

'use strict';

const { execFileSync } = require('node:child_process');
const { createHash } = require('node:crypto');
const fs = require('node:fs');
const path = require('node:path');

const manifest = require('./package.json');

const windows = process.platform === 'win32';
const exe = windows ? 'preci.exe' : 'preci';
const binaryPath = path.join(__dirname, 'vendor', exe);
const retry = `npm install --global ${manifest.name}@${manifest.version}`;

function target() {
  const arch = { x64: 'x86_64', arm64: 'aarch64' }[process.arch];
  const os = { linux: 'unknown-linux-musl', darwin: 'apple-darwin', win32: 'pc-windows-msvc' }[process.platform];
  if (!arch || !os) throw new Error(`there is no preci build for ${process.platform}/${process.arch}.`);
  return `${arch}-${os}`;
}

async function download(url, what) {
  const seconds = Number(process.env.PRECI_DOWNLOAD_TIMEOUT) || 300;
  try {
    const res = await fetch(url, { signal: AbortSignal.timeout(seconds * 1000) });
    if (!res.ok) throw new Error(`HTTP ${res.status}`);
    return Buffer.from(await res.arrayBuffer());
  } catch (error) {
    const why = error.name === 'TimeoutError' ? `no answer within ${seconds} seconds` : (error.cause?.message ?? error.message);
    throw new DownloadError(`could not download ${what} ${url} (${why}).`);
  }
}

class DownloadError extends Error {}

function releases() {
  return `${manifest.repository.url.replace(/^git\+/, '').replace(/\.git$/, '')}/releases`;
}

async function install() {
  const base = (process.env.PRECI_DOWNLOAD_BASE || `${releases()}/download/v${manifest.version}`).replace(/\/$/, '');
  const archive = `preci-${target()}.${windows ? 'zip' : 'tar.gz'}`;

  const bytes = await download(`${base}/${archive}`, 'the archive');
  const sums = await download(`${base}/${archive}.sha256`, 'the checksum file');
  const expected = sums.toString('utf8').trim().split(/\s+/)[0].toLowerCase();
  if (!/^[0-9a-f]{64}$/.test(expected)) throw new Error(`the checksum file for ${archive} holds no SHA-256 checksum.`);
  const actual = createHash('sha256').update(bytes).digest('hex');
  if (actual !== expected) {
    throw new Error(`checksum mismatch for ${archive} (expected ${expected}, got ${actual}).`);
  }

  // Unpack beside the final place, then rename, so a failure leaves no binary.
  const tmp = fs.mkdtempSync(path.join(__dirname, '.download-'));
  try {
    fs.writeFileSync(path.join(tmp, archive), bytes);
    // bsdtar in System32 reads zip; a GNU tar found on PATH would not.
    const tar = windows ? path.join(process.env.SystemRoot, 'System32', 'tar.exe') : 'tar';
    execFileSync(tar, ['-xf', archive], { cwd: tmp, stdio: ['ignore', 'ignore', 'inherit'], windowsHide: true });
    const unpacked = path.join(tmp, exe);
    fs.chmodSync(unpacked, 0o755);
    execFileSync(unpacked, ['--version'], { stdio: 'ignore', windowsHide: true });
    fs.mkdirSync(path.dirname(binaryPath), { recursive: true });
    fs.renameSync(unpacked, binaryPath);
  } finally {
    fs.rmSync(tmp, { recursive: true, force: true });
  }
}

function report(error) {
  let help = '';
  if (error instanceof DownloadError) {
    const script = windows ? `irm ${releases()}/latest/download/install.ps1 | iex` : `curl -fsSL ${releases()}/latest/download/install.sh | sh`;
    help =
      'This download ignores HTTPS_PROXY. Behind a proxy, install without npm instead:\n' +
      `  ${script}\n`;
  }
  process.stderr.write(`preci: ${error.message} No binary was installed.\n${help}Next: ${retry}\n`);
}

// When a global install fails, npm removes the package but keeps the `preci`
// command it had already linked, which then fails with "cannot find module".
// Remove that command, unless an older version is waiting to be restored.
function removeCommand() {
  const prefix = process.env.npm_config_prefix;
  if (process.env.npm_config_global !== 'true' || !prefix) return;
  // npm sets the version being replaced aside as `.<name>-<random>`.
  const aside = `.${path.basename(__dirname)}-`;
  if (fs.readdirSync(path.dirname(__dirname)).some((f) => f.startsWith(aside))) return;

  const script = `node_modules/${manifest.name}/bin/preci.js`;
  const bin = windows ? prefix : path.join(prefix, 'bin');
  for (const name of windows ? ['preci', 'preci.cmd', 'preci.ps1'] : ['preci']) {
    const command = path.join(bin, name);
    try {
      // A symlink on Unix, a small script naming the target on Windows.
      const target = windows ? fs.readFileSync(command, 'utf8') : fs.readlinkSync(command);
      if (target.replaceAll('\\', '/').includes(script)) fs.unlinkSync(command);
    } catch {
      // Not there, or not ours.
    }
  }
}

module.exports = { binaryPath, install, report };

if (require.main === module) {
  install().catch((error) => {
    report(error);
    removeCommand();
    process.exitCode = 1;
  });
}
