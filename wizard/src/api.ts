// Calls to the server, and the shapes of its answers (schemas/api.openapi.yaml).

export type NotAdmin = {
  issuer: string;
  subject: string;
  email: string;
  name: string | null;
  expected: string;
  why: "other_address" | "not_verified";
};

export type SetupStatus = {
  oidc: boolean;
  admin_signed_in: boolean;
  not_admin: NotAdmin[];
  github_app: boolean;
  bundle_key: boolean;
  first_bundle: boolean;
  repos: number;
  server: string;
  install_url: string | null;
};

export type AppManifest = { manifest: unknown; state: string; register_url: string };

/** What went wrong and what to do next, in the server's words. */
export class ApiProblem extends Error {
  constructor(
    readonly status: number,
    readonly code: string,
    message: string,
    readonly next: string,
  ) {
    super(message);
  }
}

/**
 * Calls the server. Addresses are relative, so the pages also work behind a proxy that adds a path.
 * `token` is the setup token; without it the session cookie counts.
 */
export async function call<T>(
  method: "GET" | "POST" | "PUT",
  path: string,
  options: { token?: string; body?: unknown } = {},
): Promise<T> {
  const headers: Record<string, string> = {};
  if (options.token !== undefined) headers["Authorization"] = `Bearer ${options.token}`;
  if (options.body !== undefined) headers["Content-Type"] = "application/json";
  let response: Response;
  try {
    response = await fetch(path, {
      method,
      headers,
      ...(options.body === undefined ? {} : { body: JSON.stringify(options.body) }),
    });
  } catch {
    throw new ApiProblem(
      0,
      "unreachable",
      "The server can't be reached.",
      "Check that it is running and that you are on the right network.",
    );
  }
  const text = await response.text();
  if (response.ok) return (text === "" ? null : JSON.parse(text)) as T;
  throw problemOf(response.status, text);
}

function problemOf(status: number, text: string): ApiProblem {
  try {
    const body: unknown = JSON.parse(text);
    if (body !== null && typeof body === "object" && "message" in body) {
      const { error, message, next } = body as Record<string, unknown>;
      return new ApiProblem(status, String(error), String(message), String(next ?? ""));
    }
  } catch {
    // Not from preci-server: a proxy answered.
  }
  return new ApiProblem(
    status,
    "unexpected",
    `Something between you and preci answered with status ${status}.`,
    "If there is a proxy in front of preci-server, look at its log.",
  );
}

export function asProblem(error: unknown): ApiProblem {
  if (error instanceof ApiProblem) return error;
  return new ApiProblem(
    0,
    "page_broke",
    `This page has a bug: ${error instanceof Error ? error.message : String(error)}`,
    "Reload the page. If it happens again, report it with this message.",
  );
}
