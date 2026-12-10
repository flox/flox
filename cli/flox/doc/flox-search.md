---
title: FLOX-SEARCH
description: "flox search searches the Flox Catalog for packages by name and description, with options to return the full result set or structured JSON output."
section: 1
header: "Flox User Manuals"
...


# NAME

flox-search - search for packages

# SYNOPSIS

```text
flox [<general options>] search
     [--json]
     [-a]
     <search-term>
```

# DESCRIPTION

Search for available packages.

`flox search` queries the Flox Catalog and does not require a FloxHub account.

A limited number of search results are reported by default for brevity.
The full result set can be returned via the `-a` flag.

Only the package name and description are shown by default.
Structured search results can be returned via the `--json` flag.
More specific information for a single package is available via the
[`flox-show(1)`](./flox-show.md) command.

```{.include}
./include/package-names.md
```

## Fuzzy search
`flox search` uses a fuzzy search mechanism that tries to match either some
portion of the pkg-path or description.

# OPTIONS

## Search Options

`<search-term>`
:   The package name to search for.

`--json`
:   Display the search results in JSON format.

`-a`, `--all`
:   Display all search results (default: at most 10).

```{.include}
./include/general-options.md
```

# SEE ALSO
[`flox-show(1)`](./flox-show.md)
