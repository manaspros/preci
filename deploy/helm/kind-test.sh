#!/usr/bin/env bash
# Lints and renders the chart, installs it in a kind cluster and checks it. DATABASE is sqlite or
# postgres. For before-release.yml, on Linux: it needs Docker, kind, kubectl, helm and Python with
# PyYAML.
set -eo pipefail
diagnose() {
  status=$?
  if [ "$status" != 0 ]; then
    kubectl get all,pvc,networkpolicy || true
    kubectl describe pod preci-0 || true
    kubectl logs statefulset/preci || true
  fi
}
trap diagnose EXIT

echo "== Lint"
helm version
for values in deploy/helm/golden/*-values.yaml; do
  helm lint --strict deploy/helm/preci -f "$values"
done

echo "== Render"
python deploy/helm/check.py

echo "== Build the image"
docker build -f deploy/Dockerfile -t preci-server:0.1.0 .

echo "== Start a cluster with the image"
kind create cluster --wait 120s
kind load docker-image preci-server:0.1.0

echo "== Start Postgres"
if [ "$DATABASE" = postgres ]; then
  password=$(openssl rand -hex 24)
  echo "::add-mask::$password"
  DB_PASSWORD=$password
  kubectl run postgres --image=postgres:17-bookworm --port=5432 --expose \
    --env=POSTGRES_USER=preci --env=POSTGRES_DB=preci \
    --env=POSTGRES_PASSWORD="$password" --env=POSTGRES_INITDB_ARGS=--encoding=UTF8
  kubectl wait pod/postgres --for=condition=Ready --timeout=180s
  # Over TCP: the temporary server that sets up a new database listens on a socket only.
  timeout 180 bash -c 'until kubectl exec postgres -- pg_isready -h 127.0.0.1 -U preci; do sleep 2; done'
  kubectl create secret generic preci-database \
    --from-literal=url="postgres://preci:$password@postgres:5432/preci?sslmode=disable"
fi

echo "== Install"
database=()
if [ "$DATABASE" = postgres ]; then
  database=(--set database.existingSecret=preci-database)
fi
helm install preci deploy/helm/preci --set publicUrl=https://preci.example.com \
  "${database[@]}" --wait --timeout 5m

echo "== helm test"
helm test preci --logs

echo "== The command in the notes prints the setup link"
command=$(helm get notes preci | grep 'kubectl logs')
bash -o pipefail -c "$command" | grep -E 'Open https://preci\.example\.com/setup\?token=[^ ]+ to finish setup'

echo "== The server isn't root, can't change its own files and has no token"
test "$(kubectl exec preci-0 -- id -u)" != 0
kubectl exec preci-0 -- grep -E '^[^ ]+ / [^ ]+ ro[, ]' /proc/mounts
kubectl exec preci-0 -- test ! -e /var/run/secrets/kubernetes.io/serviceaccount

echo "== The data is still there after the pod is deleted"
sql() { kubectl exec postgres -- psql -U preci -d preci -v ON_ERROR_STOP=1 -tAc "$1"; }
if [ "$DATABASE" = postgres ]; then
  sql "INSERT INTO settings (key, value) VALUES ('ci_marker', 'kept')"
  kubectl exec preci-0 -- test ! -e /data/preci.db
else
  kubectl exec preci-0 -- sh -c 'echo kept > /data/ci_marker'
  # The same file, not a new database with the same name.
  inode=$(kubectl exec preci-0 -- stat -c %i /data/preci.db)
fi
uid=$(kubectl get pod preci-0 -o jsonpath='{.metadata.uid}')

kubectl delete pod preci-0 --wait
kubectl rollout status statefulset/preci --timeout=180s
test "$(kubectl get pod preci-0 -o jsonpath='{.metadata.uid}')" != "$uid"

if [ "$DATABASE" = postgres ]; then
  test "$(sql "SELECT value FROM settings WHERE key = 'ci_marker'")" = kept
else
  test "$(kubectl exec preci-0 -- cat /data/ci_marker)" = kept
  test "$(kubectl exec preci-0 -- stat -c %i /data/preci.db)" = "$inode"
fi
helm test preci

echo "== The password isn't in the release"
if [ "$DATABASE" = postgres ]; then
  release=$(helm get all preci)
  if grep -qF "$DB_PASSWORD" <<<"$release"; then
    echo "The database password shows up in the release." >&2
    exit 1
  fi
fi
