#!/usr/bin/env bash
# A real Linux systemd host on the disposable Kind network.
worker=flame-ci-worker
flame_namespace=flame-1
flame_name=flame-1
kube=(kubectl -n "$flame_namespace")
management_kube=(kubectl -n flame-system)
worker_exec() { docker exec "$worker" "$@"; }
worker_exec_stdin() { docker exec -i "$worker" "$@"; }
worker_cli() {
  timeout 60 docker exec "$worker" /usr/local/flame/bin/flmctl \
    --config /usr/local/flame/conf/flmlet-client.yaml "$@"
}
wait_worker_ready() {
  local output="${1:?status output path required}" previous="${2:-}"
  for attempt in {1..90}; do
    if "${kube[@]}" get flameworker "$worker" -o json > "$output" \
      && jq -e --arg worker "$worker" --arg previous "$previous" '.metadata.generation as $generation | .status.observedGeneration==$generation
        and .status.hostname==$worker and .status.registered and .status.cacheReady
        and (.status.configHash|length)==64 and .status.fem.activeState=="active"
        and .status.objectCache.activeState=="active" and .status.lastHeartbeatTime!=$previous
        and any(.status.conditions[]; .type=="Ready" and .status=="True" and .observedGeneration==$generation)' "$output" >/dev/null; then return; fi
    sleep 2
  done
  cat "$output" >&2
  return 1
}
wait_cluster_ready() {
  for attempt in {1..120}; do
    if "${kube[@]}" get flamecluster "$flame_name" -o json \
      | jq -e '.metadata.generation as $generation | .status.observedGeneration==$generation
        and (.status.controlPlaneCa | type=="string" and length>0)
        and any(.status.conditions[]; .type=="Ready" and .status=="True" and .observedGeneration==$generation)' >/dev/null; then return; fi
    sleep 2
  done
  echo 'Cluster did not return to Ready with published control-plane TLS trust' >&2
  return 1
}
# The Secret contains the full scope. Only pass HOST:PORT to the installer.
bootstrap_credentials() {
  local output="${1:?credential path required}" previous="${2:-}"
  for attempt in {1..90}; do
    if "${kube[@]}" get secret "$flame_name-join" -o json \
      | jq -e '.data | {endpoint:(.endpoint|@base64d|split("/")[0]),token:(.token|@base64d)}
        | select(.token|test("^[A-Za-z0-9_-]{22}$"))' \
          > "$output" 2>/dev/null; then
      if [[ -z "$previous" ]] || jq -se '.[0].token != .[1].token' "$previous" "$output" >/dev/null; then return; fi
    fi
    sleep 2
  done
  echo 'Operator did not publish current join credentials' >&2
  return 1
}

# Keep the token out of Docker argv, shell traces and result artifacts.
run_join() {
  local credentials="$1" limit="$2" endpoint
  shift 2
  endpoint="$(jq -er .endpoint "$credentials")"
  jq -er .token "$credentials" | timeout "$limit" docker exec -i "$worker" sh -ec '
    umask 077
    token_file="$(mktemp)"
    trap '\''rm -f "$token_file"'\'' EXIT
    cat > "$token_file"
    sh /ci/setup.sh --token-file "$token_file" --artifacts-dir /ci-artifacts "$@"
  ' join --join "$endpoint" "$@"
}

join_worker() (
  set -euo pipefail
  umask 077
  local runtime="${1:?runtime required}" label="${2:-join}" credentials address
  mkdir -p "$runtime/secrets"
  credentials="$(mktemp "$runtime/secrets/flmlet-join.XXXXXX")"
  trap 'rm -f "$credentials"' EXIT
  bootstrap_credentials "$credentials" || return 1
  address="$(docker inspect "$worker" --format '{{(index .NetworkSettings.Networks "kind").IPAddress}}')"
  # Adopt the fixture's prepared runtime and vendor units. The operator creates
  # the worker and its scoped identity on the first join.
  run_join "$credentials" 2100 --prefix /usr/local/flame --adopt-existing --worker "$worker" \
    --address "$address" --manage-object-cache --max-executors 2 --shims host \
    > "$runtime/flmlet-$label.log" 2>&1
)

expect_join_rejected() {
  local credentials="$1" probe="$2" log="$3" expected="$4" rejected=0
  shift 4
  run_join "$credentials" 90 --prefix "/tmp/$probe" --systemd-dir "/tmp/$probe-units" \
    --worker "$probe" --address 192.168.250.250 "$@" > "$log" 2>&1 || rejected=$?
  [[ "$rejected" != 0 && "$rejected" != 124 && "$rejected" != 137 ]]
  grep -Fq "$expected" "$log"
  local created
  created="$(kubectl get flameworkers -A --field-selector="metadata.name=$probe" -o name)"
  [[ -z "$created" ]] || { echo 'Rejected token created a worker' >&2; exit 1; }
}
