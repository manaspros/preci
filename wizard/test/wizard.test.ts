import assert from "node:assert/strict";
import { readFileSync, readdirSync } from "node:fs";
import { test } from "node:test";
import { FakeElement, fakeDocument } from "./dom.ts";

import { ApiProblem } from "../src/api.ts";
import type { SetupStatus } from "../src/api.ts";
import { command, h, link, safeUrl } from "../src/dom.ts";
import * as wizard from "../src/wizard.ts";

const EVIL = '<img src=x onerror="alert(1)">';
const NOW = 1_800_000_000;
const SERVER = "https://preci.acme.test";

Object.assign(globalThis, {
  document: fakeDocument,
  location: { href: `${SERVER}/setup` },
  sessionStorage: { removeItem: () => undefined },
});

function render(nodes: unknown): FakeElement {
  const root = new FakeElement("main");
  root.append(...(nodes as FakeElement[]));
  return root;
}

/** The text is on the page, and it made no element. */
function isText(root: FakeElement, text = EVIL): void {
  assert.ok(root.textContent.includes(text), root.textContent);
  assert.deepEqual(root.all("img"), []);
  assert.deepEqual(root.all("script"), []);
}

const status: SetupStatus = {
  oidc: false,
  admin_signed_in: false,
  not_admin: [],
  github_app: false,
  bundle_key: false,
  first_bundle: false,
  repos: 0,
  server: SERVER,
  install_url: null,
};

type Call = { method: string; path: string; token: string | null; body: unknown };

/** Runs the wizard against answers of a pretend server. `tick` is the wizard's timer. */
function openWizard(answers: () => SetupStatus | ApiProblem) {
  const calls: Call[] = [];
  let tick = (): void => undefined;
  let refusal: ApiProblem | null = null;
  Object.assign(globalThis, {
    fetch: async (path: string, init: { method: string; headers: Record<string, string>; body?: string }) => {
      calls.push({
        method: init.method,
        path,
        token: init.headers["Authorization"] ?? null,
        body: init.body === undefined ? null : JSON.parse(init.body),
      });
      const answer = init.method === "POST" ? refusal : answers();
      if (answer === null) return new Response(null, { status: 204 });
      if (answer instanceof ApiProblem) {
        const body = { error: answer.code, message: answer.message, next: answer.next };
        return new Response(JSON.stringify(body), { status: answer.status });
      }
      return new Response(JSON.stringify(answer));
    },
    setInterval: (run: () => void) => ((tick = run), 1),
    clearInterval: () => undefined,
  });
  const root = new FakeElement("div");
  wizard.start(root as unknown as HTMLElement, "t0ken");
  return { root, calls, tick: () => tick(), refuse: (problem: ApiProblem) => (refusal = problem) };
}

const settle = () => new Promise((resolve) => setTimeout(resolve, 5));
const openSteps = (root: FakeElement) =>
  root.all("details").filter((e) => e.getAttribute("open") !== null).map((e) => e.all("h2")[0]?.textContent);

test("names from the sign-in provider render as text", () => {
  for (const why of ["other_address", "not_verified"] as const) {
    const person = { issuer: EVIL, subject: EVIL, email: EVIL, name: EVIL, expected: EVIL, why };
    isText(render([h("div", {}, ...wizard.signInState({ ...status, oidc: true, not_admin: [person] }, () => undefined))]));
  }
});

