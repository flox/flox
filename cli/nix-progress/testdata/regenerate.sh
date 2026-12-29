#!/usr/bin/env bash
# Regenerate nix-2.36.1-substitute.txt, the full log of Nix 2.36.1
# substituting jq and hello (aarch64-darwin, 5 paths) from cache.nixos.org
# into an empty store. Run it again with another Nix to check for changes.
set -euo pipefail
cd "$(dirname "$0")"

# Nix refuses a store under a symlink, like macOS /var, so resolve it.
store="$(cd "$(mktemp -d)" && pwd -P)"
trap 'chmod -R u+w "$store"; rm -rf "$store"' EXIT

nix --extra-experimental-features 'nix-command flakes' \
  run github:NixOS/nix/2.36.1#nix -- \
  build --store "$store" --substituters https://cache.nixos.org --no-link \
  --extra-experimental-features nix-command \
  --log-format internal-json \
  /nix/store/lq43hfzpp8v2s9vwfrbhrx0grizymbd2-jq-1.8.2-bin \
  /nix/store/vfnpxc2nmv1mwmx3bz63hkd8wyx5dvg0-hello-2.12.3 \
  2> nix-2.36.1-substitute.txt
