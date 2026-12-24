// src/api.ts
var ApiProblem = class extends Error {
  constructor(status, code, message, next) {
    super(message);
    this.status = status;
    this.code = code;
    this.next = next;
  }
  status;
  code;
  next;
};
async function call(method, path, options = {}) {
  const headers = {};
  if (options.token !== void 0) headers["Authorization"] = `Bearer ${options.token}`;
  if (options.body !== void 0) headers["Content-Type"] = "application/json";
  let response;
  try {
    response = await fetch(path, {
      method,
      headers,
      ...options.body === void 0 ? {} : { body: JSON.stringify(options.body) }
    });
  } catch {
    throw new ApiProblem(
      0,
      "unreachable",
      "The server can't be reached.",
      "Check that it is running and that you are on the right network."
    );
  }
  const text = await response.text();
  if (response.ok) return text === "" ? null : JSON.parse(text);
  throw problemOf(response.status, text);
}
function problemOf(status, text) {
  try {
    const body = JSON.parse(text);
    if (body !== null && typeof body === "object" && "message" in body) {
      const { error, message, next } = body;
      return new ApiProblem(status, String(error), String(message), String(next ?? ""));
    }
  } catch {
  }
  return new ApiProblem(
    status,
    "unexpected",
    `Something between you and preci answered with status ${status}.`,
    "If there is a proxy in front of preci-server, look at its log."
  );
}
function asProblem(error) {
  if (error instanceof ApiProblem) return error;
  return new ApiProblem(
    0,
    "page_broke",
    `This page has a bug: ${error instanceof Error ? error.message : String(error)}`,
    "Reload the page. If it happens again, report it with this message."
  );
}

// src/dom.ts
function h(tag, attributes = {}, ...children) {
  const element = document.createElement(tag);
  for (const [name, value] of Object.entries(attributes)) {
    if (value === true) element.setAttribute(name, "");
    else if (typeof value === "string") element.setAttribute(name, value);
  }
  element.append(...nodes(children));
  return element;
}
function nodes(children) {
  return children.filter((child) => child !== null && child !== void 0 && child !== false).map(
    (child) => typeof child === "string" || typeof child === "number" ? document.createTextNode(String(child)) : child
  );
}
function safeUrl(url) {
  if (!url) return null;
  return /^https?:\/\/[^\s]+$/i.test(url) ? url : null;
}
function link(url, ...children) {
  const safe = safeUrl(url);
  if (safe === null) return h("span", {}, ...children);
  const anchor = h("a", {}, ...children);
  anchor.setAttribute("href", safe);
  return anchor;
}
function button(text, onClick, className = "") {
  const element = h("button", { type: "button", class: className }, text);
  element.addEventListener("click", onClick);
  return element;
}
function command(text) {
  const box = h("div", { class: "command" }, h("code", {}, text));
  const clipboard = globalThis.navigator?.clipboard;
  if (!clipboard) return box;
  const said = h("span", { role: "status", class: "said" });
  const copy = button("Copy", () => {
    clipboard.writeText(text).then(
      () => said.textContent = "Copied",
      () => said.textContent = "Couldn't copy. Select the text instead."
    );
  });
  copy.setAttribute("aria-label", `Copy the command ${text}`);
  box.append(copy, said);
  return box;
}

