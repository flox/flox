---
title: FLOX-UNINSTALL
description: "flox uninstall removes packages from a Flox environment. Removal is transactional, so if any requested package is not installed, nothing is removed."
section: 1
header: "Flox User Manuals"
...


# NAME

flox-uninstall - remove packages from an environment

# SYNOPSIS

```text
flox [<general options>] (uninstall|rm) [--local]
     [-d=<path> | -r=<owner/name>]
     <packages>
```

# DESCRIPTION

Uninstall packages from an environment.

Just like package installation, package uninstallation is transactional.
See [`flox-install(1)`](./flox-install.md) for more details on transactions.
Requesting to uninstall multiple packages where at least one of them was not
previously installed will cause the transaction to fail
and no packages will be uninstalled.

Uninstalling the last package of a pkg-group also removes its
`pkg-groups.<NAME>` settings, unless the pkg-group is `toplevel`
or still has packages from an included environment.

# OPTIONS

`--local`
:   With `-r`, skip automatic pull and push for this command.
    To publish local changes later, run `flox push -r <owner>/<name>`.

## Remove Options

`<packages>`
:   The install IDs or package paths of the packages to remove.
    If the manifest contains both an install ID and a package
    with matching package path, the install ID takes precedence.
    If the same package path is installed under different install IDs,
    an error is returned.
    A package path can optionally contain the original version constraint.


```{.include}
./include/environment-options.md
./include/general-options.md
```

# SEE ALSO
[`flox-install(1)`](./flox-install.md)
