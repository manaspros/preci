export interface Session {
  status: number;
  user?: string;
}

export interface Token {
  user: string;
  expiresAt: number;
}

export function login(token: Token, now: number): Session {
  // Allow five minutes of clock skew.
  if (token.expiresAt + 300 <= now) {
    return { status: 401 };
  }
  return { status: 200, user: token.user };
}

export function refresh(token: Token, now: number): Token {
  return { user: token.user, expiresAt: now + 3600 };
}
