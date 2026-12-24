// Building pages. Text goes in as text nodes and never as HTML, so a name from a repo or a
// developer can't add markup. The tests check that no file here uses an HTML sink.

export type Child = Node | string | number | null | undefined | false;

type Attributes = {
  class?: string;
  id?: string;
  for?: string;
  type?: string;
  name?: string;
  value?: string;
  placeholder?: string;
  autocomplete?: string;
  required?: boolean;
  open?: boolean;
  selected?: boolean;
  tabindex?: string;
  role?: string;
  method?: string;
  action?: string;
  target?: string;
  rel?: string;
  scope?: string;
  spellcheck?: string;
  datetime?: string;
  "aria-label"?: string;
  "aria-live"?: string;
  "aria-describedby"?: string;
  "aria-labelledby"?: string;
  "data-label"?: string;
};

export function h<K extends keyof HTMLElementTagNameMap>(
  tag: K,
  attributes: Attributes = {},
  ...children: Child[]
): HTMLElementTagNameMap[K] {
  const element = document.createElement(tag);
  for (const [name, value] of Object.entries(attributes)) {
    if (value === true) element.setAttribute(name, "");
    else if (typeof value === "string") element.setAttribute(name, value);
  }
  element.append(...nodes(children));
  return element;
}

export function nodes(children: Child[]): Node[] {
  return children
    .filter((child) => child !== null && child !== undefined && child !== false)
    .map((child) =>
      typeof child === "string" || typeof child === "number"
        ? document.createTextNode(String(child))
        : (child as Node),
    );
}

/** An address that is safe in a link: a web page. */
export function safeUrl(url: string | null | undefined): string | null {
  if (!url) return null;
  return /^https?:\/\/[^\s]+$/i.test(url) ? url : null;
}

/** A link, or plain text when the address isn't one we would open. */
export function link(url: string | null | undefined, ...children: Child[]): HTMLElement {
  const safe = safeUrl(url);
  if (safe === null) return h("span", {}, ...children);
  const anchor = h("a", {}, ...children);
  anchor.setAttribute("href", safe);
  return anchor;
}

export function button(text: string, onClick: () => void, className = ""): HTMLButtonElement {
  const element = h("button", { type: "button", class: className }, text);
  element.addEventListener("click", onClick);
  return element;
}

/** A command to run in a terminal, with a copy button where the browser allows copying. */
export function command(text: string): HTMLElement {
  const box = h("div", { class: "command" }, h("code", {}, text));
  // Browsers offer the clipboard only on https and on this computer.
  const clipboard = globalThis.navigator?.clipboard;
  if (!clipboard) return box;
  const said = h("span", { role: "status", class: "said" });
  const copy = button("Copy", () => {
    clipboard.writeText(text).then(
      () => (said.textContent = "Copied"),
      () => (said.textContent = "Couldn't copy. Select the text instead."),
    );
  });
  copy.setAttribute("aria-label", `Copy the command ${text}`);
  box.append(copy, said);
  return box;
}
