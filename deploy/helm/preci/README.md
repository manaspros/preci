# preci Helm chart

Runs the preci org server on Kubernetes 1.25 or newer: one pod, SQLite on a persistent volume, or Postgres.

## Install

No image or chart is published yet. Build the image from the repo root and put it where your cluster can pull it:

```sh
docker build -f deploy/Dockerfile -t registry.example.com/preci-server:0.1.0 .
docker push registry.example.com/preci-server:0.1.0
```

Then install. `publicUrl` is the address people and GitHub use to reach the server, and it is required:

```sh
helm install preci deploy/helm/preci \
  --set publicUrl=https://preci.example.com \
  --set image.repository=registry.example.com/preci-server
```

The notes end with the command that prints the setup link.

## Reaching it

The chart makes a ClusterIP Service on port 8787. It doesn't handle TLS itself. Either point your own proxy at the Service, or let the chart make an Ingress:

```sh
helm upgrade preci deploy/helm/preci --reuse-values \
  --set ingress.enabled=true --set ingress.className=nginx --set ingress.tlsSecret=preci-tls
```

The Ingress uses the host name of `publicUrl` and serves it at `/`.

## Postgres

Choose the database on the first install. Nothing moves data from one to the other, and Kubernetes refuses an upgrade that switches.

Put the address in a file named `database-url`, with no newline at the end, such as `postgres://preci:PASSWORD@db.example.com:5432/preci`. Then:

```sh
kubectl create secret generic preci-database --from-file=url=database-url
helm install preci deploy/helm/preci --set publicUrl=https://preci.example.com \
  --set database.existingSecret=preci-database
```

The database must be UTF-8. The server checks its certificate unless the address says `sslmode=disable`. If your own authority signed it, add `?sslrootcert=/etc/preci/database-ca/ca.crt` to the address and install with `--set-file database.caCertificate=ca.crt`.

A change to the Secret takes effect after `kubectl rollout restart statefulset/preci`.

## Data

With SQLite, everything is on the claim `data-preci-0`, including the GitHub App's key. Back it up. `helm uninstall` keeps the claim; to delete the data as well, run `kubectl delete pvc data-preci-0`.

## One server

`replicas` is 0 or 1, because the server's background jobs assume there is no other. Don't scale the StatefulSet with `kubectl scale` either. An upgrade stops the old pod before it starts the new one, so the server is down for a few seconds.

## Network policy

On by default. It lets anyone reach port 8787, and lets the server connect to DNS and to TCP ports 443 and 5432. Change these if yours differ:

| Value | For |
|---|---|
| `networkPolicy.ingressFrom` | limiting who reaches the server, such as your ingress controller's namespace |
| `networkPolicy.egressPorts` | a Postgres or GitHub Enterprise Server on another port |
| `networkPolicy.extraEgress` | any other rule |
| `networkPolicy.enabled=false` | no policy |

It only takes effect if the cluster's network plugin enforces policies.

## Other values

`values.yaml` describes each one. For GitHub Enterprise Server, set `github.url` and `github.apiUrl`.

## Check an install

```sh
helm test preci
```
