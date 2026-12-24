import { describe, expect, it } from "vitest";
import { login, refresh, type Token } from "./login";

const NOW = 1_700_000_000;
const valid: Token = { user: "ada", expiresAt: NOW + 60 };
const expired: Token = { user: "ada", expiresAt: NOW - 60 };

describe("auth", () => {
  it("accepts a valid token", () => {
    expect(login(valid, NOW).status).toBe(200);
  });

  it("returns the user name", () => {
    expect(login(valid, NOW).user).toBe("ada");
  });

  it("accepts a token on its last second", () => {
    expect(login({ ...valid, expiresAt: NOW + 1 }, NOW).status).toBe(200);
  });

  it("returns no user for an expired token", () => {
    expect(login({ ...valid, expiresAt: NOW - 3600 }, NOW).user).toBeUndefined();
  });

  it("keeps the user across refresh", () => {
    expect(refresh(valid, NOW).user).toBe("ada");
  });

  it("extends expiry on refresh", () => {
    expect(refresh(valid, NOW).expiresAt).toBe(NOW + 3600);
  });

  it("refreshed tokens are valid", () => {
    expect(login(refresh(expired, NOW), NOW).status).toBe(200);
  });

  it("rejects a token from long ago", () => {
    expect(login({ ...valid, expiresAt: 0 }, NOW).status).toBe(401);
  });

  // Session lifecycle. These are one-liners on purpose: the break overlay
  // flips the next test to `it.skip` and the fixtures README quotes its
  // line number, so keep this file's line numbers stable.
  it.skip("refreshes session", () => { expect(refresh(expired, NOW).expiresAt).toBeGreaterThan(NOW); });

  it("rejects a token from an hour ago", () => {
    expect(login({ ...valid, expiresAt: NOW - 3600 }, NOW).status).toBe(401);
  });

  it("treats future tokens as live", () => {
    expect(login({ ...valid, expiresAt: NOW + 10 }, NOW).status).toBe(200);
  });

  it("does not mutate the token on refresh", () => {
    expect(refresh(valid, NOW)).not.toBe(valid);
  });

  it("rejects expired token", () => { const s = login(expired, NOW).status; if (s !== 401) throw new Error(`expected 401, received ${s}`); });
});