test("no source file uses an HTML sink or an inline style", () => {
  for (const name of readdirSync("src")) {
    const text = readFileSync(`src/${name}`, "utf8");
    if (name.endsWith(".ts")) {
      const sink = /innerHTML|outerHTML|insertAdjacentHTML|document\.write|setHTML|DOMParser|createContextualFragment|\beval\(|new Function/;
      assert.doesNotMatch(text, sink, name);
    }
    if (name.endsWith(".html")) {
      assert.doesNotMatch(text, /<script(?![^>]*\ssrc=)|\sstyle=|\son[a-z]+=|<style/i, name);
    }
    // Nothing is loaded from another site.
    assert.doesNotMatch(text, /(?:src|href)="(?:https?:)?\/\/|url\(|@import/, name);
  }
});

test("a link opens only web pages", () => {
  for (const bad of ["javascript:alert(1)", "JaVaScRiPt:alert(1)", " javascript:x", "data:text/html,x", "//evil.test", "#/x", "", null]) {
    assert.equal(safeUrl(bad), null, String(bad));
    const element = link(bad, "text") as unknown as FakeElement;
    assert.equal(element.getAttribute("href"), null);
    assert.equal(element.textContent, "text");
  }
  assert.equal(safeUrl("https://github.com/a/b"), "https://github.com/a/b");
});

test("the wizard opens the first step that isn't done", async () => {
  const fresh = openWizard(() => status);
  await settle();
  assert.deepEqual(openSteps(fresh.root), ["1. Sign-in provider"]);
  assert.equal(fresh.calls[0]?.token, "Bearer t0ken");

  const later = openWizard(() => ({ ...status, oidc: true, admin_signed_in: true, github_app: true }));
  await settle();
  assert.deepEqual(openSteps(later.root), ["3. Policy repo"]);
  assert.ok(later.root.textContent.includes(`preci policy init <owner>/<name> --server ${SERVER}`));
  assert.ok(later.root.textContent.includes(`preci login ${SERVER}`));
});

test("the wizard moves on by itself and keeps typed text", async () => {
  let now: SetupStatus = { ...status, oidc: true, admin_signed_in: true };
  const { root, tick } = openWizard(() => now);
  await settle();
  const key = root.all("input").find((input) => input.name === "public_key");
  assert.ok(key);
  key.value = "ed25519:half";
  now = { ...now, github_app: true, install_url: "https://github.com/apps/preci/installations/new" };
  tick();
  await settle();
  assert.deepEqual(openSteps(root), ["3. Policy repo"]);
  assert.ok(root.contains(key), "the form wasn't built again");
  assert.equal(key.value, "ed25519:half");
  assert.ok(root.all("a").some((a) => a.getAttribute("href") === now.install_url));
});

test("the public key goes to the server with the setup token", async () => {
  const { root, calls } = openWizard(() => status);
  await settle();
  const key = root.all("input").find((input) => input.name === "public_key");
  const form = root.all("form").find((f) => key && f.contains(key));
  assert.ok(key && form);
  key.value = "  ed25519:abc ";
  form.fire("submit");
  await settle();
  assert.deepEqual(
    calls.find((call) => call.method === "POST"),
    { method: "POST", path: "api/v1/bundle-keys", token: "Bearer t0ken", body: { public_key: "ed25519:abc" } },
  );
  assert.match(form.textContent, /Added\./);
});

const stranger = {
  issuer: "https://id.test",
  subject: "user-17",
  email: "bob@acme.test",
  name: "Bob",
  expected: "ana@acme.test",
  why: "other_address" as const,
};

test("the wizard says why someone who signed in is not an admin", () => {
  const show = (why: "other_address" | "not_verified") =>
    render(wizard.signInState({ ...status, oidc: true, not_admin: [{ ...stranger, why }] }, () => undefined));
  const other = show("other_address");
  assert.match(other.textContent, /bob@acme\.test signed in but is not an admin.*set to ana@acme\.test/);
  assert.deepEqual(other.all("button"), [], "someone with another address can't be confirmed");
  const unverified = show("not_verified");
  assert.match(unverified.textContent, /bob@acme\.test signed in but is not an admin.*didn't say that it is verified/);
  assert.match(unverified.textContent, /user-17/);
  assert.equal(unverified.all("button").length, 1);
});

test("the wizard confirms the first admin", async () => {
  let now: SetupStatus = { ...status, oidc: true, not_admin: [{ ...stranger, why: "not_verified" }] };
  const { root, calls } = openWizard(() => now);
  await settle();
  const confirm = root.all("button").find((b) => b.textContent.startsWith("Make"));
  assert.ok(confirm);
  now = { ...status, oidc: true, admin_signed_in: true };
  confirm.fire("click");
  await settle();
  assert.deepEqual(
    calls.find((call) => call.method === "POST"),
    { method: "POST", path: "api/v1/setup/admin", token: "Bearer t0ken", body: { issuer: "https://id.test", subject: "user-17" } },
  );
  assert.deepEqual(openSteps(root), ["2. GitHub App"]);
});

test("the wizard hides the provider form once an admin has signed in", async () => {
  let now: SetupStatus = { ...status, oidc: true };
  const { root, tick } = openWizard(() => now);
  await settle();
  const issuer = root.all("input").find((input) => input.name === "issuer");
  const hidden = () => root.all("div").some((div) => div.getAttribute("hidden") !== null && div.contains(issuer ?? null));
  assert.ok(issuer);
  assert.equal(hidden(), false);
  now = { ...now, admin_signed_in: true };
  tick();
  await settle();
  assert.equal(hidden(), true);
  assert.match(root.textContent, /change it later.*preci-server admin sign-in/);
});

test("a refused change of the provider says what to do", async () => {
  const refused = new ApiProblem(403, "admin_needed", "An admin has signed in, so the setup link can't change it.", "Sign in as an admin and save it again.");
  const { root, refuse } = openWizard(() => status);
  await settle();
  refuse(refused);
  const form = root.all("form").find((f) => f.all("input").some((input) => input.name === "issuer"));
  form?.fire("submit");
  await settle();
  assert.match(form?.textContent ?? "", /the setup link can't change it\.Sign in as an admin and save it again\./);
});

test("an old setup link says where to go", async () => {
  const { root } = openWizard(() => new ApiProblem(401, "setup_link_invalid", "This setup link doesn't work.", "Open the newest one."));
  await settle();
  assert.match(root.textContent, /This setup link doesn't work\.Open the newest one\./);
  const none = new FakeElement("div");
  wizard.start(none as unknown as HTMLElement, null);
  assert.match(none.textContent, /opens only with the setup link/);
});

test("only a plain repo name goes into the command to paste", () => {
  assert.equal(wizard.policyName(" acme/preci-policy "), "acme/preci-policy");
  for (const bad of ["", "acme", "acme/x; rm -rf ~", "acme/$(id)", "-x/y", "acme/-x", "a/b/c", "acme/`id`"]) {
    assert.equal(wizard.policyName(bad), "<owner>/<name>", bad);
  }
});

test("a command can be read without a clipboard", () => {
  const element = command("preci verify") as unknown as FakeElement;
  assert.equal(element.all("code")[0]?.textContent, "preci verify");
});
