#!/usr/bin/env bash

# Build a package on this runner and publish its closure, the local
# counterpart of remote-execute-nix-build.sh.

set -euxo pipefail

function main() {
  local -r usage="USAGE: local-nix-build.sh <attr_path> <remote store> [<build cache>]"
  local -r attr_path=${1?$usage}
  shift
  local -r remote_store=${1?$usage}
  shift
  local -r build_cache=${1:-}

  local drv
  drv="$(nix build \
    --no-link \
    --print-build-logs \
    --json \
    ".#$attr_path" | jq -r '.[0].drvPath')"

  # Its own copy of the signing key, like remote-execute-nix-build.sh, so
  # it cannot drift from the one common-setup wrote for the CI cache.
  local secret_key
  secret_key="$(mktemp)"
  printenv NIX_SUBSTITUTER_KEY >"$secret_key"

  nix copy \
    --to "$remote_store?secret-key=$secret_key" \
    "$drv" \
    "$drv^*"

  # The copy above only publishes the product closures. Everything built
  # along the way (toolchains, test dependencies) otherwise lives only on
  # the sticky disk, so also push the build-time closure to the CI cache,
  # minus what cache.nixos.org already serves. A skipped path is still
  # uploaded when a pushed path references it, since a binary cache only
  # accepts paths whose references it holds. Best effort: a failed push
  # must not fail the build, and if the cache.nixos.org lookup fails
  # nothing is skipped.
  #
  # Keep in sync with the same block in remote-execute-nix-build.sh.
  if [ -n "$build_cache" ]; then
    (
      paths=$(mktemp)
      cached=$(mktemp)
      trap 'rm -f "$paths" "$cached"' EXIT
      nix-store --query --requisites --include-outputs "$drv" \
        | grep -v '\.drv$' >"$paths"
      awk -F/ '{ printf "url = \"https://cache.nixos.org/%s.narinfo\"\noutput = \"/dev/null\"\n", substr($4, 1, 32) }' "$paths" \
        | curl --silent --head --parallel --parallel-max 32 --config - \
            --write-out '%{http_code} %{url_effective}\n' \
        | awk '$1 == 200 { n = split($2, p, "/"); sub(/\.narinfo$/, "", p[n]); print p[n] }' >"$cached" \
        || true
      # Not what gets uploaded: nix copy skips paths the CI cache already has.
      echo "$(grep -cvFf "$cached" "$paths") of $(grep -c '' "$paths") build-time paths are not on cache.nixos.org, copying them to the CI cache"

      { set +x; } 2>/dev/null
      unset AWS_SESSION_TOKEN
      export AWS_ACCESS_KEY_ID="$AWS_R2_ACCESS_KEY_ID"
      export AWS_SECRET_ACCESS_KEY="$AWS_R2_SECRET_ACCESS_KEY"
      set -x
      # The cache URL may already carry query parameters.
      sep='?'
      [[ "$build_cache" == *\?* ]] && sep='&'
      # A cold push can be several GB: stop it after 30 minutes so it cannot
      # run into the job timeout. Uploaded paths stay, so the next run picks up
      # where this one stopped.
      { grep -vFf "$cached" "$paths" || true; } \
        | nix copy --extra-experimental-features nix-command --stdin \
            --to "$build_cache${sep}secret-key=$secret_key&compression=zstd" &
      copy=$!
      { sleep 1800 && kill "$copy"; } >/dev/null 2>&1 &
      watchdog=$!
      status=0
      wait "$copy" || status=$?
      pkill -P "$watchdog" 2>/dev/null || true
      kill "$watchdog" 2>/dev/null || true
      exit "$status"
    ) || echo "::warning::Failed or timed out pushing the build-time closure to the CI cache"
  fi
}
main "$@"
