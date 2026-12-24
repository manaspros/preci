// Everything about talking to the preci command line. It does not import `vscode`,
// so `node --test` can cover it.

import { execFile } from "node:child_process";
import fs from "node:fs";
import path from "node:path";

export const INSTALL_URL = "https://github.com/manaspros/preci#install";

export interface Failure {
  testId?: string;
  file?: string;
  line?: number;
  message: string;
}

export interface Check {
  name: string;
  status: string;
  skipped?: string;
  durationMs: number;
  failures: Failure[];
  notStarted?: { reason: string; fix: string };
  eval?: { verdict: string; why: string };
  quarantined: string[];
  ranOn?: string;
}

export interface GuardFlag {
  file?: string;
  line?: number;
  message: string;
}

export interface Report {
  id: string;
  checks: Check[];
  guard: GuardFlag[];
  guardMode: string;
  changedDuringRun: boolean;
  /** Why the shared checks did not run, when they did not. */
  sharedMissing?: string;
  /** Someone chose some of the checks, for example to run the failed ones again. */
  partial: boolean;
}

export type Verdict = "passed" | "shared_missing" | "failed" | "blocked" | "timed_out" | "nothing_ran";

export type Result<T> =
  | { kind: "ok"; value: T }
  | { kind: "untrusted" }
  | { kind: "missing" }
  | { kind: "message"; code: number; text: string };

export interface Output {
  code: number;
  stdout: string;
  stderr: string;
}

export type Exec = (program: string, args: readonly string[], options: { cwd: string }) => Promise<Output>;

/** Run a program with an argument list. No shell, and no console window on Windows. */
export const exec: Exec = (program, args, options) =>
  new Promise((resolve, reject) => {
    execFile(
      program,
      [...args],
      { cwd: options.cwd, windowsHide: true, maxBuffer: 64 * 1024 * 1024 },
      (error, stdout, stderr) => {
        if (error && typeof error.code !== "number") reject(error);
        else resolve({ code: (error?.code as number) ?? 0, stdout, stderr });
      },
    );
  });

/**
 * The full path of `name` on PATH. Node on Windows looks in the working folder first, so a bare
 * name would let a repo bring its own `preci.exe`. Relative PATH entries are skipped too.
 */
export function findProgram(
  name: string,
  env: NodeJS.ProcessEnv,
  platform: NodeJS.Platform,
  exists: (file: string) => boolean,
): string | undefined {
  const windows = platform === "win32";
  const paths = windows ? path.win32 : path.posix;
  const list = env.PATH ?? env.Path ?? "";
  for (const dir of list.split(windows ? ";" : ":")) {
    if (!paths.isAbsolute(dir)) continue;
    for (const file of windows ? [`${name}.exe`, `${name}.com`] : [name]) {
      const full = paths.join(dir, file);
      if (exists(full)) return full;
    }
    // `npm install -g preci` puts only a .cmd file on PATH, and that needs a shell. Use the
    // program the package downloaded next to it.
    if (windows && exists(paths.join(dir, `${name}.cmd`))) {
      const full = paths.join(dir, "node_modules", name, "vendor", `${name}.exe`);
      if (exists(full)) return full;
    }
  }
  return undefined;
}

export function isFile(file: string): boolean {
  try {
    return fs.statSync(file).isFile();
  } catch {
    return false;
  }
}

export interface Options {
  /** The `preci.path` setting; empty means "find it on PATH". */
  configured: () => string;
  trusted: () => boolean;
  cwd: string;
  env: NodeJS.ProcessEnv;
  platform: NodeJS.Platform;
  exists: (file: string) => boolean;
  exec: Exec;
}

export class Preci {
  constructor(private readonly options: Options) {}

  /** The preci program, or nothing when it is not there or the workspace is not trusted. */
  program(): string | undefined {
    const { configured, trusted, env, platform, exists } = this.options;
    if (!trusted()) return undefined;
    const set = configured();
    if (!set) return findProgram("preci", env, platform, exists);
    return path.isAbsolute(set) && exists(set) ? set : undefined;
  }

  run(only: string[] = []): Promise<Result<{ report: Report; code: number }>> {
    const args = ["run", "--json"];
    // One argument with `=`, so a check name can never be read as a flag.
    if (only.length) args.push(`--only=${only.join(",")}`);
    return this.json(args, (stdout, code) => {
      const report = parseReport(stdout);
      return report && { report, code };
    });
  }

  digest(): Promise<Result<Report>> {
    return this.json(["digest", "--json"], parseReport);
  }

