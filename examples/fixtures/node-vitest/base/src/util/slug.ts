export function slug(s: string): string {
  return s.toLowerCase().trim().split(/\s+/).join("-");
}
