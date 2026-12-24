import { describe, expect, it } from "vitest";
import { roundCents, total } from "./cents";

describe("billing", () => {
  it("rounds cents", () => {
    expect(roundCents(1.005)).toBe(1.01);
  });

  it("sums prices", () => {
    expect(total([1.5, 2.25])).toBe(3.75);
  });
});
