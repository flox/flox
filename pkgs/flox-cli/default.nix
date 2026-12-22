{
  bash,
  cacert,
  coreutils,
  darwin,
  flox-interpreter,
  flox-src,
  gitMinimal,
  glibcLocalesUtf8,
  gnused,
  inputs,
  installShellFiles,
  lib,
  nix,
  pkgsFor,
  process-compose,
  rust-internal-deps,
  rust-toolchain,
  rustfmt ? rust-toolchain.rustfmt,
  stdenv,
  # Default FloxHub authentication mode compiled into the binary
  # ("token" or "kerberos"). Kerberos-authenticated on-premise deployments
  # build with "kerberos"; the hosted FloxHub always uses Auth0 regardless.
  defaultAuthnMode ? null,
  # Override automatic publication for private hubs. By default it is enabled
  # only for a private hub compiled into the CLI.
  defaultRemoteSync ? null,
}:
let
  FLOX_VERSION = lib.fileContents "${flox-src}/VERSION";

  # crane (<https://crane.dev/>) library for building rust packages
  craneLib = (inputs.crane.mkLib pkgsFor).overrideToolchain rust-toolchain.toolchain;

  # build time environment variables
  envs =
    let
      auth0BaseUrl = "https://auth.flox.dev";
    in
    {
      # 3rd party CLIs
      # we want to use our own binaries by absolute path
      # rather than relying on or modifying the user's `PATH` variable
      GIT_PKG = gitMinimal;

      # [sic] nix handles `BASH_` variables specially,
      # so we need to use a different name.
      INTERACTIVE_BASH_BIN = "${bash}/bin/bash";

      # Required by flox-activations crate
      X_BASH_BIN = "${bash}/bin/bash";
      COREUTILS = "${coreutils}";

      # Metrics subsystem configuration
      METRICS_EVENTS_URL = "https://z7qixlmjr3.execute-api.eu-north-1." + "amazonaws.com/prod/capture";
      # The v2-events ingest endpoint, with its own API key
      # (`METRICS_EVENTS_API_KEY_V2`) distinct from the legacy key.
      METRICS_EVENTS_URL_V2 = "https://api.flox.dev/events";
      METRICS_EVENTS_API_KEY = "5pAQnBqz5Q7dpqVD9BEXQ4Kdc3D2fGTd3ZgP0XXK";
      METRICS_EVENTS_API_KEY_V2 = "pdCUpFGHGL5ytsYSdPJWP6MyUMnmUwN47mgsTIuX";

      # oauth client id
      OAUTH_CLIENT_ID = "fGrotHBfQr9X1PHGbFoifEWaDPyWZDmc";
      OAUTH_BASE_URL = "${auth0BaseUrl}";
      OAUTH_TOKEN_URL = "${auth0BaseUrl}/oauth/token";
      OAUTH_DEVICE_AUTH_URL = "${auth0BaseUrl}/oauth/device/code";

      # used internally to ensure CA certificates are available
      NIXPKGS_CACERT_BUNDLE_CRT = cacert.outPath + "/etc/ssl/certs/ca-bundle.crt";

      # Reexport of the platform flox is being built for
      NIX_TARGET_SYSTEM = stdenv.targetPlatform.system;
    }
    // lib.optionalAttrs stdenv.hostPlatform.isDarwin {
      PATH_LOCALE = "${darwin.locale}/share/locale";
    }
    // lib.optionalAttrs stdenv.hostPlatform.isLinux {
      LOCALE_ARCHIVE = "${glibcLocalesUtf8}/lib/locale/locale-archive";
    }
    // lib.optionalAttrs (defaultRemoteSync != null) {
      FLOX_DEFAULT_REMOTE_SYNC = lib.boolToString defaultRemoteSync;
    }
    // lib.optionalAttrs (defaultAuthnMode != null) {
      FLOX_DEFAULT_AUTHN_MODE = defaultAuthnMode;
    }
    // rust-internal-deps.passthru.envs;
in
assert lib.assertMsg (
  defaultAuthnMode == null
  || builtins.elem defaultAuthnMode [
    "token"
    "kerberos"
  ]
) "defaultAuthnMode must be null, \"token\", or \"kerberos\"";
craneLib.buildPackage (
  {
    pname = "flox";
    version = FLOX_VERSION;
    src = flox-src;

    # Set up incremental compilation
    cargoArtifacts = rust-internal-deps;
    cargoExtraArgs = "--locked -p flox";

    # runtime dependencies
    buildInputs = rust-internal-deps.buildInputs ++ [ ];

    # build dependencies
    nativeBuildInputs = rust-internal-deps.nativeBuildInputs ++ [
      installShellFiles
      gnused
    ];

    # Ensure all referenced packages are available in the closure.
    # In the past we had issues with rust optimizing away some constants
    # referencing 3rd party crates causing runtime failures.
    #
    # See: <https://github.com/flox/flox/issues/1820>
    propagatedBuildInputs = rust-internal-deps.propagatedBuildInputs ++ [
      # .out like nix.out below: propagating the bare multi-output
      # derivation would prefer its dev output, dragging headers and
      # pkg-config files into the runtime closure. The binary embeds
      # ${bash}/bin/bash (the out output) paths.
      bash.out
      nix.out
      flox-interpreter
    ];

    disallowedReferences = [ nix.dev ];

    # https://github.com/ipetkov/crane/issues/385
    # doNotLinkInheritedArtifacts = true;

    # Tests are disabled inside of the build because the sandbox prevents
    # internet access and there are tests that require internet access to
    # resolve flake references among other things.
    doCheck = false;

    # bundle manpages and completion scripts
    #
    # sed: Removes rust-toolchain from binary. Likely due to toolchain overriding.
    #   unclear about the root cause, so this is a hotfix.
    postInstall = ''
      installShellCompletion --cmd flox                         \
        --bash <( "$out/bin/flox" --bpaf-complete-style-bash; ) \
        --fish <( "$out/bin/flox" --bpaf-complete-style-fish; ) \
        --zsh <( "$out/bin/flox" --bpaf-complete-style-zsh; );

      rm -f $out/bin/crane-*
      for target in "$(basename ${rust-toolchain.rust.outPath} | cut -f1 -d- )" ; do
        sed -i -e "s|$target|eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee|g" $out/bin/flox
      done
    '';

    doInstallCheck = false;
    postInstallCheck = ''
      # Quick unit test to ensure that we are not using any "naked"
      # commands within our scripts. Doesn't hit all codepaths but
      # catches most of them.
      : "''${USER:=$( id -un; )}";
      env -i USER="$USER" HOME="$PWD" "$out/bin/flox" --help > /dev/null;
      env -i USER="$USER" HOME="$PWD" "$out/bin/flox" nix help > /dev/null;
    '';

    passthru = {
      inherit
        envs
        pkgsFor # Needed to build installers
        ;

      ciPackages = [ process-compose ];

      devPackages = [ rustfmt ];

      devEnvs = envs // {
        RUST_SRC_PATH = "${rust-toolchain.rust-src}/lib/rustlib/src/rust/library";
        RUSTFMT = "${rustfmt}/bin/rustfmt";
      };
    };
  }
  // envs
)
