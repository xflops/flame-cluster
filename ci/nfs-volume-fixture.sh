#!/usr/bin/env bash
# Export a disposable NFS share to the Kind network on the Linux runner.
set -euo pipefail
action="${1:?setup or cleanup required}"
runtime="$(cd "${2:?test result directory required}" && pwd)"
fixture="$runtime/nfs-fixture.txt"

case "$action" in
  setup)
    [[ ! -e "$fixture" ]]
    IFS=$'\t' read -r server subnet < <(docker network inspect kind | jq -er '
      [.[0].IPAM.Config[] | select((.Gateway // "") | test("^[0-9.]+$"))] |
      if length == 1 then .[0] | [.Gateway, .Subnet] | @tsv
      else error("Expected one IPv4 Kind bridge gateway")
      end')
    export_dir="$(mktemp -d "$runtime/nfs-export.XXXXXX")"
    chmod 0755 "$export_dir"
    sudo -n modprobe nfsd
    sudo -n modprobe nfsv4
    sudo -n systemctl start rpcbind nfs-kernel-server
    sudo -n exportfs -i -o rw,sync,no_subtree_check,no_root_squash,insecure "$subnet:$export_dir"
    printf '%s\n' "$server" "$subnet" "$export_dir" > "$fixture"
    sudo -n exportfs -v > "$runtime/nfs-exports.log"
    ;;
  cleanup)
    [[ -f "$fixture" ]] || exit 0
    mapfile -t nfs < "$fixture"
    sudo -n exportfs -u "${nfs[1]}:${nfs[2]}"
    ;;
  *)
    printf 'Unknown NFS fixture action %s\n' "$action" >&2
    exit 2
    ;;
esac