// src/wizard.ts
var TOKEN = "preci-setup-token";
var POLL_MS = 5e3;
function steps(status) {
  const policy = status.bundle_key && status.first_bundle;
  return [
    {
      title: "1. Sign-in provider",
      done: status.oidc && status.admin_signed_in,
      state: !status.oidc ? "to do" : status.admin_signed_in ? "done" : "saved, waiting for the admin to sign in"
    },
    {
      title: "2. GitHub App",
      done: status.github_app,
      state: status.github_app ? "done" : "to do"
    },
    {
      title: "3. Policy repo",
      done: policy,
      state: policy ? "done" : status.bundle_key ? "key added, waiting for the first policy" : "to do"
    },
    { title: "4. Developers", done: false, state: "to do" }
  ];
}
function start(root2, token) {
  if (!token) {
    root2.replaceChildren(
      h("p", {}, "This page opens only with the setup link."),
      h("p", {}, "Start preci-server and open the link it prints in its log. If setup is already finished, there is nothing to do here."),
      h("p", {}, link(new URL("./", location.href).href, "Open the start page"))
    );
    return;
  }
  root2.replaceChildren(h("p", { role: "status" }, "Loading what is set up so far…"));
  read(token).then(
    (status) => wizard(root2, token, status),
    (error) => {
      const problem = asProblem(error);
      root2.replaceChildren(
        h("div", { role: "alert", class: "failure" }, h("p", {}, problem.message)),
        h("p", {}, problem.next),
        button("Try again", () => start(root2, token))
      );
    }
  );
}
function read(token) {
  return call("GET", "api/v1/setup/status", { token });
}
function wizard(root2, token, first) {
  let status = first;
  const live = {
    signIn: h("div", {}),
    provider: h("div", {}),
    confirmed: h("div", { "aria-live": "polite" }),
    install: h("div", {}),
    policy: h("div", {}),
    repos: h("p", {})
  };
  const refresh = async () => {
    status = await read(token);
    show();
  };
  const confirmAdmin = ({ issuer, subject }) => {
    call("POST", "api/v1/setup/admin", { token, body: { issuer, subject } }).then(refresh).then(
      () => live.confirmed.replaceChildren(),
      (error) => {
        const problem = asProblem(error);
        live.confirmed.replaceChildren(h("p", { class: "failure" }, problem.message), h("p", {}, problem.next));
      }
    );
  };
  const bodies = [
    [...provider(token, status, live.signIn, live.provider, refresh), live.confirmed],
    githubApp(token, live.install),
    policyRepo(token, status, live.policy, refresh),
    developers(token, status, live.repos, root2)
  ];
  const built = steps(status).map((step, index) => {
    const state = h("span", { class: "aside" });
    const box = h(
      "details",
      { class: "step" },
      h("summary", {}, h("h2", {}, step.title), " ", state),
      h("div", {}, ...bodies[index] ?? [])
    );
    return { box, state, done: step.done };
  });
  let opened = -1;
  function show() {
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
    if (next !== opened) built[next]?.box.setAttribute("open", "");
    opened = next;
    update(live.signIn, signInState(status, confirmAdmin));
    if (status.admin_signed_in) live.provider.setAttribute("hidden", "");
    else live.provider.removeAttribute("hidden");
    update(live.install, installState(status));
    update(live.policy, policyState(status));
    update(live.repos, [
      status.repos > 0 ? `${status.repos === 1 ? "1 repo has" : `${status.repos} repos have`} sent a result.` : "No repo has sent a result yet. You can finish setup before that."
    ]);
  }
  root2.replaceChildren(
    h("p", {}, "Four steps. You can close this page and open the same link again at any time. If the server restarts, use the newer link from its log."),
    ...built.map((step) => step.box)
  );
  show();
  const timer = setInterval(() => {
    if (!root2.contains(built[0]?.box ?? null)) return clearInterval(timer);
    if (document.hidden) return;
    refresh().catch(() => void 0);
  }, POLL_MS);
}
function update(box, children) {
  const fresh = h("div", {}, ...children);
  if (box.textContent === fresh.textContent) return;
  box.replaceChildren(...Array.from(fresh.childNodes));
}
function announce(text) {
  const box = document.getElementById("announce");
  if (box) box.textContent = text;
}
function field(prefix, it) {
  const id = `${prefix}-${it.name}`;
  const input = h("input", {
    id,
    name: it.name,
    type: it.type ?? "text",
    required: it.required ?? true,
    autocomplete: it.autocomplete ?? "off",
    spellcheck: "false",
    ...it.value === void 0 ? {} : { value: it.value },
    "aria-describedby": `${id}-help`
  });
  const row = h(
    "div",
    { class: "field" },
    h("label", { for: id }, it.label),
    h("p", { id: `${id}-help` }, it.help),
    input
  );
  return { row, input };
}
function form(prefix, fields, submit, send) {
  const built = fields.map((it) => field(prefix, it));
  const said = h("div", { class: "result", "aria-live": "polite" });
  const go = h("button", { type: "submit", class: "primary" }, submit);
  const element = h("form", {}, ...built.map((it) => it.row), go, said);
  element.addEventListener("submit", (event) => {
    event.preventDefault();
    const values = {};
    for (const { input } of built) values[input.name] = input.value.trim();
    go.disabled = true;
    said.replaceChildren(h("p", {}, "Working…"));
    send(values).then(
      (done) => said.replaceChildren(h("p", {}, done)),
      (error) => {
        const problem = asProblem(error);
        said.replaceChildren(h("p", { class: "failure" }, problem.message), h("p", {}, problem.next));
      }
    ).finally(() => go.disabled = false);
  });
  return element;
}
var PROVIDER_FIELDS = [
  { name: "issuer", label: "Issuer address", help: "Starts with https://, for example https://login.example.com", type: "url" },
  { name: "client_id", label: "Client ID", help: "From the application you registered." },
  { name: "client_secret", label: "Client secret", help: "From the application you registered. This page doesn't show it again.", type: "password", autocomplete: "new-password" },
  { name: "admin_email", label: "Admin's email address", help: "Whoever signs in with this address manages the server.", type: "email" }
];
function providerForm(send) {
  return form("oidc", PROVIDER_FIELDS, "Save the provider", send);
}
function provider(token, status, state, edit, refresh) {
  edit.append(
    h("p", {}, "People sign in to this server with your organization's account. At your provider, register a web application for OpenID Connect with this redirect address:"),
    command(`${status.server}/auth/callback`),
    h("p", {}, "Then copy its details here. The server reads the provider's public settings before it saves them."),
    providerForm(async (body) => {
      await call("POST", "api/v1/setup/oidc", { token, body });
      await refresh();
      return "Saved. Now sign in once as the admin, with the link at the top of this step.";
    })
  );
  return [state, edit];
}
function signInState(status, confirm) {
  if (!status.oidc) return [];
  if (status.admin_signed_in) {
    return [
      h("p", {}, "The provider works, and there is an admin."),
      h("p", {}, "The setup link can't change the provider any more. To change it later, run this on the server:"),
      command("preci-server admin sign-in --issuer <address> --client-id <id> --admin-email <email>")
    ];
  }
  const go = h("a", { target: "_blank", rel: "noopener" }, "Sign in as the admin (opens a new tab)");
  go.setAttribute("href", "auth/login");
  return [
    h("p", {}, "The provider is saved. Sign in once to check that it works and that the admin's address is right."),
    h("p", {}, go),
    ...status.not_admin.flatMap((person) => notAdmin(person, confirm))
  ];
}
function notAdmin(person, confirm) {
  const who = `${person.email} signed in but is not an admin. `;
  if (person.why !== "not_verified") {
    return [
      h("p", { class: "failure" }, `${who}The admin's address is set to ${person.expected}. Sign in with that account, or save the provider again with the right address.`)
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
      h("code", {}, person.subject)
    ),
    h("p", {}, button(`Make ${person.email} the admin`, () => confirm(person)))
  ];
}
function githubApp(token, state) {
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
          required: false
        }
      ],
      "Continue on GitHub",
      async ({ org }) => {
        const query = org ? `?org=${encodeURIComponent(org)}` : "";
        const app = await call("GET", `api/v1/setup/github-app${query}`, { token });
        toGithub(app);
        return "Opening GitHub…";
      }
    ),
    state
  ];
}
function toGithub(app) {
  const target = safeUrl(app.register_url);
  if (target === null) throw new Error("the server sent no address for GitHub");
  const post = h("form", {
    method: "post",
    action: `${target}?state=${encodeURIComponent(app.state)}`
  });
  post.append(h("input", { type: "hidden", name: "manifest", value: JSON.stringify(app.manifest) }));
  document.body.append(post);
  post.submit();
}
function installState(status) {
  if (!status.github_app) return [];
  return [
    h("p", {}, "The App is registered. Now choose the repos it works on:"),
    h("p", {}, link(status.install_url, "Install the App on GitHub"))
  ];
}
function policyRepo(token, status, state, refresh) {
  const init = h("div", {});
  const name = field("policy", {
    name: "repo",
    label: "Name for the policy repo",
    help: "As owner/name, for example acme/preci-policy. It fills in the command below.",
    required: false
  });
  const show = () => {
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
          help: "The line that starts with ed25519: from the command's output."
        }
      ],
      "Add the key",
      async (body) => {
        await call("POST", "api/v1/bundle-keys", { token, body });
        await refresh();
        return "Added. This server now accepts policy signed with that key.";
      }
    ),
    state
  ];
}
function policyName(typed) {
  const name = typed.trim();
  return /^[A-Za-z0-9][A-Za-z0-9-]*\/[A-Za-z0-9_.][A-Za-z0-9_.-]*$/.test(name) ? name : "<owner>/<name>";
}
function policyState(status) {
  if (!status.bundle_key) return [];
  if (status.first_bundle) return [h("p", {}, "The first policy has arrived.")];
  return [
    h("p", {}, "Waiting for the first policy. In the policy repo, start its release workflow. This page notices when the policy arrives."),
    command("gh workflow run release.yml")
  ];
}
function developers(token, status, repos, root2) {
  return [
    h("p", {}, "Send this command to your developers. It opens a browser, where they sign in and connect their computer:"),
    command(`preci login ${status.server}`),
    repos,
    h("p", {}, "Finishing closes the setup link for good. After that, an admin manages the server with preci-server admin, on the server itself."),
    form("finish", [], "Finish setup", async () => {
      await call("POST", "api/v1/setup/finish", { token });
      sessionStorage.removeItem(TOKEN);
      finished(root2);
      return "";
    })
  ];
}
function finished(root2) {
  const title = h("h2", { tabindex: "-1" }, "Setup is finished");
  root2.replaceChildren(
    title,
    h("p", {}, "The setup link no longer works. The new policy is a draft, so no repo uses it yet: its README explains how to turn it on."),
    h("p", {}, link(new URL("./", location.href).href, "Open the start page"))
  );
  title.focus();
}

// src/main.ts
function setupToken() {
  const given = new URLSearchParams(location.search).get("token");
  if (given) {
    sessionStorage.setItem(TOKEN, given);
    history.replaceState(null, "", location.pathname);
  }
  return given ?? sessionStorage.getItem(TOKEN);
}
var root = document.getElementById("wizard");
if (root) start(root, setupToken());
