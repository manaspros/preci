// Turns a run report into entries for the Problems panel. It does not import `vscode`,
// so `node --test` can cover it.

import nodePath from "node:path";

import { describe, type Report } from "./preci";

export interface Problem {
  /** Full path of a file inside the repo. Without one the problem belongs to the check. */
  path?: string;
  check: string;
  /** Counted from 0, as the editor does. preci counts from 1. */
  line: number;
  message: string;
  severity: "error" | "warning" | "info";
}

export function toProblems(report: Report, root: string, path: nodePath.PlatformPath = nodePath): Problem[] {
  const inside = (file: string | undefined): string | undefined => {
    if (!file) return undefined;
    const full = path.resolve(root, file);
    const rest = path.relative(root, full);
    const outside = !rest || rest === ".." || rest.startsWith(`..${path.sep}`) || path.isAbsolute(rest);
    return outside ? undefined : full;
  };
  const at = (
    check: string,
    file: string | undefined,
    line: number | undefined,
    message: string,
    severity: Problem["severity"],
  ): Problem => {
    const linked = inside(file);
    const where = linked || !file ? "" : `${file}: `;
    return {
      path: linked,
      check,
      line: Math.max((line ?? 1) - 1, 0),
      message: linked ? message : `${check}: ${where}${message}`,
      severity,
    };
  };

  const problems: Problem[] = [];
  for (const flag of report.guard) {
    problems.push(at("guard", flag.file, flag.line, flag.message, "warning"));
  }
  for (const c of report.checks) {
    for (const f of c.failures) {
      const quarantined = f.testId !== undefined && c.quarantined.includes(f.testId);
      const message = quarantined ? `quarantined: ${f.message}` : f.message;
      problems.push(at(c.name, f.file, f.line, message, quarantined ? "info" : "error"));
    }
    if (!c.failures.length && (c.status === "failed" || c.status === "timed_out")) {
      const why = c.eval
        ? `eval ${c.eval.verdict.replaceAll("_", " ")}: ${c.eval.why}`
        : c.notStarted
          ? `${c.notStarted.reason}. ${c.notStarted.fix}.`
          : `${describe(c)}. Run \`preci log ${c.name}\`.`;
      problems.push(at(c.name, undefined, undefined, why, "error"));
    }
  }
  return problems;
}

/** Replace what the previous run put in the Problems panel. */
export function publish<D>(
  collection: { clear(): void; set(key: string, diagnostics: D[]): void },
  problems: Problem[],
  fallback: string,
  make: (problem: Problem) => D,
): void {
  collection.clear();
  const files = new Map<string, D[]>();
  for (const problem of problems) {
    const key = problem.path ?? fallback;
    const items = files.get(key) ?? [];
    items.push(make(problem));
    files.set(key, items);
  }
  for (const [key, items] of files) collection.set(key, items);
}