  status(): Promise<Result<{ waitingForApproval: number }>> {
    return this.json(["status", "--json"], (stdout) => {
      const value = object(parseJson(stdout));
      return value && { waitingForApproval: number(value.waiting_for_approval) ?? 0 };
    });
  }

  /** The repo's top folder and its git common dir, where preci keeps its runs. */
  async repo(): Promise<Result<{ root: string; commonDir: string }>> {
    const { trusted, env, platform, exists, cwd } = this.options;
    if (!trusted()) return { kind: "untrusted" };
    const git = findProgram("git", env, platform, exists);
    const text = "git is not on your PATH. Install git, then run `git --version`.";
    if (!git) return { kind: "message", code: 1, text };
    const out = await this.options.exec(git, ["rev-parse", "--show-toplevel", "--git-common-dir"], { cwd });
    const [top, common] = out.stdout.split(/\r?\n/);
    if (out.code !== 0 || !top || !common) {
      return { kind: "message", code: out.code, text: "This folder is not a git repository. Run `git init`." };
    }
    return { kind: "ok", value: { root: path.resolve(top), commonDir: path.resolve(cwd, common) } };
  }

  private async json<T>(
    args: string[],
    read: (stdout: string, code: number) => T | undefined,
  ): Promise<Result<T>> {
    const { trusted, configured, cwd } = this.options;
    if (!trusted()) return { kind: "untrusted" };
    const set = configured();
    if (set && !path.isAbsolute(set)) {
      const text = "The preci.path setting must be a full path. Change it, then run `preci --version`.";
      return { kind: "message", code: 1, text };
    }
    const program = this.program();
    if (!program) return { kind: "missing" };
    let out: Output;
    try {
      out = await this.options.exec(program, args, { cwd });
    } catch (error) {
      const failed = error as NodeJS.ErrnoException;
      if (failed.code === "ENOENT") return { kind: "missing" };
      const text = `preci could not be run: ${failed.message}. Run \`preci doctor\`.`;
      return { kind: "message", code: 1, text };
    }
    const value = read(out.stdout, out.code);
    if (value !== undefined) return { kind: "ok", value };
    const said = out.stderr.trim() || out.stdout.trim();
    const text = said || `preci ${args[0]} printed nothing (exit code ${out.code}). Run \`preci doctor\`.`;
    return { kind: "message", code: out.code, text };
  }
}

function parseJson(text: string): unknown {
  try {
    return JSON.parse(text);
  } catch {
    return undefined;
  }
}

function object(value: unknown): Record<string, unknown> | undefined {
  return typeof value === "object" && value !== null && !Array.isArray(value)
    ? (value as Record<string, unknown>)
    : undefined;
}

function list(value: unknown): Record<string, unknown>[] {
  return Array.isArray(value) ? value.map(object).filter((v) => v !== undefined) : [];
}

function string(value: unknown): string | undefined {
  return typeof value === "string" ? value : undefined;
}

function number(value: unknown): number | undefined {
  return typeof value === "number" ? value : undefined;
}

function check(raw: Record<string, unknown>): Check {
  // A skipped check's status is `{"skipped": "<reason>"}`; every other one is a word.
  const skipped = string(object(raw.status)?.skipped);
  const notStarted = object(raw.not_started);
  const evaluated = object(raw.eval);
  return {
    name: string(raw.name) ?? "?",
    status: skipped ? "skipped" : (string(raw.status) ?? "unknown"),
    skipped,
    durationMs: number(raw.duration_ms) ?? 0,
    failures: list(raw.failures).map((f) => ({
      testId: string(f.test_id),
      file: string(f.file),
      line: number(f.line),
      message: string(f.message) ?? "failed",
    })),
    notStarted: notStarted && { reason: string(notStarted.reason) ?? "", fix: string(notStarted.fix) ?? "" },
    eval: evaluated && { verdict: string(evaluated.verdict) ?? "unknown", why: string(evaluated.why) ?? "" },
    quarantined: Array.isArray(raw.quarantined) ? raw.quarantined.filter((t) => typeof t === "string") : [],
    ranOn: string(raw.ran_on),
  };
}

