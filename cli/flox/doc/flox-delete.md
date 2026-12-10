---
title: FLOX-DELETE
description: "flox delete removes a Flox environment and all of its data, in the current directory or another one, and asks you to confirm unless you pass -f."
section: 1
header: "Flox User Manuals"
...


# NAME

flox-delete - delete an environment

# SYNOPSIS

```text
flox [<general options>] delete
     [-f]
     [-d=<path>]
```

# DESCRIPTION

Deletes all data pertaining to an environment.
By default, only the environment in the current directory is deleted,
but environments in other directories may be deleted via the `-d` flag.

By default, you will be prompted for a confirmation before deleting the
environment.
The `-f` flag skips the confirmation dialog and is required for non-interactive
use.

# OPTIONS

## Delete Options

`-f`, `--force`
:   Delete the environment without confirmation.

<!-- Copied from ./include/environment-options.md
     `flox delete` does not currently handle remote environments
     Replace with an include once support is added.
 -->
## Environment Options

If no environment is specified for an environment command,
the environment in the current directory
or the active environment that was last activated is used.

`-d`, `--dir`
:   Path containing a .flox/ directory.

```{.include}
./include/general-options.md
```

# SEE ALSO
[`flox-init(1)`](./flox-init.md),
[`flox-push(1)`](./flox-push.md),
[`flox-pull(1)`](./flox-pull.md)
