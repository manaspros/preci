import { existsSync } from "node:fs";
import path from "node:path";

import * as vscode from "vscode";

import { publish, toProblems } from "./problems";
import {
  INSTALL_URL,
  Preci,
  exec,
  failedChecks,
  formatDigest,
  isFile,
  statusBar,
  verdict,
  type About,
  type Report,
  type Result,
  type State,
} from "./preci";
import { ChecksView } from "./view";

const SEVERITY = {
  error: vscode.DiagnosticSeverity.Error,
  warning: vscode.DiagnosticSeverity.Warning,
  info: vscode.DiagnosticSeverity.Information,
};

export function activate(context: vscode.ExtensionContext): void {
  // The manifest already keeps the extension off in untrusted workspaces.
  if (!vscode.workspace.isTrusted) return;

  const folders = vscode.workspace.workspaceFolders ?? [];
  const folder = (folders.find((f) => isGit(f.uri.fsPath)) ?? folders[0])?.uri.fsPath;
  const preci = new Preci({
    configured: () => vscode.workspace.getConfiguration("preci").get<string>("path", ""),
    trusted: () => vscode.workspace.isTrusted,
    cwd: folder ?? process.cwd(),
    env: process.env,
    platform: process.platform,
    exists: isFile,
    exec,
  });

  const diagnostics = vscode.languages.createDiagnosticCollection("preci");
  const output = vscode.window.createOutputChannel("preci");
  const view = new ChecksView();
  const bar = vscode.window.createStatusBarItem(vscode.StatusBarAlignment.Left);
  context.subscriptions.push(
    diagnostics,
    output,
    bar,
    vscode.window.registerTreeDataProvider("preci.checks", view),
  );

  let root = folder;
  let last: Report | undefined;
  let running = false;
  // Counts what has been shown, so a slow refresh never replaces a newer result.
  let shown = 0;

  const setState = (state: State, about?: About) => {
    const { text, label } = statusBar(state, about);
    bar.text = text;
    bar.accessibilityInformation = { label };
    bar.command =
      state === "missing" ? "preci.setup" : state === "no_runs" ? "preci.run" : "preci.showDigest";
    bar.show();
  };

  const showVerdict = (report: Report, old: boolean) =>
    setState(verdict(report), { last: old, partial: report.partial });

  /** `old`: nobody saw this run end. */
  const show = (report: Report, old = false) => {
    shown++;
    last = report;
    const problems = toProblems(report, root!);
    const config = path.join(root!, ".preci.yml");
    const fallback = isFile(config) ? config : root!;
    publish<vscode.Diagnostic>(
      { clear: () => diagnostics.clear(), set: (file, items) => diagnostics.set(vscode.Uri.file(file), items) },
      problems,
      fallback,
      (p) => {
        const range = new vscode.Range(p.line, 0, p.line, Number.MAX_SAFE_INTEGER);
        const item = new vscode.Diagnostic(range, p.message, SEVERITY[p.severity]);
        item.source = "preci";
        return item;
      },
    );
    view.show(report, problems);
    showVerdict(report, old);
  };

  const install = () => vscode.env.openExternal(vscode.Uri.parse(INSTALL_URL));

  /** Say why there is no result. Returns the value when there is one. */
  const unwrap = <T>(result: Result<T>): T | undefined => {
    if (result.kind === "ok") return result.value;
    if (result.kind === "missing") {
      setState("missing");
      void install();
    } else if (result.kind === "message") {
      if (result.code === 2) setState("approval");
      output.appendLine(result.text);
      void vscode.window.showWarningMessage(result.text);
    }
    return undefined;
  };

  /** True when there is a repo to work in; finds its root on the way. */
  const inRepo = async (): Promise<boolean> => {
    const repo = folder ? await preci.repo() : undefined;
    if (repo?.kind !== "ok") {
      const text = repo?.kind === "message" ? repo.text : "Open a folder with a git repository. Run `git init` in it.";
      void vscode.window.showWarningMessage(text);
      return false;
    }
    root = repo.value.root;
    return true;
  };

  const run = async (only: string[] = []) => {
    if (running) {
      void vscode.window.showInformationMessage("preci is already running the checks.");
      return;
    }
    running = true;
    try {
      if (!(await inRepo())) return;
      setState("running");
      const result = await vscode.window.withProgress(
        { location: vscode.ProgressLocation.Window, title: "preci: running checks" },
        () => preci.run(only),
      );
      if (result.kind !== "ok") {
        if (last) showVerdict(last, true);
        else setState("no_runs");
      }
      const value = unwrap(result);
      if (value) show(value.report);
    } finally {
      running = false;
    }
  };

  /** Load the last run without bothering anyone when there is none. */
  const refresh = async (old = true) => {
    if (running || !folder) return;
    const before = shown;
    const status = await preci.status();
    if (status.kind === "missing") return setState("missing");
    const digest = await preci.digest();
    if (running || shown !== before) return;
    if (digest.kind === "ok") show(digest.value, old);
    else setState("no_runs");
    if (status.kind === "ok" && status.value.waitingForApproval > 0) setState("approval");
  };

  context.subscriptions.push(
    vscode.commands.registerCommand("preci.run", () => run()),
    vscode.commands.registerCommand("preci.rerunFailed", async () => {
      if (!last) await refresh();
      const failed = last ? failedChecks(last) : [];
      if (failed.length) return run(failed);
      void vscode.window.showInformationMessage("No failed checks to rerun. Use preci: Run checks.");
    }),
    vscode.commands.registerCommand("preci.showDigest", async () => {
      if (!(await inRepo())) return;
      const report = unwrap(await preci.digest());
      if (!report) return;
      output.clear();
      output.append(formatDigest(report));
      output.show(true);
    }),
    vscode.commands.registerCommand("preci.setup", () => {
      const program = preci.program();
      if (!program) return install();
      // The terminal starts preci itself with these arguments, with no shell in between.
      vscode.window
        .createTerminal({ name: "preci setup", shellPath: program, shellArgs: ["setup"], cwd: folder })
        .show();
    }),
  );

  void (async () => {
    if (!folder) return;
    const repo = await preci.repo();
    if (repo.kind !== "ok") return;
    root = repo.value.root;
    // preci writes `done` when a run ends, whoever started it.
    const watcher = vscode.workspace.createFileSystemWatcher(
      new vscode.RelativePattern(vscode.Uri.file(repo.value.commonDir), "preci/runs/*/done"),
    );
    watcher.onDidCreate(() => void refresh(false));
    watcher.onDidChange(() => void refresh(false));
    context.subscriptions.push(watcher);
    await refresh();
  })().catch((error) => output.appendLine(String(error)));
}

function isGit(dir: string): boolean {
  // In a linked worktree `.git` is a file.
  return existsSync(path.join(dir, ".git"));
}
