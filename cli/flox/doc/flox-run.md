---
title: FLOX-RUN
description: "flox run runs a command from a Flox Catalog package without creating an environment. Built for one-off invocations, with no setup or cleanup needed."
section: 1
header: "Flox User Manuals"
...

# NAME

flox-run - run a command from a Flox Catalog package

# SYNOPSIS

```text
flox [<general-options>] run
     [--reselect] [<command> [<arguments>]]

flox [<general-options>] run
     [-p <package>]
     -- <command> [<arguments>]
```

# DESCRIPTION

Run a command from a Flox Catalog package without creating an environment.

`flox run` is designed for one-off invocations.
It resolves the requested package from the Flox Catalog,
downloads its store paths,
and executes the command directly —
no `flox init`, `flox install`, or environment cleanup needed.

## Specifying the Package

When `-p`/`--package` is omitted,
`flox run` looks up the command name in the Flox Catalog
and resolves the package automatically:

```bash
$ flox run grep "pattern" file.txt
```

To name the package explicitly, use `-p`:

```bash
$ flox run -p gnugrep -- grep "pattern" file.txt
```

The package name is a plain Flox Catalog attribute path
(e.g. `curl`, `python3Packages.requests`).

## Disambiguation

When several packages provide the same command,
`flox run` prompts for a selection (up to 10 candidates are listed).
The selection is stored as a saved preference,
so later runs of the same command resolve silently.
Only a selection made at the prompt is saved;
silent resolutions and `-p` overrides never write a preference.
Use `--reselect <command>` to forget the saved preference and choose again.

Without a terminal, `flox run` never prompts:
it prints the candidate list to stderr and exits,
suggesting `--package` to specify the package.

## Flags Before and After the Command

`flox run` uses POSIX stop-at-first-positional parsing:
flags before `--` belong to `flox run`;
everything after `--` is passed to the command verbatim.

Always use `--` to separate the flox flags from the command:

```bash
flox run -p curl -- curl http://example.com
```

Without `--`, flags that look like options could be claimed by the
wrong side of the boundary — for example, `flox run -p curl curl
-sL http://example.com` passes `-sL` to `curl`, but in
`flox run curl -p curl -- curl ...` the `-p` is consumed by `curl`,
leaving flox without a package of its own.

**`--version` caveat:**
Flox intercepts `--version` from the full argument list before parsing.
Always use `--` so `--version` reaches the command:

```bash
$ flox run -p hello -- hello --version   # ✅ shows hello's version
$ flox run -p hello hello --version      # ❌ shows flox's version instead
```

## Command Lookup

`flox run` looks up the command strictly inside the resolved package's
output directories: `bin/` first, then `sbin/`
(`bin/` wins if both contain the command).
The file must be a regular file with an executable bit set.

There is no fallback to the caller's `PATH`.
If the command is not found in the package,
`flox run` exits with an error.

## Exec Semantics

`flox run` replaces the flox process with the invoked command via `exec`.
The caller's PID becomes the command,
signals go directly to it,
and the shell sees the command's exit code.
Stdin, stdout, and stderr are inherited unmodified.

## Caching

Downloaded store paths are registered as GC roots under
`$FLOX_CACHE_DIR/run-gc-roots/`.
Repeated invocations of the same package skip the download step.

```{.include}
./include/catalog-auth.md
```

# OPTIONS

## Run Options

`-p <package>`, `--package <package>`
:   The Flox Catalog package that provides the command.
    Optional: when omitted, the package is resolved from the command
    name (see "Specifying the Package").
    Accepts plain package names (e.g. `curl`, `ripgrep`) and custom
    catalog packages (e.g. `mycatalog/vim`).
    Append `@<version>` to pin a version, for example
    `curl@8.4.0` or `curl@^8`.
    The constraint forms are the same as for `flox install`; see
    [`flox-install(1)`](./flox-install.md).
    Output selectors (`^`) are not supported in this release.

`--reselect`
:   Forget the saved package preference for `<command>`, resolve it again
    (prompting when multiple packages provide it), and run it with any
    `<arguments>`.
    Cannot be combined with `--package`, which bypasses the prompt.
    Clearing a command that has no saved preference is not an error.

`-- <command> [<arguments>]`
:   The command to run and any arguments to pass to it.
    Use `--` to separate flox flags from the command and its arguments.

```{.include}
./include/general-options.md
```

# EXAMPLES

Run a command:

```bash
$ flox run -p cowsay -- cowsay "Hello, Flox!"
```

Run a command whose name differs from the package name:

```bash
$ flox run -p binutils -- readelf -a /bin/ls
```

Pass option-style arguments to the command:

```bash
$ flox run -p curl -- curl -sL http://example.com
```

Pipe input to a command:

```bash
$ echo '{"name":"Flox"}' | flox run -p jq -- jq '.name'
```

Show the command's own help or version:

```bash
$ flox run -p hello -- hello --help
$ flox run -p hello -- hello --version
```

Run a specific version of a package:

```bash
$ flox run -p curl@8.4.0 -- curl --version
```

# LIMITATIONS

The following features are not yet supported and will be available
in a future release:

- Output selectors: `flox run -p foo^dev …`

## Binary cache requirement

`flox run` fetches packages by store path using substitution only.
It does not evaluate Nix expressions or build packages from source
unless the binary cache does not have the package.
A package must have a pre-built binary available in the Nix binary
cache, or be buildable from source.

Packages that require building from source — including those with
unfree licenses that are not pre-cached — cannot be substituted
directly. `flox run` will build such packages from source automatically,
displaying a progress indicator while the build runs.
Press Ctrl-C to cancel if you do not want to wait.
Built packages are stored in a temporary GC root that is removed when
the command exits.
Use `flox install` to add a package to a persistent environment instead.

# SEE ALSO

[`flox-activate(1)`](./flox-activate.md),
[`flox-install(1)`](./flox-install.md),
[`flox-search(1)`](./flox-search.md)
