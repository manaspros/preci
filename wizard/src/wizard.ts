// First-run setup. The server knows what is done; this page asks it and opens the next step, so
// closing the page or restarting the server loses nothing.

import { asProblem, call } from "./api.ts";
import type { AppManifest, NotAdmin, SetupStatus } from "./api.ts";
import { button, command, h, link, safeUrl } from "./dom.ts";
import type { Child } from "./dom.ts";

export const TOKEN = "preci-setup-token";
const POLL_MS = 5000;

type Step = { box: HTMLDetailsElement; state: HTMLElement; done: boolean };

/** The steps, in order. A step that is already done can be opened and done again. */
export function steps(status: SetupStatus): { title: string; done: boolean; state: string }[] {
  const policy = status.bundle_key && status.first_bundle;
  return [
    {
      title: "1. Sign-in provider",
      done: status.oidc && status.admin_signed_in,
      state: !status.oidc
        ? "to do"
        : status.admin_signed_in
          ? "done"
          : "saved, waiting for the admin to sign in",
    },
    {
      title: "2. GitHub App",
      done: status.github_app,
      state: status.github_app ? "done" : "to do",
    },
    {
      title: "3. Policy repo",
      done: policy,
      state: policy ? "done" : status.bundle_key ? "key added, waiting for the first policy" : "to do",
    },
    { title: "4. Developers", done: false, state: "to do" },
  ];
}

export function start(root: HTMLElement, token: string | null): void {
  if (!token) {
    root.replaceChildren(
      h("p", {}, "This page opens only with the setup link."),
      h("p", {}, "Start preci-server and open the link it prints in its log. If setup is already finished, there is nothing to do here."),
      h("p", {}, link(new URL("./", location.href).href, "Open the start page")),
    );
    return;
  }
  root.replaceChildren(h("p", { role: "status" }, "Loading what is set up so far…"));
  read(token).then(
    (status) => wizard(root, token, status),
    (error: unknown) => {
      const problem = asProblem(error);
      root.replaceChildren(
        h("div", { role: "alert", class: "failure" }, h("p", {}, problem.message)),
        h("p", {}, problem.next),
        button("Try again", () => start(root, token)),
      );
    },
  );
}

function read(token: string): Promise<SetupStatus> {
  return call<SetupStatus>("GET", "api/v1/setup/status", { token });
}

/** Builds the steps once. Later answers change only their states, so typed text stays. */
export function wizard(root: HTMLElement, token: string, first: SetupStatus): void {
  let status = first;
  const live = {
    signIn: h("div", {}),
    provider: h("div", {}),
    confirmed: h("div", { "aria-live": "polite" }),
    install: h("div", {}),
    policy: h("div", {}),
    repos: h("p", {}),
  };
  const refresh = async (): Promise<void> => {
    status = await read(token);
    show();
  };
  const confirmAdmin = ({ issuer, subject }: NotAdmin): void => {
    call("POST", "api/v1/setup/admin", { token, body: { issuer, subject } })
      .then(refresh)
      .then(
        () => live.confirmed.replaceChildren(),
        (error: unknown) => {
          const problem = asProblem(error);
          live.confirmed.replaceChildren(h("p", { class: "failure" }, problem.message), h("p", {}, problem.next));
        },
      );
  };
  const bodies = [
    [...provider(token, status, live.signIn, live.provider, refresh), live.confirmed],
    githubApp(token, live.install),
    policyRepo(token, status, live.policy, refresh),
    developers(token, status, live.repos, root),
  ];
  const built: Step[] = steps(status).map((step, index) => {
    const state = h("span", { class: "aside" });
    const box = h(
      "details",
      { class: "step" },
      h("summary", {}, h("h2", {}, step.title), " ", state),
      h("div", {}, ...(bodies[index] ?? [])),
    );
    return { box, state, done: step.done };
  });

  let opened = -1;
  function show(): void {
    const now = steps(status);
    now.forEach((step, index) => {
      const target = built[index];
      if (!target) return;
      if (target.state.textContent !== step.state) target.state.textContent = step.state;
      if (step.done && !target.done) {
        target.box.removeAttribute("open");
        announce(`${step.title}: done`);
      }
      target.done = step.done;
    });
    const next = now.findIndex((step) => !step.done);
    // Opens a step only when it becomes the next one, and leaves the rest to the person.
    if (next !== opened) built[next]?.box.setAttribute("open", "");
    opened = next;
    update(live.signIn, signInState(status, confirmAdmin));
    // From here on the server refuses changes that come with the setup link.
    if (status.admin_signed_in) live.provider.setAttribute("hidden", "");
    else live.provider.removeAttribute("hidden");
    update(live.install, installState(status));
    update(live.policy, policyState(status));
    update(live.repos, [
      status.repos > 0
        ? `${status.repos === 1 ? "1 repo has" : `${status.repos} repos have`} sent a result.`
        : "No repo has sent a result yet. You can finish setup before that.",
    ]);
  }

  root.replaceChildren(
    h("p", {}, "Four steps. You can close this page and open the same link again at any time. If the server restarts, use the newer link from its log."),
    ...built.map((step) => step.box),
  );
  show();

  const timer = setInterval(() => {
    // Gone after setup was finished.
    if (!root.contains(built[0]?.box ?? null)) return clearInterval(timer);
    if (document.hidden) return;
    // A missed answer is asked for again. A refused token shows up when a form is sent.
    refresh().catch(() => undefined);
  }, POLL_MS);
}

