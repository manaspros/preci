import assert from "node:assert/strict";
import path from "node:path";
import { test } from "node:test";

import { parseReport, type Report } from "../src/preci";
import { publish, toProblems, type Problem } from "../src/problems";

const root = path.resolve("repo");

function report(checks: object[], extra: object = {}): Report {
  const parsed = parseReport(JSON.stringify({ id: "r_0000abcd", checks, ...extra }));
  assert.ok(parsed);
  return parsed;
}

function failure(extra: object): object {
  return { check: "unit", message: "expected 1, got 2", ...extra };
}

test("failures become problems with file and line", () => {
  const problems = toProblems(
    report([
      {
        name: "unit",
        status: "failed",
        failures: [
          failure({ file: "src/a.ts", line: 7, test_id: "adds" }),
          failure({ file: null, line: null }),
        ],
      },
    ]),
    root,
  );
  assert.equal(problems.length, 2);
  assert.equal(problems[0].path, path.join(root, "src", "a.ts"));
  assert.equal(problems[0].line, 6);
  assert.match(problems[0].message, /expected 1, got 2/);
  assert.equal(problems[0].severity, "error");
  assert.equal(problems[1].path, undefined);
  assert.equal(problems[1].check, "unit");
  assert.match(problems[1].message, /^unit: /);
});

test("a check that failed without failures still shows up", () => {
  const problems = toProblems(
    report([
      {
        name: "lint",
        status: "failed",
        failures: [],
        not_started: { program: "eslint", reason: "`eslint` is not installed", fix: "Install it" },
      },
      { name: "slow", status: "timed_out", failures: [] },
      { name: "eval", status: "failed", failures: [], eval: { verdict: "regressed", why: "mean score fell" } },
    ]),
    root,
  );
  assert.deepEqual(
    problems.map((p) => p.check),
    ["lint", "slow", "eval"],
  );
  assert.match(problems[0].message, /not installed/);
  assert.match(problems[1].message, /timed out/);
  assert.match(problems[2].message, /regressed: mean score fell/);
});

test("quarantined failures are shown as quarantined, not as errors", () => {
  const [problem] = toProblems(
    report([
      {
        name: "unit",
        status: "passed",
        quarantined: ["adds"],
        failures: [failure({ file: "a.ts", line: 1, test_id: "adds" })],
      },
    ]),
    root,
  );
  assert.equal(problem.severity, "info");
  assert.match(problem.message, /quarantined/);
});

test("guard flags are warnings", () => {
  const [problem] = toProblems(
    report([], { guard: [{ rule: "test_file_deleted", file: "a.test.ts", line: null, message: "test file deleted" }] }),
    root,
  );
  assert.equal(problem.severity, "warning");
  assert.equal(problem.line, 0);
  assert.equal(problem.path, path.join(root, "a.test.ts"));
});

test("paths with spaces and Windows drives work", () => {
  const winRoot = "C:\\Users\\a b\\my repo";
  const win = toProblems(
    report([
      {
        name: "unit",
        status: "failed",
        failures: [
          failure({ file: "src dir/a b.ts", line: 1 }),
          failure({ file: "c:\\users\\a b\\my repo\\x.ts", line: 1 }),
        ],
      },
    ]),
    winRoot,
    path.win32,
  );
  assert.equal(win[0].path, "C:\\Users\\a b\\my repo\\src dir\\a b.ts");
  assert.equal(win[1].path?.toLowerCase(), "c:\\users\\a b\\my repo\\x.ts");
});

test("a file outside the repo is not linked", () => {
  const problems = toProblems(
    report([
      {
        name: "unit",
        status: "failed",
        failures: [
          failure({ file: "../other/a.ts", line: 3 }),
          failure({ file: "/etc/passwd", line: 3 }),
          failure({ file: "D:\\elsewhere\\a.ts", line: 3 }),
        ],
      },
    ]),
    "C:\\repo",
    path.win32,
  );
  for (const problem of problems) assert.equal(problem.path, undefined);
  assert.match(problems[0].message, /\.\.\/other\/a\.ts/);
});

test("a folder name that starts with two dots is inside the repo", () => {
  const [problem] = toProblems(
    report([{ name: "u", status: "failed", failures: [failure({ file: "..cache/a.ts", line: 1 })] }]),
    root,
  );
  assert.equal(problem.path, path.join(root, "..cache", "a.ts"));
});

test("problems of the previous run are cleared", () => {
  const collection = new Map<string, string[]>();
  const sink = {
    clear: () => collection.clear(),
    set: (key: string, items: string[]) => void collection.set(key, items),
  };
  const problem = (file: string | undefined, message: string): Problem => ({
    path: file,
    check: "unit",
    line: 0,
    message,
    severity: "error",
  });
  publish(sink, [problem("a", "one"), problem("a", "two"), problem(undefined, "three")], "fallback", (p) => p.message);
  assert.deepEqual([...collection], [["a", ["one", "two"]], ["fallback", ["three"]]]);
  publish(sink, [problem("b", "four")], "fallback", (p) => p.message);
  assert.deepEqual([...collection], [["b", ["four"]]]);
});
