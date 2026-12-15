#!/usr/bin/env bash
# Publish the tested images together under a single Docker Hub tag.
set -euo pipefail
: "${GITHUB_SHA:?}" "${1:?expected image digest output path}"
components=(flame-operator flame-cluster flame-ui)
work="$(mktemp -d)"
trap 'rm -rf "$work"' EXIT

for arch in amd64 arm64; do
  podman load --input "images/flame-images-$arch.tar.gz"
done

# Assemble and validate every index locally before moving any public tag.
for component in "${components[@]}"; do
  list="localhost/$component:$GITHUB_SHA"
  podman manifest create "$list"
  for arch in amd64 arm64; do
    # Docker archives may carry the registry prefix or an unqualified name.
    image="docker.io/xflops/$component:sha-$GITHUB_SHA-$arch"
    if ! podman image exists "$image"; then
      image="localhost/${image#docker.io/}"
    fi
    podman manifest add "$list" "containers-storage:$image"
  done
  podman manifest inspect "$list" | jq -e '
    [.manifests[].platform | .os + "/" + .architecture] | sort == ["linux/amd64", "linux/arm64"]
  ' >/dev/null
done

for component in "${components[@]}"; do
  podman manifest push --all --digestfile "$work/$component" \
    "localhost/$component:$GITHUB_SHA" "docker://docker.io/xflops/$component:latest"
  digest="$(<"$work/$component")"
  if [[ ! "$digest" =~ ^sha256:[0-9a-f]{64}$ ]]; then
    echo "Invalid published image digest for $component" >&2
    exit 1
  fi
  printf '# image %s %s\n' "$component" "$digest" >> "$work/digests"
done
mv "$work/digests" "$1"
