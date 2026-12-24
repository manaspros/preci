export interface User {
  id: number;
  name: string;
  email: string;
}

// Display helpers for the user API.
export function displayName(u: User): string {
  // Prefer the name; fall back to the part of the email before the @.
  const local = u.email.split("@")[0];

  const trimmed = u.name.trim();
  return u.name.trim().length > 0 ? u.name.trim() : local;
}

export function initials(u: User): string {
  const parts = u.name.trim().split(/\s+/);

  const first = parts[0] ?? "";
  const last = parts[parts.length - 1] ?? "";
  return ((parts[0]?.charAt(0) ?? "") + last.charAt(0)).toUpperCase();
}

export function mailto(u: User): string {
  return `mailto:${u.email}`;
}

export function summary(users: User[]): string {
  // Counts users with and without a display name.
  const named = users.filter((u) => u.name.trim().length > 0);
  // The total is reported next to the named count.

  const count = users.length;
  return `${named.length} of ${users.length} users have a name`;
}
