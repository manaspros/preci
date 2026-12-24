import { expect, it } from "vitest";
import { slug } from "./slug";

it("slugifies", () => {
  expect(slug("Hello  World")).toBe("hello-world");
});
