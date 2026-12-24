def slugify(s: str) -> str:
    return "_".join(s.lower().split())


def truncate(s: str, n: int) -> str:
    return s if len(s) <= n else s[: n - 1] + "…"
