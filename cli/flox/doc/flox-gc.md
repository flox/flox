---
title: FLOX-GC
description: "flox gc garbage collects data left behind by deleted Flox environments and runs garbage collection on the Nix store to free up disk space."
section: 1
header: "Flox User Manuals"
...

# NAME

flox-gc - Garbage collection

# SYNOPSIS

```text
flox [<general options>] gc
```

# DESCRIPTION

Garbage collects any data for deleted environments.

This both deletes data managed by Flox and runs garbage collection on the Nix store.

# OPTIONS

```{.include}
./include/general-options.md
```

# SEE ALSO
[`flox-envs(1)`](./flox-envs.md)
