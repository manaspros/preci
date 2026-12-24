// Builds one release archive and its .sha256 file. Used by the release workflow
// and by the installer tests, so both produce the same layout.
//
//   node packaging/scripts/package.mjs --target <triple> --binary <path> --out <dir>

import { execFileSync } from 'node:child_process';
import { createHash } from 'node:crypto';
import fs from 'node:fs';
import path from 'node:path';
import { fileURLToPath } from 'node:url';
import { parseArgs } from 'node:util';

const root = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '..', '..');

export const TARGETS = [
  'x86_64-unknown-linux-musl',
  'aarch64-unknown-linux-musl',
  'x86_64-apple-darwin',
  'aarch64-apple-darwin',
  'x86_64-pc-windows-msvc',
  'aarch64-pc-windows-msvc',
];

export const archiveName = (target) => `preci-${target}.${target.includes('windows') ? 'zip' : 'tar.gz'}`;

export function hostTarget() {
  const arch = { x64: 'x86_64', arm64: 'aarch64' }[process.arch];
  const os = { linux: 'unknown-linux-musl', darwin: 'apple-darwin', win32: 'pc-windows-msvc' }[process.platform];
  if (!arch || !os) throw new Error(`no preci release target for ${process.platform}/${process.arch}`);
  return `${arch}-${os}`;
}

export function packageBinary({ target, binary, outDir }) {
  if (!TARGETS.includes(target)) throw new Error(`unknown target ${target}`);
  const windows = target.includes('windows');
  const exe = windows ? 'preci.exe' : 'preci';
  fs.mkdirSync(outDir, { recursive: true });
  const staging = fs.mkdtempSync(path.join(outDir, '.staging-'));
  const archive = path.resolve(outDir, archiveName(target));
  try {
    fs.copyFileSync(binary, path.join(staging, exe));
    fs.chmodSync(path.join(staging, exe), 0o755);
    fs.copyFileSync(path.join(root, 'LICENSE'), path.join(staging, 'LICENSE'));
    fs.rmSync(archive, { force: true });
    // Windows archives are built on Windows, where System32 tar (bsdtar) writes zip.
    // Git's GNU tar, which may be first on PATH, cannot.
    const tar = process.platform === 'win32' ? path.join(process.env.SystemRoot, 'System32', 'tar.exe') : 'tar';
    const flags = windows ? ['-a', '-cf'] : ['-czf'];
    execFileSync(tar, [...flags, archive, exe, 'LICENSE'], { cwd: staging });
  } finally {
    fs.rmSync(staging, { recursive: true, force: true });
  }
  const hash = createHash('sha256').update(fs.readFileSync(archive)).digest('hex');
  fs.writeFileSync(`${archive}.sha256`, `${hash}  ${archiveName(target)}\n`);
  return archive;
}

if (process.argv[1] === fileURLToPath(import.meta.url)) {
  const { values } = parseArgs({
    options: { target: { type: 'string' }, binary: { type: 'string' }, out: { type: 'string' } },
  });
  console.log(packageBinary({ target: values.target, binary: values.binary, outDir: values.out }));
}
