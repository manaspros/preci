// Downloads VS Code and runs extension.test.ts in it against a fake preci. CI only.
//
// The fake preci is `node` itself: `preci.path` points at it, so `preci run --json` becomes
// `node run --json`, which runs run.js in the repo. No shell or script wrapper on any OS.

import { execFileSync } from "node:child_process";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";

import { runTests } from "@vscode/test-electron";

const report = {
  id: "r_00000001",
  checks: [
    {
      name: "unit",
      status: "failed",
      duration_ms: 12,
      failures: [{ check: "unit", file: "src/a b.js", line: 3, message: "expected 1, got 2" }],
    },
  ],
  guard: [],
};

async function main(): Promise<void> {
  // The real path, so it matches what git reports (macOS links /var to /private/var).
  const temp = fs.realpathSync.native(fs.mkdtempSync(path.join(os.tmpdir(), "pv ")));
  const repo = path.join(temp, "repo");
  const userData = path.join(temp, "u");
  fs.mkdirSync(path.join(repo, "src"), { recursive: true });
  fs.mkdirSync(path.join(userData, "User"), { recursive: true });
  execFileSync("git", ["init", "--quiet"], { cwd: repo, windowsHide: true });
  fs.writeFileSync(path.join(repo, "src", "a b.js"), "\n\n\n");
  fs.writeFileSync(
    path.join(repo, "run.js"),
    `process.stdout.write(${JSON.stringify(JSON.stringify(report))}); process.exitCode = 1;`,
  );
  fs.writeFileSync(path.join(repo, "status.js"), `process.stdout.write("{}");`);
  fs.writeFileSync(path.join(repo, "digest.js"), `process.exitCode = 1;`);
  fs.writeFileSync(
    path.join(userData, "User", "settings.json"),
    JSON.stringify({ "preci.path": process.execPath, "security.workspace.trust.enabled": false }),
  );

  try {
    await runTests({
      extensionDevelopmentPath: path.resolve(__dirname, "../../.."),
      extensionTestsPath: path.resolve(__dirname, "extension.test.js"),
      launchArgs: [repo, "--disable-extensions", `--user-data-dir=${userData}`],
    });
  } finally {
    fs.rmSync(temp, { recursive: true, force: true, maxRetries: 5 });
  }
}

main().catch((error) => {
  console.error(error);
  process.exit(1);
});
