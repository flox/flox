---
title: FLOX-INCLUDE-LIST
description: "flox include list shows the environments included in a Flox environment, along with their names, types, and sources."
section: 1
header: "Flox User Manuals"
...

# NAME

flox-include-list - list environments included in an environment

# SYNOPSIS

```text
flox [<general-options>] include list
     [-d=<path> | -r=<owner/name>]
     [--json]
```

# DESCRIPTION

List the environments included in the composing environment.

Environments are displayed in merge priority order, from lowest to highest
priority. Each entry shows the name used to reference the included environment
(such as when running `flox include upgrade`), whether it is a local or remote
include, and its source directory or FloxHub reference.

If the environment is not yet locked or has unlocked manifest changes, the
declared includes are read from `manifest.toml` and marked as `unlocked`.

# OPTIONS

`--json`
:   Format the output as JSON.

```{.include}
./include/environment-options.md
./include/general-options.md
```

# EXAMPLES

List included environments in the current environment:
```console
$ flox include list
NAME      TYPE    SOURCE
base      local   ../base
team-env  remote  acme/team-env
```

List included environments as JSON:
```console
$ flox include list --json
[
  {
    "name": "base",
    "type": "local",
    "source": "../base",
    "locked": true
  },
  {
    "name": "team-env",
    "type": "remote",
    "source": "acme/team-env",
    "locked": true
  }
]
```

# SEE ALSO
[`flox-include-upgrade(1)`](./flox-include-upgrade.md),
[`manifest.toml(5)`](./manifest.toml.md)
