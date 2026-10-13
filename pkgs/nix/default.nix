# ============================================================================ #
#
# Selects the version of `nix' that flox builds against.
#
# The pinned nixpkgs packages 2.36.0 as `nixVersions.nix_2_36`. 2.36.1 makes
# `plugin-files` appendable again, which `--option extra-plugin-files` needs
# to load `flox-nix-plugins`, so re-point the 2.36 component set at that tag
# with `overrideSource`. Setting `src` through `overrideScope` is not enough:
# with an empty patch list the scope keeps the source it already captured and
# only the version string changes.
#
# TODO: reduce this to `nixVersions.nix_2_36` once the pinned nixpkgs carries
# 2.36.1. `flox-nix-plugins` must be ported along with every minor bump.
#
# ---------------------------------------------------------------------------- #
{
  nixVersions,
  nixDependencies,
  fetchFromGitHub,
  brotli-fixed,
  curl-brotli-fixed,
}:
let
  version = "2.36.1";
  src = fetchFromGitHub {
    owner = "NixOS";
    repo = "nix";
    tag = version;
    hash = "sha256-CjvipPJ0aDtROtG9A9M/hKnP13+ZJCgei31KsIwUMN4=";
  };
in
(nixVersions.extend (
  _: prev: {
    nixComponents_2_36 = (prev.nixComponents_2_36.overrideSource src).overrideScope (
      _: _: {
        inherit version;
        # CVE-2026-111497: see `brotli-fixed` in flake.nix.
        brotli = brotli-fixed;
        curl = curl-brotli-fixed;
        # nixDependencies' aws-sdk-cpp is trimmed to the APIs nix uses.
        aws-sdk-cpp = nixDependencies.aws-sdk-cpp.override { curl = curl-brotli-fixed; };
      }
    );
  }
)).nix_2_36
# ---------------------------------------------------------------------------- #
#
#
#
# ============================================================================ #
