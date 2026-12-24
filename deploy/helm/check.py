#!/usr/bin/env python3
"""Checks what the chart renders. Run from the repo root: python3 deploy/helm/check.py

Needs `helm` and PyYAML. HELM=<command> uses another helm.
"""

import os
import subprocess
import sys
from pathlib import Path

import yaml

HELM_DIR = Path(__file__).resolve().parent
CHART = HELM_DIR / "preci"
GOLDEN = HELM_DIR / "golden"
HELM = os.environ.get("HELM", "helm").split()
PUBLIC_URL = "publicUrl=https://preci.example.com"

failures = []


def check(ok, what):
    if not ok:
        failures.append(what)


def render(*args):
    return subprocess.run(
        [*HELM, "template", "preci", str(CHART), "--namespace", "default", *args],
        capture_output=True,
        text=True,
        encoding="utf-8",
    )


def documents(text):
    """The manifests as data, so blank lines, comments and key order don't matter."""
    found = [doc for doc in yaml.safe_load_all(text) if doc]
    return sorted(found, key=lambda doc: (doc["kind"], doc["metadata"]["name"]))


def pod_specs(docs):
    for doc in docs:
        if doc["kind"] == "Pod":
            yield doc["metadata"]["name"], doc["spec"]
        elif doc["kind"] == "StatefulSet":
            yield doc["metadata"]["name"], doc["spec"]["template"]["spec"]


def check_pod(name, pod):
    security = pod.get("securityContext", {})
    check(pod.get("automountServiceAccountToken") is False, f"{name}: mounts a service account token")
    check(security.get("runAsNonRoot") is True, f"{name}: may run as root")
    check(security.get("runAsUser", 0) != 0, f"{name}: runs as user 0")
    for container in [*pod.get("initContainers", []), *pod["containers"]]:
        inner = container.get("securityContext", {})
        check(inner.get("readOnlyRootFilesystem") is True, f"{name}: the root filesystem is writable")
        check(inner.get("allowPrivilegeEscalation") is False, f"{name}: may gain privileges")
        check(inner.get("capabilities", {}).get("drop") == ["ALL"], f"{name}: keeps capabilities")
        check(inner.get("privileged") is not True, f"{name}: is privileged")


def check_golden(kind):
    result = render("-f", str(GOLDEN / f"{kind}-values.yaml"))
    if result.returncode != 0:
        check(False, f"{kind}: helm template failed: {result.stderr.strip()}")
        return
    docs = documents(result.stdout)
    want = documents((GOLDEN / f"{kind}.yaml").read_text(encoding="utf-8"))
    names = [f"{d['kind']}/{d['metadata']['name']}" for d in docs]
    wanted = [f"{d['kind']}/{d['metadata']['name']}" for d in want]
    check(names == wanted, f"{kind}: renders {names}, golden has {wanted}")
    for got, expected, name in zip(docs, want, names):
        check(got == expected, f"{kind}: {name} differs from golden/{kind}.yaml")

    pods = list(pod_specs(docs))
    check(len(pods) == 2, f"{kind}: expected the server and the test pod, found {len(pods)}")
    for name, pod in pods:
        check_pod(name, pod)
    for doc in docs:
        check(doc["kind"] != "ServiceAccount", f"{kind}: creates a service account")

    # A database address carries a password, so none may be written out.
    check("postgres://" not in result.stdout, f"{kind}: a database address is in the manifests")
    for _, pod in pods:
        for container in pod["containers"]:
            for env in container.get("env", []):
                if env["name"] == "PRECI_DATABASE_URL":
                    check("value" not in env, f"{kind}: PRECI_DATABASE_URL is written out")


def check_refused(what, args, *words):
    result = render(*args)
    check(result.returncode != 0, f"{what}: was accepted")
    for word in words:
        check(word in result.stderr, f"{what}: the message doesn't say {word!r}: {result.stderr.strip()}")
    return result


def main():
    workspace = (HELM_DIR.parents[1] / "Cargo.toml").read_text(encoding="utf-8")
    try:
        chart = yaml.safe_load((CHART / "Chart.yaml").read_text(encoding="utf-8"))
    except OSError as error:
        sys.exit(f"FAIL: no chart: {error}")
    check(chart["apiVersion"] == "v2", "Chart.yaml: apiVersion must be v2")
    check(f'version = "{chart["appVersion"]}"' in workspace, "Chart.yaml: appVersion isn't the server's version")

    for kind in ("sqlite", "postgres"):
        check_golden(kind)

    check_refused("no publicUrl", [], "publicUrl is required", "--set publicUrl=https://")
    check_refused("publicUrl without a scheme", ["--set", "publicUrl=preci.example.com"], "publicUrl must start with")
    check_refused("replicas: 2", ["--set", PUBLIC_URL, "--set", "replicas=2"], "replicas must be 0 or 1", "background jobs")
    for key in ("database.url", "database.password"):
        result = check_refused(key, ["--set", PUBLIC_URL, "--set", f"{key}=hunter2"], "database.existingSecret")
        check("hunter2" not in result.stdout + result.stderr, f"{key}: the password is printed")
    check_refused(
        "a private key as the CA",
        ["--set", PUBLIC_URL, "--set", "database.existingSecret=db", "--set", "database.caCertificate=PRIVATE KEY"],
        "private key",
    )

    for failure in failures:
        print(f"FAIL: {failure}")
    if failures:
        sys.exit(1)
    print("The chart renders as expected.")


if __name__ == "__main__":
    main()
