{
  cacert,
  coreutils,
  flox-activations,
  flox-buildenv,
  flox-package-builder,
  flox-mk-container ? ../../mkContainer,
  flox-nix-plugins,
  flox-interpreter,
  flox-src,
  gitMinimal,
  glibcLocalesUtf8,
  glow,
  gnumake,
  inputs,
  lib,
  nixpkgsInputLockedURL,
  nixpkgsLib,
  nix,
  pkgsFor,
  process-compose,
  rust-external-deps,
  rust-toolchain,
  stdenv,
}:
let
  FLOX_VERSION = lib.fileContents "${flox-src}/VERSION";

  # crane (<https://crane.dev/>) library for building rust packages
  craneLib = (inputs.crane.mkLib pkgsFor).overrideToolchain rust-toolchain.toolchain;

  # build time environment variables
  envs =
    rust-external-deps.envs
    // {
      # 3rd party CLIs
      # we want to use our own binaries by absolute path
      # rather than relying on or modifying the user's `PATH` variable
      GIT_PKG = gitMinimal;
      NIX_BIN = "${nix}/bin/nix";
      NIX_VERSION = nix.version;
      GNUMAKE_BIN = "${gnumake}/bin/make";
      SLEEP_BIN = "${coreutils}/bin/sleep";
      PROCESS_COMPOSE_BIN = "${process-compose}/bin/process-compose";
      GLOW_BIN = "${glow}/bin/glow";
      # used internally to ensure CA certificates are available
      NIXPKGS_CACERT_BUNDLE_CRT = cacert.outPath + "/etc/ssl/certs/ca-bundle.crt";

      # Used by `flox build' to access `stdenv` at a known version
      # When utilities from nixpkgs are used by flox at runtime,
      # they should be
      # a) bundled at buildtime if possible (binaries/packages)
      # b) use this version of nixpkgs i.e. (nix library utils such as `lib` and `runCommand`)
      COMMON_NIXPKGS_URL = nixpkgsInputLockedURL inputs.nixpkgs;
      NIXPKGS_LIB_URL = "path:${nixpkgsLib}";
      # Some tests need a URL in https format
      TESTING_BASE_CATALOG_URL = "https://github.com/flox/nixpkgs?rev=${inputs.nixpkgs.rev}";

      # Reexport of the platform flox is being built for
      NIX_TARGET_SYSTEM = stdenv.targetPlatform.system;

      # Compile the base version into the binary (option_env! in
      # flox-core/src/vars.rs) so invocations that bypass the pkgs/flox
      # wrapper — the prompt hook and auto-activation spawn the unwrapped
      # binary via its absolute path — report the real version instead of
      # the 0.0.0-dirty fallback. The wrapper's runtime FLOX_VERSION
      # (which appends the git rev) still takes precedence when set. Only
      # the VERSION file's contents are baked, never the git rev, so this
      # does not invalidate the build cache on every commit.
      inherit FLOX_VERSION;
    }
    // lib.optionalAttrs stdenv.hostPlatform.isLinux {
      LOCALE_ARCHIVE = "${glibcLocalesUtf8}/lib/locale/locale-archive";
    }
    # Our own tools
    # In the dev shell these will be set dynamically
    // lib.optionalAttrs (flox-activations != null) {
      FLOX_ACTIVATIONS_BIN = "${flox-activations}/libexec/flox-activations";
    }
    // lib.optionalAttrs (flox-buildenv != null) {
      FLOX_BUILDENV_NIX = "${flox-buildenv}/lib/buildenv.nix";
    }
    // lib.optionalAttrs (flox-package-builder != null) {
      FLOX_BUILD_MK = "${flox-package-builder}/libexec/flox-build.mk";
      FLOX_EXPRESSION_BUILD_NIX = "${flox-package-builder}/libexec/nef/default.nix";
    }
    // lib.optionalAttrs (flox-nix-plugins != null) {
      NIX_PLUGINS = "${flox-nix-plugins}/lib/nix-plugins";
    }
    // lib.optionalAttrs (flox-mk-container != null) {
      FLOX_MK_CONTAINER_NIX = "${flox-mk-container}/mkContainer.nix";
    }
    // lib.optionalAttrs (flox-interpreter != null) {
      FLOX_INTERPRETER = flox-interpreter;
    };

in
(craneLib.buildDepsOnly (
  {
    pname = "flox-internal-deps";
    version = FLOX_VERSION;
    src = flox-src;

    # `buildDepsOnly` replaces the source of _all_ crates in the workspace
    # with "dummy" packages, essentially empty {lib,main}.rs files.
    # The effect is that cargo will build all required dependencies
    # but not the actual crates in the workspace -- hence "depsOnly".
    # In this case we do want to build some of the crates in the workspace,
    # i.e. flox-rust-sdk, catalog-api-v1, and shared as dependencies of flox.
    # To achieve this, we copy the source of these crates back into the workspace.
    cargoExtraArgs = "--locked -p flox";
    postPatch = ''
      cp -rf --no-preserve=mode ${flox-src}/cli/flox-rust-sdk/* ./cli/flox-rust-sdk
      cp -rf --no-preserve=mode ${flox-src}/cli/flox-manifest/* ./cli/flox-manifest
      cp -rf --no-preserve=mode ${flox-src}/cli/catalog-api-v1/* ./cli/catalog-api-v1
      cp -rf --no-preserve=mode ${flox-src}/cli/factory-api-v1/* ./cli/factory-api-v1
      cp -rf --no-preserve=mode ${flox-src}/cli/floxhub-client/* ./cli/floxhub-client
      cp -rf --no-preserve=mode ${flox-src}/cli/flox-core/* ./cli/flox-core
      cp -rf --no-preserve=mode ${flox-src}/cli/flox-config/* ./cli/flox-config
      cp -rf --no-preserve=mode ${flox-src}/cli/shell_gen/* ./cli/shell_gen
      cp -rf --no-preserve=mode ${flox-src}/cli/flox-test-utils/* ./cli/flox-test-utils
      cp -rf --no-preserve=mode ${flox-src}/cli/systemd/* ./cli/systemd
      cp -rf --no-preserve=mode ${flox-src}/cli/nef-lock-catalog/* ./cli/nef-lock-catalog
      cp -rf --no-preserve=mode ${flox-src}/cli/nix-progress/* ./cli/nix-progress
    '';

    # runtime dependencies
    buildInputs = rust-external-deps.buildInputs ++ [ ];

    # build dependencies
    nativeBuildInputs = rust-external-deps.nativeBuildInputs ++ [ ];

    propagatedBuildInputs =
      rust-external-deps.propagatedBuildInputs
      ++ [
        gitMinimal
        process-compose
        glow
        coreutils # for `sleep infinity`
      ]
      ++ lib.optional (flox-nix-plugins != null) [ flox-nix-plugins ]
      ++ lib.optional (flox-mk-container != null) [ flox-mk-container ];

    # Tests are disabled inside of the build because the sandbox prevents
    # internet access and there are tests that require internet access to
    # resolve flake references among other things.
    doCheck = false;

    passthru = {
      inherit envs;
    };
  }
  // envs
)).overrideAttrs
  (oldAttrs: {
    # avoid rebuilding 3rd party deps
    cargoArtifacts = rust-external-deps;
  })
