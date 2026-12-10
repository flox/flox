---
title: FLOX-GENERATIONS-HISTORY
description: "flox generations history shows the change log of a FloxHub environment: every change made to it and which generation was live at each point in time."
section: 1
header: "Flox User Manuals"
...

# NAME

flox-generations-history - Show the change log for the current environment

# SYNOPSIS

```text
flox [<general-options>] generations history
     [-d=<path> | -r=<owner/name>]
     [-u]
     [--json]
     [--no-pager]
```

# DESCRIPTION

Show the change log for the current environment.

For environments pushed to FloxHub, every modification to the environment
creates a new generation of the environment.
It's also possible to change the current generation by using
`flox generations switch` or `flox generations rollback`.

`flox generations history` prints what generation has been the current
generation over time.

# OPTIONS


`--json`
:   Render generations as JSON. **Attention:** the output is not guaranteed to be stable.

`--no-pager`
:   Explicitly disable paged output

```{.include}
./include/environment-options.md
./include/upstream-option.md
./include/general-options.md
```

# SEE ALSO
[`flox-generations-list(1)`](./flox-generations-list.md),
[`flox-generations-rollback(1)`](./flox-generations-rollback.md),
[`flox-generations-switch(1)`](./flox-generations-switch.md)