/** Replaces the content only when its text changed, so focus and screen readers aren't disturbed. */
function update(box: HTMLElement, children: Child[]): void {
  const fresh = h("div", {}, ...children);
  if (box.textContent === fresh.textContent) return;
  box.replaceChildren(...Array.from(fresh.childNodes));
}

function announce(text: string): void {
  const box = document.getElementById("announce");
  if (box) box.textContent = text;
}

// --- Forms -----------------------------------------------------------------------------------

type Field = {
  name: string;
  label: string;
  help: string;
  type?: string;
  autocomplete?: string;
  required?: boolean;
  value?: string;
};

function field(prefix: string, it: Field): { row: HTMLElement; input: HTMLInputElement } {
  const id = `${prefix}-${it.name}`;
  const input = h("input", {
    id,
    name: it.name,
    type: it.type ?? "text",
    required: it.required ?? true,
    autocomplete: it.autocomplete ?? "off",
    spellcheck: "false",
    ...(it.value === undefined ? {} : { value: it.value }),
    "aria-describedby": `${id}-help`,
  });
  const row = h(
    "div",
    { class: "field" },
    h("label", { for: id }, it.label),
    h("p", { id: `${id}-help` }, it.help),
    input,
  );
  return { row, input };
}

/** A form that runs `send`, and says what came of it next to its button. */
function form(
  prefix: string,
  fields: Field[],
  submit: string,
  send: (values: Record<string, string>) => Promise<string>,
): HTMLFormElement {
  const built = fields.map((it) => field(prefix, it));
  const said = h("div", { class: "result", "aria-live": "polite" });
  const go = h("button", { type: "submit", class: "primary" }, submit);
  const element = h("form", {}, ...built.map((it) => it.row), go, said);
  element.addEventListener("submit", (event) => {
    event.preventDefault();
    const values: Record<string, string> = {};
    for (const { input } of built) values[input.name] = input.value.trim();
    go.disabled = true;
    said.replaceChildren(h("p", {}, "Working…"));
    send(values)
      .then(
        (done) => said.replaceChildren(h("p", {}, done)),
        (error: unknown) => {
          const problem = asProblem(error);
          said.replaceChildren(h("p", { class: "failure" }, problem.message), h("p", {}, problem.next));
        },
      )
      .finally(() => (go.disabled = false));
  });
  return element;
}

// --- 1. Sign-in provider ---------------------------------------------------------------------

