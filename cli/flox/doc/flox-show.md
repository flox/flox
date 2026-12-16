---
title: FLOX-SHOW
description: "flox show displays the details of one Flox Catalog package: its description, its outputs and which are installed by default, and every version available."
section: 1
header: "Flox User Manuals"
...


# NAME

flox-show - show detailed information about a single package

# SYNOPSIS

```text
flox [<general-options>] show [--all] [--json] <pkg-path>
```

# DESCRIPTION

Show detailed information about a single package.

`flox show` queries the Flox Catalog and does not require a FloxHub account.

The default output includes the package description,
the catalog, the latest version, its builds, a link to the package's page on FloxHub,
the license, available outputs (with defaults marked by `*`),
and available versions.

The `Builds:` block lists the builds of the latest version,
one line per build coordinate, with the systems built at that coordinate.
A coordinate has the form `<source>.<catalog-inputs>.<base>`:
the revision count of the package's source,
the index of the catalog inputs it was built against,
and the revision count of the base catalog it was built against.
Builds sourced from the base catalog show only the base revision count.
Lines are ordered newest first.

With `--all`, each version also lists the stabilities that have it,
strictest first.
To install a version, its pkg-group must use one of those stabilities.

```{.include}
./include/package-names.md
```

# OPTIONS

```{.include}
./include/general-options.md
```

## Show Options

`--all`
:   Show additional metadata about each version, including stabilities that provide each version.
    Ignored with `--json`.

`--json`
:   Display available versions as a JSON array with all available metadata about each version.
    Each entry carries its `build_coordinate`
    (`src_rev_count`, `catalog_inputs_index`, `base_rev_count`)
    and `source_is_base_catalog`.

`<pkg-path>`
:   Package name to show details for.

# EXAMPLES

Display detailed information about the `ripgrep` package:

```console
$ flox show ripgrep
ripgrep - Utility that combines the usability of The Silver Searcher with the raw speed of grep
Catalog: nixpkgs
Latest:  ripgrep@14.1.0
Builds:  656713  aarch64-darwin, aarch64-linux, x86_64-darwin, x86_64-linux
FloxHub: https://hub.flox.dev/packages/base/ripgrep
License: [ Unlicense, MIT ]
Outputs: out* (* installed by default)

Other versions:
    ripgrep@14.1.0
```

# SEE ALSO
[`flox-search(1)`](./flox-search.md),
[`flox-install(1)`](./flox-install.md)
