---
title: FLOX-SERVICES-STOP
description: "flox services stop stops some or all running services in a Flox environment, and warns you about any service that is not running or fails to stop."
section: 1
header: "Flox User Manuals"
...

# NAME

flox-services-stop - stop running services

# SYNOPSIS

```text
flox [<general-options>] services stop
     [-d=<path> | -r=<owner/name>]
     [<name>] ...
```

# DESCRIPTION

Stops the specified running services.

If no services are specified, then all services will be stopped.
If any of the specified services are not currently running, a warning will be
displayed and the remaining services will be stopped.

If any of the specified services do not exist, an error will be returned
and no services will be stopped. If an error is encountered while stopping
one of the specified services, the remaining services will still be stopped,
but a warning will be displayed for the services that failed to stop, and a
non-zero exit code will be returned.

# OPTIONS

`<name>`
: The name(s) of the services to stop.

```{.include}
./include/environment-options.md
./include/general-options.md
```

# EXAMPLES

Stop a running service named 'server':

```bash
flox services stop server
```

Stop all running services:

```bash
flox services stop
```

Attempt to stop a service that doesn't exist:

```console
$ flox services stop myservice doesnt_exist
✘ ERROR: Service 'doesnt_exist' not found.
```

Attempt to stop a service that isn't running:

```console
$ flox services stop running not_running
⚠️  Service 'not_running' is not running
✔ Service 'running' stopped
```

# SEE ALSO

[`flox-activate(1)`](./flox-activate.md)
