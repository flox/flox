---
title: FLOX
description: "Flox is a virtual environment and package manager in one. Build environments that layer dependencies and stay portable across the software lifecycle."
section: 1
header: "Flox User Manuals"
...

# NAME

flox - developer environments you can take with you

# SYNOPSIS

```text
flox [<general options>] <command>
     [<command options>]
     [<args>] ...
```

# DESCRIPTION

Flox is a virtual environment and package manager all in one.

With Flox you create environments that layer and provide dependencies just
where it matters,
making them portable across the full software lifecycle.

## Command Line Completions

Flox ships with command line completions for `bash`, `fish` and `zsh`.
These completions are installed alongside Flox.

# OPTIONS

```{.include}
./include/general-options.md
```

## Flox Options

`--version`
:   Print `flox` version.

# COMMANDS

## Manage environments

`init`
:   Create an environment in the current directory.

`envs`
:   Show active and available environments.

`delete`
:   Delete an environment.

## Use environments

`activate`
:   Enter the environment, run `flox deactivate` to leave.

`develop`
:   Enter a development shell for a Nix expression build.

`deactivate`
:   Deactivate the current environment.

`run`
:   Run a command from a Flox Catalog package.

`services`
:   Manage services in an environment.

## Discover packages

`search`
:   Search for system or library packages to install.

`show`
:   Show details about a single package.

## Modify environments

`install`, `i`
:   Install packages into an environment.

`list`, `l`
:   List packages installed in an environment.

`edit`
:   Edit declarative environment configuration file.

`include`
:   Compose environments together.

`upgrade`
:   Upgrade packages in an environment.

`uninstall`
:   Uninstall installed packages from an environment.

`generations`
:   Version control for environments pushed to FloxHub.

## Share with others

`build`
:   Build packages for Flox.

`publish`
:   Publish packages for Flox.

`push`
:   Send an environment to FloxHub.

`pull`
:   Pull an environment from FloxHub.

`containerize`
:   Containerize an environment.

## Administration

`auth`
:   FloxHub authentication commands.

`config`
:   View and set configuration options.

`gc`
:   Garbage collects any data for deleted environments.

# ENVIRONMENT VARIABLES

`$FLOX_DISABLE_METRICS`
:   Set to `true` to turn off telemetry.
    Telemetry is the usage events and error reports that Flox sends to Flox and to Sentry (`sentry.io`).
    Both carry a random device ID, which Flox links to your FloxHub account when you sign in.
    FloxHub logs the requests the CLI sends it with your IP address, and turning telemetry off does not stop those requests.
    Flox extensions can collect and send their own telemetry.
    When telemetry is off, Flox sets `FLOX_DISABLE_METRICS=true` for the extensions that it runs.

    This variable overrides `disable_metrics` in every config file.
    It accepts only `true` or `false`, in any letter case.
    Any other value, `1` included, makes Flox commands fail with a configuration error.
    `DO_NOT_TRACK=true` overrides `FLOX_DISABLE_METRICS=false`.

    See `disable_metrics` in [`flox-config(1)`](./flox-config.md) for how to turn telemetry off.
    For what Flox collects, see [Flox data collection](https://flox.dev/docs/concepts/data-collection).

`$DO_NOT_TRACK`
:   Set to `true` to turn off telemetry.
    Flox treats every value except an empty value, `0` and `false` as `true`.
    Flox ignores letter case and surrounding whitespace in the value.
    `DO_NOT_TRACK` turns off everything that `disable_metrics = true` turns off.
    It overrides `FLOX_DISABLE_METRICS=false` and `disable_metrics = false` in every config file.
    The install script at `get.flox.dev` does not read `DO_NOT_TRACK`.
    For what Flox collects, see [Flox data collection](https://flox.dev/docs/concepts/data-collection).
    See `disable_metrics` in [`flox-config(1)`](./flox-config.md) for what turning telemetry off stops and what it does not stop.

`$FLOX_MAX_PARALLEL_DOWNLOADS`
:   Variable for controlling parallel downloads when building an environment.
    By default, every package for an environment is downloaded in parallel, but
    on poor connections this can cause packages to download slower and in some
    cases time out. Setting this to a number greater than or equal to 1 will
    limit the number of active downloads to the specified number.

`$EDITOR`, `$VISUAL`
:   Override the default editor used for editing environment manifests and commit messages.

`$SSL_CERT_FILE`, `$NIX_SSL_CERT_FILE`
:   Certificate bundles for TLS. `SSL_CERT_FILE` is the system-wide setting
    that every program honors, and Flox never sets it. `NIX_SSL_CERT_FILE`
    is read by Nix and by Nix-built software (ahead of `SSL_CERT_FILE`); set
    it to give those a bundle of their own, for example when `SSL_CERT_FILE`
    is in a format they cannot read. If neither is set, Flox sets
    `NIX_SSL_CERT_FILE` to the bundle it ships, for Nix software alone, and
    exports it into activated environments. Once an activation has applied
    that default, an `SSL_CERT_FILE` exported later in the shell does not
    reach Nix-built software; set `NIX_SSL_CERT_FILE` as well. For Nix
    itself, an `ssl-cert-file` setting in `nix.conf` outranks both
    variables. Flox does not pass `SSL_CERT_DIR` on to Nix-built software
    either; an environment that needs a directory of certificates can
    export it from `[vars]`.

    See also: [Nix environment variables - `NIX_SSL_CERT_FILE`](https://nixos.org/manual/nix/stable/installation/env-variables.html#nix_ssl_cert_file)

`$LOCALE_ARCHIVE` (Linux), `$PATH_LOCALE` (macOS)
:   Locale data for Nix-built software, which does not find the system's
    own. If unset, Flox sets the variable to the locale data it ships and
    exports it into activated environments. A value you set is left alone.

# SEE ALSO

[`flox-init(1)`](./flox-init.md),
[`flox-envs(1)`](./flox-envs.md),
[`flox-delete(1)`](./flox-delete.md),
[`flox-activate(1)`](./flox-activate.md),
[`flox-develop(1)`](./flox-develop.md),
[`flox-deactivate(1)`](./flox-deactivate.md),
[`flox-run(1)`](./flox-run.md),
[`flox-search(1)`](./flox-search.md),
[`flox-show(1)`](./flox-show.md),
[`flox-install(1)`](./flox-install.md),
[`flox-list(1)`](./flox-list.md),
[`flox-edit(1)`](./flox-edit.md),
[`flox-upgrade(1)`](./flox-upgrade.md),
[`flox-uninstall(1)`](./flox-uninstall.md),
[`flox-build(1)`](./flox-build.md),
[`flox-publish(1)`](./flox-publish.md),
[`flox-push(1)`](./flox-push.md),
[`flox-pull(1)`](./flox-pull.md),
[`flox-containerize(1)`](./flox-containerize.md),
[`flox-auth(1)`](./flox-auth.md),
[`flox-config(1)`](./flox-config.md),
[`flox-gc(1)`](./flox-gc.md),
[`manifest.toml(5)`](./manifest.toml.md)