/** A run report from `preci run --json` or `preci digest --json`. Unknown fields are ignored. */
export function parseReport(text: string): Report | undefined {
  const raw = object(parseJson(text));
  const id = string(raw?.id);
  if (!raw || !id || !Array.isArray(raw.checks)) return undefined;
  const changed = object(raw.changed_during_run);
  return {
    id,
    checks: list(raw.checks).map(check),
    guard: list(raw.guard).map((g) => ({
      file: string(g.file),
      line: number(g.line),
      message: string(g.message) ?? "guard flag",
    })),
    // Reports saved before the field existed count as `block`, as in preci itself.
    guardMode: string(raw.guard_mode) ?? "block",
    changedDuringRun: Boolean(changed?.head) || (Array.isArray(changed?.tracked) && changed.tracked.length > 0),
    sharedMissing: string(raw.shared_missing),
    partial: raw.partial === true,
  };
}

const RAN_OK = ["passed", "cached", "skipped"];

/** What the run's exit code says, worked out the way preci does it. Unknown is never a pass. */
export function verdict(report: Report): Verdict {
  if (report.guardMode === "block" && report.guard.length) return "blocked";
  if (report.checks.some((c) => !RAN_OK.includes(c.status) && c.status !== "timed_out")) return "failed";
  if (report.checks.some((c) => c.status === "timed_out")) return "timed_out";
  if (report.changedDuringRun) return "failed";
  if (report.checks.every((c) => c.status === "skipped")) return "nothing_ran";
  return report.sharedMissing === undefined ? "passed" : "shared_missing";
}

export function failedChecks(report: Report): string[] {
  return report.checks.filter((c) => !RAN_OK.includes(c.status)).map((c) => c.name);
}

const WORDS: Record<string, string> = {
  passed: "passed",
  cached: "passed (cached)",
  failed: "failed",
  timed_out: "timed out",
  skipped: "skipped",
};

/** One check in words, such as `failed, eval regressed`. */
export function describe(c: Check): string {
  const words = [c.notStarted && !c.failures.length ? "could not start" : (WORDS[c.status] ?? c.status)];
  if (c.skipped) words.push(c.skipped.replaceAll("_", " "));
  if (c.eval) words.push(`eval ${c.eval.verdict.replaceAll("_", " ")}`);
  if (c.quarantined.length) words.push(`${c.quarantined.length} quarantined`);
  if (c.ranOn) words.push(`on ${c.ranOn}`);
  return words.join(", ");
}

export function formatDigest(report: Report): string {
  const lines = [`preci run ${report.id}: ${words(verdict(report), report)}`];
  if (report.sharedMissing !== undefined) lines.push(`The shared checks did not run: ${report.sharedMissing}`);
  for (const flag of report.guard) {
    lines.push(`guard: ${flag.message}${flag.file ? ` (${flag.file})` : ""}`);
  }
  for (const c of report.checks) {
    lines.push(`${c.name}: ${describe(c)}`);
    if (c.notStarted) lines.push(`  ${c.notStarted.reason}. ${c.notStarted.fix}.`);
    if (c.eval) lines.push(`  eval ${c.eval.verdict.replaceAll("_", " ")}: ${c.eval.why}`);
    for (const test of c.quarantined) lines.push(`  quarantined: ${test}`);
    for (const f of c.failures) {
      const at = f.file ? `${f.file}${f.line ? `:${f.line}` : ""} ` : "";
      lines.push(`  ${at}${f.message}`);
    }
  }
  lines.push(`For more, run \`preci explain ${report.id}\`.`);
  return lines.join("\n") + "\n";
}

export type State = Verdict | "running" | "missing" | "approval" | "no_runs";

const BAR: Record<State, [icon: string, words: string]> = {
  passed: ["pass", "passed"],
  shared_missing: ["warning", "passed, shared checks not run"],
  failed: ["error", "failed"],
  blocked: ["shield", "blocked by the guard"],
  timed_out: ["clock", "timed out"],
  nothing_ran: ["circle-slash", "nothing ran"],
  running: ["sync~spin", "running"],
  missing: ["cloud-download", "not installed"],
  approval: ["warning", "needs approval"],
  no_runs: ["play", "no runs yet"],
};

const NOT_A_RESULT: State[] = ["running", "missing", "approval", "no_runs"];

/** What there is to know about a result besides its verdict. */
export interface About {
  /** It is from before the editor was opened or before the last try, so the files may have changed. */
  last?: boolean;
  partial?: boolean;
}

function words(state: State, about: About): string {
  const said = BAR[state][1];
  if (NOT_A_RESULT.includes(state)) return said;
  const when = !about.last ? said : state === "nothing_ran" ? `${said} in the last run` : `last run ${said}`;
  return about.partial ? `${when} (some checks only)` : when;
}

export function statusBar(state: State, about: About = {}): { text: string; label: string } {
  const label = `preci: ${words(state, about)}`;
  return { text: `$(${BAR[state][0]}) ${label}`, label };
}
