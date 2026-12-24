import assert from "node:assert/strict";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import { test } from "node:test";

import {
  INSTALL_URL,
  Preci,
  exec,
  failedChecks,
  findProgram,
  formatDigest,
  parseReport,
  statusBar,
  verdict,
  type Exec,
  type Options,
} from "../src/preci";

const old = {
  id: "r_1",
  commit: "abc",
  checks: [{ name: "unit", status: "passed", duration_ms: 5, failures: [] }],
  guard: [],
};

type Call = { program: string; args: readonly string[]; options: object };

function fakeExec(answer: { code: number; stdout?: string; stderr?: string }, calls: Call[] = []): Exec {
  return async (program, args, options) => {
    calls.push({ program, args, options });
    return { stdout: "", stderr: "", ...answer };
  };
}

function client(extra: Partial<Options> = {}): Preci {
  return new Preci({
    configured: () => path.resolve("bin", "preci"),
    trusted: () => true,
    cwd: path.resolve("repo"),
    env: {},
    platform: process.platform,
    exists: () => true,
    exec: fakeExec({ code: 0, stdout: JSON.stringify(old) }),
    ...extra,
  });
}

test("old and new report shapes are read", () => {
  const before = parseReport(JSON.stringify(old));
  assert.equal(before?.checks[0].status, "passed");
  assert.equal(before?.checks[0].eval, undefined);
  assert.deepEqual(before?.checks[0].quarantined, []);

  const after = parseReport(
    JSON.stringify({
      ...old,
      future_field: { a: 1 },
      checks: [
        { name: "skip", status: { skipped: "condition" }, failures: [], ran_on: "host-1", surprise: true },
        {
          name: "eval",
          status: "failed",
          failures: [],
          eval: { verdict: "inconclusive", why: "4 cases, 5 needed", head_bp: 9000, extra: 1 },
          quarantined: ["flaky_one"],
        },
      ],
    }),
  );
  assert.equal(after?.checks[0].status, "skipped");
  assert.equal(after?.checks[0].skipped, "condition");
  assert.equal(after?.checks[1].eval?.verdict, "inconclusive");
  assert.deepEqual(after?.checks[1].quarantined, ["flaky_one"]);

  const digest = formatDigest(after!);
  assert.match(digest, /inconclusive: 4 cases, 5 needed/);
  assert.match(digest, /quarantined: flaky_one/);
  assert.match(digest, /preci explain r_1/);
});

test("text that is not a report is not read as one", () => {
  for (const text of ["", "preci: no checks found.", "{}", '{"error":"not_a_repo"}', "[1]"]) {
    assert.equal(parseReport(text), undefined, text);
  }
});

test("a run is never called passed when something failed or is unknown", () => {
  const of = (status: unknown, extra: object = {}) =>
    verdict(parseReport(JSON.stringify({ ...old, checks: [{ name: "c", status, failures: [] }], ...extra }))!);
  assert.equal(of("passed"), "passed");
  assert.equal(of("cached"), "passed");
  assert.equal(of("failed"), "failed");
  assert.equal(of("timed_out"), "timed_out");
  assert.equal(of("something_new"), "failed");
  assert.equal(of({ skipped: "paths_unaffected" }), "nothing_ran");
  assert.equal(of("passed", { changed_during_run: { tracked: ["a"] } }), "failed");
  const flag = [{ rule: "skip_marker_added", message: "m" }];
  assert.equal(of("passed", { guard: flag, guard_mode: "block" }), "blocked");
  assert.equal(of("passed", { guard: flag }), "blocked");
  assert.equal(of("passed", { guard: flag, guard_mode: "warn" }), "passed");
});

test("the failed checks are the ones to run again", async () => {
  const report = parseReport(
    JSON.stringify({
      ...old,
      checks: [
        { name: "a", status: "failed" },
        { name: "b", status: "passed" },
        { name: "c", status: "timed_out" },
      ],
    }),
  )!;
  assert.deepEqual(failedChecks(report), ["a", "c"]);
});

test("the status bar says each state in words", () => {
  for (const [state, word] of [
    ["passed", "passed"],
    ["failed", "failed"],
    ["running", "running"],
    ["missing", "not installed"],
  ] as const) {
    assert.match(statusBar(state).text, new RegExp(`preci: ${word}$`));
  }
});