const PROVIDER_FIELDS: Field[] = [
  { name: "issuer", label: "Issuer address", help: "Starts with https://, for example https://login.example.com", type: "url" },
  { name: "client_id", label: "Client ID", help: "From the application you registered." },
  { name: "client_secret", label: "Client secret", help: "From the application you registered. This page doesn't show it again.", type: "password", autocomplete: "new-password" },
  { name: "admin_email", label: "Admin's email address", help: "Whoever signs in with this address manages the server.", type: "email" },
];

function providerForm(send: (values: Record<string, string>) => Promise<string>): HTMLFormElement {
  return form("oidc", PROVIDER_FIELDS, "Save the provider", send);
}

function provider(
  token: string,
  status: SetupStatus,
  state: HTMLElement,
  edit: HTMLElement,
  refresh: () => Promise<void>,
): Child[] {
  edit.append(
    h("p", {}, "People sign in to this server with your organization's account. At your provider, register a web application for OpenID Connect with this redirect address:"),
    command(`${status.server}/auth/callback`),
    h("p", {}, "Then copy its details here. The server reads the provider's public settings before it saves them."),
    providerForm(async (body) => {
      await call("POST", "api/v1/setup/oidc", { token, body });
      await refresh();
      return "Saved. Now sign in once as the admin, with the link at the top of this step.";
    }),
  );
  return [state, edit];
}

export function signInState(status: SetupStatus, confirm: (person: NotAdmin) => void): Child[] {
  if (!status.oidc) return [];
  if (status.admin_signed_in) {
    return [
      h("p", {}, "The provider works, and there is an admin."),
      h("p", {}, "The setup link can't change the provider any more. To change it later, run this on the server:"),
      command("preci-server admin sign-in --issuer <address> --client-id <id> --admin-email <email>"),
    ];
  }
  const go = h("a", { target: "_blank", rel: "noopener" }, "Sign in as the admin (opens a new tab)");
  go.setAttribute("href", "auth/login");
  return [
    h("p", {}, "The provider is saved. Sign in once to check that it works and that the admin's address is right."),
    h("p", {}, go),
    ...status.not_admin.flatMap((person) => notAdmin(person, confirm)),
  ];
}

function notAdmin(person: NotAdmin, confirm: (person: NotAdmin) => void): Node[] {
  const who = `${person.email} signed in but is not an admin. `;
  if (person.why !== "not_verified") {
    return [
      h("p", { class: "failure" }, `${who}The admin's address is set to ${person.expected}. Sign in with that account, or save the provider again with the right address.`),
    ];
  }
  return [
    h("p", { class: "failure" }, `${who}The address is right, but the provider didn't say that it is verified.`),
    h(
      "p",
      {},
      "If this was you, or someone you trust with this server, confirm it here. Compare the user ID with the one at your provider first, because anyone who can set this address there could have signed in. ",
      person.name !== null && `Name: ${person.name}. `,
      "User ID: ",
      h("code", {}, person.subject),
    ),
    h("p", {}, button(`Make ${person.email} the admin`, () => confirm(person))),
  ];
}

// --- 2. GitHub App ---------------------------------------------------------------------------

function githubApp(token: string, state: HTMLElement): Child[] {
  return [
    h("p", {}, "The App posts the preci/verified check and starts hosted jobs when no local result arrives. It can read code but can't change it."),
    h("p", {}, "GitHub shows you the App's permissions before it creates the App. After that you come back to this page."),
    form(
      "app",
      [
        {
          name: "org",
          label: "GitHub organization",
          help: "The organization that will own the App, such as acme in github.com/acme. Leave this empty to own it yourself.",
          required: false,
        },
      ],
      "Continue on GitHub",
      async ({ org }) => {
        const query = org ? `?org=${encodeURIComponent(org)}` : "";
        const app = await call<AppManifest>("GET", `api/v1/setup/github-app${query}`, { token });
        toGithub(app);
        return "Opening GitHub…";
      },
    ),
    state,
  ];
}

