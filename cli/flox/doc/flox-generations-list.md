---
title: FLOX-GENERATIONS-LIST
description: "flox generations list shows every generation of a FloxHub environment that you can switch to, and marks the generation that is live right now."
section: 1
header: "Flox User Manuals"
...

# NAME

flox-generations-list - show all environment generations that you can switch to

# SYNOPSIS

```text
flox [<general-options>] generations list
     [-d=<path> | -r=<owner/name>]
     [-u]
     [-t | --json]
     [--no-pager]
```

# DESCRIPTION

Show all environment generations that you can switch to.

For environments pushed to FloxHub, every modification to the environment
creates a new generation of the environment.

`flox generations list` prints all generations of the environment, including
which generation is currently live.

# OPTIONS

`--tree`, `-t`
:   Render generations as a tree

`--json`
:   Render generations as JSON (mutually exclusive with `-t`). **Attention:**
    the output is not guaranteed to be stable.
    The output maps each generation ID to its metadata.
    `live` is `true` for the live generation and `false` for all others,
    so no generation has `live: true` while none is live yet.
    `last_live` is `null` both for the live generation
    and for a generation that was created without being made live
    and has not been live since, so use `live` to tell them apart.

`--no-pager`
:   Explicitly disable paged output

```{.include}
./include/environment-options.md
./include/upstream-option.md
./include/general-options.md
```

# SEE ALSO
[`flox-generations-history(1)`](./flox-generations-history.md),
[`flox-generations-rollback(1)`](./flox-generations-rollback.md),
[`flox-generations-switch(1)`](./flox-generations-switch.md)
