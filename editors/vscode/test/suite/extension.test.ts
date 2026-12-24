// Runs inside the VS Code extension host, started by run.ts. CI only.

import assert from "node:assert/strict";
import path from "node:path";

import * as vscode from "vscode";

export async function run(): Promise<void> {
  const extension = vscode.extensions.getExtension("preci.preci");
  assert.ok(extension, "the extension is not loaded");
  await until(() => extension.isActive, "activates in a git repo");

  await vscode.commands.executeCommand("preci.run");

  const root = vscode.workspace.workspaceFolders![0].uri.fsPath;
  const file = vscode.Uri.file(path.join(root, "src", "a b.js"));
  await until(() => vscode.languages.getDiagnostics(file).length > 0, "the run command fills Problems");
  const [problem] = vscode.languages.getDiagnostics(file);
  assert.equal(problem.range.start.line, 2);
  assert.equal(problem.source, "preci");
  assert.match(problem.message, /expected 1, got 2/);
}

async function until(done: () => boolean, what: string): Promise<void> {
  for (let i = 0; i < 300; i++) {
    if (done()) return;
    await new Promise((resolve) => setTimeout(resolve, 100));
  }
  assert.fail(`timed out: ${what}`);
}