/** GitHub takes the manifest only as a form that the person's browser posts. */
function toGithub(app: AppManifest): void {
  const target = safeUrl(app.register_url);
  if (target === null) throw new Error("the server sent no address for GitHub");
  const post = h("form", {
    method: "post",
    action: `${target}?state=${encodeURIComponent(app.state)}`,
  });
  post.append(h("input", { type: "hidden", name: "manifest", value: JSON.stringify(app.manifest) }));
  document.body.append(post);
  post.submit();
}

export function installState(status: SetupStatus): Child[] {
  if (!status.github_app) return [];
  return [
    h("p", {}, "The App is registered. Now choose the repos it works on:"),
    h("p", {}, link(status.install_url, "Install the App on GitHub")),
  ];
}

// --- 3. Policy repo --------------------------------------------------------------------------

function policyRepo(
  token: string,
  status: SetupStatus,
  state: HTMLElement,
  refresh: () => Promise<void>,
): Child[] {
  const init = h("div", {});
  const name = field("policy", {
    name: "repo",
    label: "Name for the policy repo",
    help: "As owner/name, for example acme/preci-policy. It fills in the command below.",
    required: false,
  });
  const show = (): void => {
    init.replaceChildren(command(`preci policy init ${policyName(name.input.value)} --server ${status.server}`));
  };
  name.input.addEventListener("input", show);
  show();
  return [
    h("p", {}, "The checks for all your repos live in one repo on GitHub, and change there by pull request. Its release workflow signs them. The signing key never reaches this server."),
    name.row,
    h("p", {}, "Run this on your own computer. It needs preci and GitHub's gh command:"),
    init,
    h("p", {}, "At its end it prints a public key. If you used --no-create, or need a new key, preci policy key prints one."),
    form(
      "key",
      [
        {
          name: "public_key",
          label: "Public key",
          help: "The line that starts with ed25519: from the command's output.",
        },
      ],
      "Add the key",
      async (body) => {
        await call("POST", "api/v1/bundle-keys", { token, body });
        await refresh();
        return "Added. This server now accepts policy signed with that key.";
      },
    ),
    state,
  ];
}

/** Only a plain `owner/name` goes into a command that people paste into a terminal. */
export function policyName(typed: string): string {
  const name = typed.trim();
  return /^[A-Za-z0-9][A-Za-z0-9-]*\/[A-Za-z0-9_.][A-Za-z0-9_.-]*$/.test(name) ? name : "<owner>/<name>";
}

export function policyState(status: SetupStatus): Child[] {
  if (!status.bundle_key) return [];
  if (status.first_bundle) return [h("p", {}, "The first policy has arrived.")];
  return [
    h("p", {}, "Waiting for the first policy. In the policy repo, start its release workflow. This page notices when the policy arrives."),
    command("gh workflow run release.yml"),
  ];
}

// --- 4. Developers ---------------------------------------------------------------------------

function developers(
  token: string,
  status: SetupStatus,
  repos: HTMLElement,
  root: HTMLElement,
): Child[] {
  return [
    h("p", {}, "Send this command to your developers. It opens a browser, where they sign in and connect their computer:"),
    command(`preci login ${status.server}`),
    repos,
    h("p", {}, "Finishing closes the setup link for good. After that, an admin manages the server with preci-server admin, on the server itself."),
    form("finish", [], "Finish setup", async () => {
      await call("POST", "api/v1/setup/finish", { token });
      sessionStorage.removeItem(TOKEN);
      finished(root);
      return "";
    }),
  ];
}

function finished(root: HTMLElement): void {
  const title = h("h2", { tabindex: "-1" }, "Setup is finished");
  root.replaceChildren(
    title,
    h("p", {}, "The setup link no longer works. The new policy is a draft, so no repo uses it yet: its README explains how to turn it on."),
    h("p", {}, link(new URL("./", location.href).href, "Open the start page")),
  );
  title.focus();
}