test("missing preci shows the install page, not an error", async () => {
  const notOnPath = client({ configured: () => "", exists: () => false, env: { PATH: path.resolve("bin") } });
  assert.deepEqual(await notOnPath.run(), { kind: "missing" });

  const gone = client({
    exec: async () => {
      throw Object.assign(new Error("spawn preci ENOENT"), { code: "ENOENT" });
    },
  });
  assert.deepEqual(await gone.digest(), { kind: "missing" });
  assert.match(INSTALL_URL, /^https:\/\/github\.com\/manaspros\/preci#install$/);
});

test("preci's own message is passed on when there is no report", async () => {
  const preci = client({ exec: fakeExec({ code: 2, stderr: "preci: approve the commands. Run `preci approve policy`.\n" }) });
  assert.deepEqual(await preci.run(), {
    kind: "message",
    code: 2,
    text: "preci: approve the commands. Run `preci approve policy`.",
  });
});

test("program and arguments are never joined into a shell string", async () => {
  const calls: Call[] = [];
  const preci = client({ exec: fakeExec({ code: 1, stdout: JSON.stringify(old) }, calls) });
  const result = await preci.run(["unit tests", "a;rm -rf x", "--help"]);
  assert.equal(result.kind, "ok");
  assert.equal(calls[0].program, path.resolve("bin", "preci"));
  assert.deepEqual(calls[0].args, ["run", "--json", "--only=unit tests,a;rm -rf x,--help"]);
  assert.equal("shell" in calls[0].options, false);
});

test("the real runner passes arguments through untouched, spaces and all", async () => {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), "preci vs "));
  try {
    const script = path.join(dir, "print args.js");
    fs.writeFileSync(script, "process.stdout.write(JSON.stringify(process.argv.slice(2))); process.exit(3);");
    const args = ["a b", "$HOME", "%PATH%", "x && echo y", '"q"'];
    const out = await exec(process.execPath, [script, ...args], { cwd: dir });
    assert.equal(out.code, 3);
    assert.deepEqual(JSON.parse(out.stdout), args);
  } finally {
    fs.rmSync(dir, { recursive: true, force: true });
  }
});

test("a repo cannot choose the program", async () => {
  const repo = path.resolve("repo");
  const env = { PATH: ["", ".", "node_modules/.bin", path.resolve("tools")].join(path.delimiter) };
  const seen: string[] = [];
  const found = findProgram("preci", env, process.platform, (file) => {
    seen.push(file);
    return true;
  });
  assert.ok(found?.startsWith(path.resolve("tools") + path.sep), found);
  assert.ok(seen.every((file) => path.isAbsolute(file)));

  const calls: Call[] = [];
  const relative = client({ configured: () => "./preci", cwd: repo, exec: fakeExec({ code: 0 }, calls) });
  const result = await relative.run();
  assert.equal(result.kind, "message");
  assert.equal(calls.length, 0);
});

test("the npm install on Windows is run directly, not through its .cmd file", () => {
  const dir = "C:\\Users\\a b\\AppData\\Roaming\\npm";
  const binary = `${dir}\\node_modules\\preci\\vendor\\preci.exe`;
  const files = [`${dir}\\preci.cmd`, binary];
  assert.equal(findProgram("preci", { Path: dir }, "win32", (f) => files.includes(f)), binary);
});

test("untrusted workspace runs nothing", async () => {
  const calls: Call[] = [];
  let looked = 0;
  const preci = client({
    trusted: () => false,
    exec: fakeExec({ code: 0 }, calls),
    exists: () => {
      looked++;
      return true;
    },
  });
  for (const result of [await preci.run(), await preci.digest(), await preci.status(), await preci.repo()]) {
    assert.deepEqual(result, { kind: "untrusted" });
  }
  assert.equal(preci.program(), undefined);
  assert.equal(calls.length, 0);
  assert.equal(looked, 0);
});

test("the repo root and git common dir are found from a worktree", async () => {
  const cwd = path.resolve("work", "sub");
  const top = path.resolve("work");
  const preci = client({
    cwd,
    configured: () => "",
    env: { PATH: path.resolve("bin") },
    exec: fakeExec({ code: 0, stdout: `${top}\n../.git\n` }),
  });
  assert.deepEqual(await preci.repo(), {
    kind: "ok",
    value: { root: top, commonDir: path.resolve(cwd, "../.git") },
  });
});

// Review 2026-12-24: `preci run` says ", shared checks not run" for such a run, and signoff doesn't
// count it as green.
test("a run without its shared checks is not called passed", () => {
  const report = parseReport(JSON.stringify({ ...old, shared_missing: "acme/checks could not be read" }))!;
  assert.notEqual(statusBar(verdict(report)).text, statusBar("passed").text);
  assert.match(formatDigest(report), /shared/i);
});

test("a run without its shared checks can still fail", () => {
  const failed = { ...old, checks: [{ name: "unit", status: "failed" }], shared_missing: "why" };
  assert.equal(verdict(parseReport(JSON.stringify(failed))!), "failed");
});

test("an older run and a run of some checks are shown as such", () => {
  assert.equal(statusBar("passed", { last: true }).label, "preci: last run passed");
  assert.equal(statusBar("nothing_ran", { last: true }).label, "preci: nothing ran in the last run");
  assert.equal(statusBar("running", { last: true }).label, "preci: running");

  const some = parseReport(JSON.stringify({ ...old, partial: true }))!;
  assert.equal(some.partial, true);
  assert.equal(statusBar(verdict(some), some).label, "preci: passed (some checks only)");
  assert.equal(statusBar("failed", { last: true, partial: true }).label, "preci: last run failed (some checks only)");
  assert.match(formatDigest(some), /some checks only/);
  assert.equal(parseReport(JSON.stringify(old))!.partial, false);
});
