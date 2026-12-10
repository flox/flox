---
title: FLOX-BUILD-CLEAN
description: "flox build clean removes the build artifacts for one package, or for every package along with build temporary data, from a Flox environment."
section: 1
header: "Flox User Manuals"
...

# NAME

flox-build-clean - Clean the build directory

# SYNOPSIS

```text
flox [<general-options>] build clean
     [-d=<path>]
     [<package>]...
```

# DESCRIPTION

Remove the build artifacts for `<package>` from the environment in `<path>`.
Without `<package>` specified clean up all packages and build-related temporary
data.


# OPTIONS

`<package>`
:   The package(s) to clean.
    Possible values are all keys under the `build` attribute
    in the environment's `manifest.toml`.
    If omitted, will clean all build related data.


```{.include}
./include/dir-environment-options.md
./include/general-options.md
```

# SEE ALSO

[`flox-build(1)`](./flox-build.md)
[`manifest.toml(5)`](./manifest.toml.md)
