# Kubernetes

The Helm chart runs the preci server as one pod, with SQLite on a volume or your own Postgres. It
needs Kubernetes 1.25 or newer.

**Nobody has installed this chart on a real cluster.** It has not been rendered by Helm either.
Read the output of `helm template` before you install.

No image and no chart are published. Build the image from the repo root and push it to a registry
your cluster can pull from:

```sh
docker build -f deploy/Dockerfile -t registry.example.com/preci-server:0.1.0 .
docker push registry.example.com/preci-server:0.1.0
```

Then install. `publicUrl` is the address people and GitHub use:

```sh
helm install preci deploy/helm/preci \
  --set publicUrl=https://preci.example.com \
  --set image.repository=registry.example.com/preci-server
```

The notes at the end print the command that shows the setup link. Open it and go on with step 2 of
the [self-hosting guide](org-self-host.md).

## What to know

- **TLS:** the chart makes a Service on port 8787 and no certificate. Put your own proxy in front,
  or turn on `ingress.enabled`.
- **One server only:** `replicas` is 0 or 1. Don't scale it.
- **Database:** choose on the first install. Nothing moves data between SQLite and Postgres.
- **Network policy:** on by default. It lets the server connect to DNS and to TCP ports 443 and
  5432 only. Add others to `networkPolicy.egressPorts`.
- **Model proxy:** a server that reaches the internet only through an HTTP proxy can't offer it.

The [chart's README](../../deploy/helm/preci/README.md) has every value, the Postgres steps and how
to check an install.

## Next

[Run your own server](org-self-host.md), from the start to the first green pull request
