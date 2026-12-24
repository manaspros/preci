// The small part of a browser's DOM that the pages use, so the tests need no package for it.
// It has no innerHTML or other way to turn text into elements: code that tries fails here.

export class FakeNode {
  childNodes: FakeNode[] = [];
  parent: FakeNode | null = null;

  constructor(readonly text: string | null = null) {}

  get textContent(): string {
    return this.text ?? this.childNodes.map((child) => child.textContent).join("");
  }

  set textContent(value: string) {
    this.replaceChildren(new FakeNode(value));
  }

  append(...children: (FakeNode | string)[]): void {
    for (const child of children) {
      const node = typeof child === "string" ? new FakeNode(child) : child;
      if (!(node instanceof FakeNode)) throw new TypeError("not a node");
      if (node.parent) node.parent.childNodes = node.parent.childNodes.filter((n) => n !== node);
      node.parent = this;
      this.childNodes.push(node);
    }
  }

  replaceChildren(...children: (FakeNode | string)[]): void {
    for (const child of this.childNodes) child.parent = null;
    this.childNodes = [];
    this.append(...children);
  }

  contains(other: FakeNode | null): boolean {
    for (let node = other; node; node = node.parent) if (node === this) return true;
    return false;
  }

  /** Every element inside, in document order. */
  all(tag?: string): FakeElement[] {
    const found: FakeElement[] = [];
    for (const child of this.childNodes) {
      if (child instanceof FakeElement) {
        if (tag === undefined || child.tag === tag) found.push(child);
        found.push(...child.all(tag));
      }
    }
    return found;
  }
}

export class FakeElement extends FakeNode {
  attributes = new Map<string, string>();
  listeners = new Map<string, ((event: unknown) => void)[]>();
  disabled = false;
  value = "";
  focused = false;

  constructor(readonly tag: string) {
    super();
  }

  get name(): string {
    return this.getAttribute("name") ?? "";
  }

  getAttribute(name: string): string | null {
    return this.attributes.get(name) ?? null;
  }

  setAttribute(name: string, value: string): void {
    // A browser runs the text of these as code.
    if (name.startsWith("on") || name === "srcdoc") throw new Error(`${name} must not be set`);
    this.attributes.set(name, value);
  }

  removeAttribute(name: string): void {
    this.attributes.delete(name);
  }

  addEventListener(name: string, listener: (event: unknown) => void): void {
    this.listeners.set(name, [...(this.listeners.get(name) ?? []), listener]);
  }

  fire(name: string): void {
    const event = { preventDefault: () => undefined };
    for (const listener of this.listeners.get(name) ?? []) listener(event);
  }

  focus(): void {
    this.focused = true;
  }
}

export const fakeDocument = {
  hidden: false,
  body: new FakeElement("body"),
  createElement: (tag: string) => new FakeElement(tag),
  createTextNode: (text: string) => new FakeNode(text),
  getElementById: () => null,
};
