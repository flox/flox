#! /usr/bin/env bats
# -*- mode: bats; -*-
# ============================================================================ #
#
# Tests for service management
#
# bats file_tags=services
#
# ---------------------------------------------------------------------------- #

load test_support.bash

# ---------------------------------------------------------------------------- #

# Helpers for project based tests

project_setup() {
  export PROJECT_DIR="${BATS_TEST_TMPDIR?}/test"
  export PROJECT_NAME="${PROJECT_DIR##*/}"
  rm -rf "$PROJECT_DIR"
  mkdir -p "$PROJECT_DIR"
  pushd "$PROJECT_DIR" >/dev/null || return
}

project_teardown() {
  popd >/dev/null || return
  rm -rf "${PROJECT_DIR?}"
  unset PROJECT_DIR
}

# ---------------------------------------------------------------------------- #

# How long the polls below wait before giving up.
#
# They return as soon as the content appears, so this only bounds how long a
# genuine failure takes to report. The bound has to hold on a healthy machine
# carrying the suite's own `--jobs 4` load, not just an idle one: the
# executive's cleanup (event delivery, `process-compose down`, removing the
# activation state) takes ~0.5s idle, but 1s expired on darwin runners whose
# median test was 574ms — the fastest machines in the failing set, not slow
# ones — pushing a 1.4s test to 5.7s.
#
# 10s matches `wait_for_activations`, which is what observed cleanup completing
# on those same runs. Keeping the two equal means a cleanup that really is
# stuck fails here, with the file's contents, rather than surviving this poll
# and failing in teardown with a less useful message.
#
# Exported because "services stop after auto-activated environment is
# deactivated" runs the poll inside a `bash -c`.
export WAIT_FOR_FILE_CONTENT_TIMEOUT="10s"

# Wait, with a poll and timeout, for a file to match some contents.
#
# This can be used to prevent race conditions where we expect something to
# happen _at least_ N times.
wait_for_file_content() {
  file="${1?}"
  expected="${2?}"

  run timeout "$WAIT_FOR_FILE_CONTENT_TIMEOUT" bash -c "
    while [ \"\$(cat \"$file\")\" != \"$expected\" ]; do
      sleep 0.1s
    done
  "
  assert_success
}

# Wait, with a poll and timeout, for partial contents to appear in a file
wait_for_partial_file_content() {
  file="${1?}"
  expected="${2?}"

  if timeout "$WAIT_FOR_FILE_CONTENT_TIMEOUT" bash -c "
    while ! grep -q \"$expected\" \"$file\"; do
      sleep 0.1s
    done
  "; then
    return 0
  fi

  # Without this the caller only sees status 124 and has to guess how far the
  # file got.
  {
    echo "wait_for_partial_file_content: '$expected' did not appear in $file within $WAIT_FOR_FILE_CONTENT_TIMEOUT"
    echo "contents of $file:"
    cat "$file"
  } >&2
  return 1
}

setup() {
  common_test_setup
  setup_isolated_flox
  project_setup

  export _FLOX_USE_CATALOG_MOCK="$GENERATED_DATA/empty.yaml"

  # Starting services waits this long for process-compose to create its socket.
  # The 2s default is a reasonable thing to make a user wait but is not enough
  # for a healthy CI runner that is also running the rest of the suite, where it
  # surfaced as "Failed to start services: process-compose socket not ready"
  # (CLI-73). Tests that assert on the timeout itself override this.
  export _FLOX_SERVICES_ACTIVATE_TIMEOUT=10
}

teardown() {
  reap_pinned_manager
  reap_stale_orphans
  cat_teardown_fifo
  # Wait for executives before project teardown, otherwise some tests will hang
  # forever.
  #
  # I'm guessing this is because the executive and process-compose have logfiles
  # in the project directory,
  # so maybe one of them tries to log something and hangs.
  # ps output is showing a process-compose down hanging forever,
  # so that's a likely culprit.
  # See https://github.com/flox/flox/actions/runs/10820753745/job/30021432134#step:9:26
  # I'd check the logs to confirm what's happening...
  # ...if only the reproducer wasn't to delete the logs.
  #
  # When running in parallel `wait_for_activations`
  # may wait for executive processes of unrelated tests.
  # It tries to avoid non-test processes by looking for the data dir argument,
  # passed to the executive process.
  # Within the `services` tests, we call `setup_isolated_flox` during `setup()`,
  # which sets the data dir to a unique value for every test,
  # thus avoiding waiting for unrelated executive processes.
  wait_for_activations "$PROJECT_DIR" || return 1
  project_teardown
  common_test_teardown
}

setup_sleeping_services() {
  run "$FLOX_BIN" init
  assert_success
  run "$FLOX_BIN" edit -f "${TESTS_DIR}/services/sleeping_services.toml"
  assert_success
}

# Bring an activation with services up, then SIGKILL its `process-compose` so
# it cannot clean up. Leaves the socket on disk and the services still running,
# reparented away from the manager — the state reported in flox/flox#3950.
#
# Sets SOCKET and STALE_ORPHANS. Callers must reap STALE_ORPHANS.
stage_stale_socket() {
  ps_manager() {
    ps -ax -o pid=,command= | grep -F "$1" | grep -F "process-compose" | grep -v grep | awk '{print $1}' | head -1
  }
  ps_children() { ps -ax -o pid=,ppid= | awk -v p="$1" '$2 == p { print $1 }'; }

  mkfifo activate_started_fifo
  TEARDOWN_FIFO="$PROJECT_DIR/finished"
  mkfifo "$TEARDOWN_FIFO"
  "$FLOX_BIN" activate -s -- bash -c "echo > activate_started_fifo && echo > $TEARDOWN_FIFO" 3>&- &
  cat activate_started_fifo
  "${TESTS_DIR}"/services/wait_for_service_status.sh one:Running

  SOCKET="$("$FLOX_BIN" services-socket)"
  [ -S "$SOCKET" ]
  local pc_pid
  pc_pid="$(ps_manager "$SOCKET")"
  [ -n "$pc_pid" ]
  STALE_ORPHANS="$(ps_children "$pc_pid" | tr '\n' ' ')"

  kill -9 "$pc_pid"
  for _ in $(seq 1 100); do
    kill -0 "$pc_pid" 2>/dev/null || break
    sleep 0.1
  done
  [ -S "$SOCKET" ]
}

# Reap the manager the upstream-pin test staged, and its services. In
# `teardown` because an assertion failure aborts the test body first.
reap_pinned_manager() {
  if [ -n "${PIN_MANAGER:-}" ]; then
    # shellcheck disable=SC2086
    kill -9 $(ps -ax -o pid=,ppid= | awk -v p="$PIN_MANAGER" '$2 == p { print $1 }') 2>/dev/null || true
    kill -9 "$PIN_MANAGER" 2>/dev/null || true
    PIN_MANAGER=""
  fi
  if [ -n "${PIN_DIR:-}" ]; then
    rm -rf "$PIN_DIR"
    PIN_DIR=""
  fi
}

# Reap what `stage_stale_socket` orphaned. Called from `teardown` so that a
# failed assertion cannot leak `sleep infinity` for the rest of the run.
reap_stale_orphans() {
  # shellcheck disable=SC2086
  if [ -n "${STALE_ORPHANS:-}" ] && [ -n "${STALE_ORPHANS// /}" ]; then
    kill -9 $STALE_ORPHANS 2>/dev/null || true
  fi
  STALE_ORPHANS=""
}

setup_logging_services() {
  run "$FLOX_BIN" init
  assert_success
  run "$FLOX_BIN" edit -f "${TESTS_DIR}/services/logging_services.toml"
  assert_success
}

setup_start_counter_services() {
  run "$FLOX_BIN" init
  assert_success
  run "$FLOX_BIN" edit -f "${TESTS_DIR}/services/start_counter_services.toml"
  assert_success
}

setup_depends_on_services() {
  run "$FLOX_BIN" init
  assert_success
  run "$FLOX_BIN" edit -f "${TESTS_DIR}/services/depends_on_services.toml"
  assert_success
}

setup_shutdown_signal_services() {
  run "$FLOX_BIN" init
  assert_success
  run "$FLOX_BIN" edit -f "${TESTS_DIR}/services/shutdown_signal_services.toml"
  assert_success
}

# ---------------------------------------------------------------------------- #
#
# NOTE: The following functionality is tested elsewhere:
#
#   - logs: providers/services.rs
#   - status: providers/services.rs
#
# ---------------------------------------------------------------------------- #

@test "can call process-compose" {
  run "$PROCESS_COMPOSE_BIN" version
  assert_success
  assert_output --partial "v1.122.0"
}

@test "process-compose can run generated config file" {
  "$FLOX_BIN" init
  run "$FLOX_BIN" edit -f "${TESTS_DIR}/services/touch_file.toml"
  assert_success
  run "$FLOX_BIN" activate --start-services -- bash <(cat <<'EOF'
    "${TESTS_DIR}"/services/wait_for_service_status.sh touch_file:Completed
EOF
)
  assert_success
  [ -e hello.txt ]
}

# Services run under the executive, which initializes Sentry itself: with
# metrics on and a DSN set, the TLS client it builds writes SSL_CERT_FILE and
# SSL_CERT_DIR into the executive on Linux. The executive records both before
# that and hands the record to process-compose, so a service sees them as the
# user left them, absent here. The metrics endpoints are pointed at an
# unroutable address as hook.bats does. Discriminates on Linux only.
# bats test_tags=services:tls-env
@test "service does not inherit probed SSL_CERT_FILE or SSL_CERT_DIR" {
  "$FLOX_BIN" init
  run "$FLOX_BIN" edit -f "${TESTS_DIR}/services/tls_env.toml"
  assert_success
  run env -u NIX_SSL_CERT_FILE -u SSL_CERT_FILE -u SSL_CERT_DIR FLOX_DISABLE_METRICS=false FLOX_SENTRY_DSN=https://public@sentry.invalid/1 _FLOX_METRICS_URL_OVERRIDE=https://192.0.2.1/legacy _FLOX_METRICS_URL_V2_OVERRIDE=https://192.0.2.1/v2 "$FLOX_BIN" activate --start-services -- bash <(cat <<'EOF'
    "${TESTS_DIR}"/services/wait_for_service_status.sh tls_env:Completed
EOF
)
  assert_success
  run cat tls_env.txt
  assert_success
  refute_line --regexp '^SSL_CERT_(FILE|DIR)='
}

# The unit tests cover the config Flox writes. These cover what
# `process-compose` does with it, which is the half that would go unnoticed if
# we picked a key or a condition string it doesn't honour.

# bats test_tags=services:depends-on
@test "process-compose honours generated depends-on" {
  setup_depends_on_services

  run "$FLOX_BIN" activate --start-services -- bash <(cat <<'EOF'
    set -euo pipefail
    "${TESTS_DIR}"/services/wait_for_service_status.sh producer:Running
    # `producer` has not completed, so `consumer` must not have been started.
    "$FLOX_BIN" services status
    [ ! -e consumer.txt ]

    # Let `producer` exit successfully, which releases `consumer`.
    touch open-gate
    "${TESTS_DIR}"/services/wait_for_service_status.sh producer:Completed consumer:Running
    [ -e consumer.txt ]
EOF
)
  assert_success
  # A service still waiting on a dependency is reported as `Disabled`, with no
  # PID assigned, rather than being launched and held.
  assert_output --regexp "consumer +Disabled \(0\) +\[0\]"
}

# bats test_tags=services:depends-on
@test "starting a single service skips its dependencies" {
  setup_depends_on_services

  # `flox services start <name>` starts only the named service: a dependency
  # that was never requested is not started, and its condition is treated as
  # satisfied. This documents that behaviour as much as it asserts it.
  run "$FLOX_BIN" activate -- bash <(cat <<'EOF'
    set -euo pipefail
    "$FLOX_BIN" services start consumer
    "${TESTS_DIR}"/services/wait_for_service_status.sh consumer:Running producer:Disabled
    [ -e consumer.txt ]
EOF
)
  assert_success
}

# bats test_tags=services:shutdown
@test "process-compose honours generated shutdown signal" {
  # process-compose v1.94.0 on darwin never leaves `Terminating` for a process
  # that catches the shutdown signal and exits on its own: the trap fires and
  # the process exits, but the stop errors with "no such process" after the
  # timeout and the state machine wedges. A process that dies *from* the signal
  # stops cleanly, so this is specific to the catch-and-exit shape this test
  # needs in order to observe which signal was delivered. Verified against the
  # bundled binary directly, outside Flox. Linux CI carries this test.
  if [[ "$NIX_SYSTEM" == *"-darwin" ]]; then
    skip "process-compose wedges on trap-and-exit signal shutdown on darwin"
  fi
  setup_shutdown_signal_services

  run "$FLOX_BIN" activate --start-services -- bash <(cat <<'EOF'
    set -euo pipefail
    "${TESTS_DIR}"/services/wait_for_service_status.sh trapper:Running
    "$FLOX_BIN" services stop trapper
    "${TESTS_DIR}"/services/wait_for_service_status.sh trapper:Completed
    cat trapper-signal.txt
EOF
)
  assert_success
  # The manifest asks for signal 2, so the SIGTERM trap must not be the one
  # that fired.
  assert_output --partial "SIGINT"
  refute_output --partial "SIGTERM"
}

@test "can start redis-server and access it using redis-cli" {
  skip_x86_64_darwin_replay

  run "$FLOX_BIN" init
  assert_success

  _FLOX_USE_CATALOG_MOCK="$GENERATED_DATA/resolve/redis.yaml" \
    run "$FLOX_BIN" edit -f "${TESTS_DIR}/services/redis.toml"
  assert_success

  run "$FLOX_BIN" activate --start-services -- bash <(cat <<'EOF'
    timeout 6s bash -c '
      while ! redis-cli -t 1 -p "${REDIS_PORT}" ping; do
        sleep 0.1
      done
    '
EOF
)
  assert_success
  assert_output --partial "PONG"
}

@test "services aren't started unless requested" {
  setup_sleeping_services

  # NB: No --start-services
  run "$FLOX_BIN" activate -- bash <(cat <<'EOF'
    echo "FLOX_ACTIVATE_START_SERVICES=${FLOX_ACTIVATE_START_SERVICES}"
    "$FLOX_BIN" services status
EOF
)
  assert_success
  assert_line "FLOX_ACTIVATE_START_SERVICES=false"
  assert_output --regexp "one +Stopped"
  assert_output --regexp "two +Stopped"
}

@test "help for the command is displayed with no args" {

    RUST_LOG=debug run "$FLOX_BIN" services
    assert_success
    assert_output --partial "Manage services in an environment"
}

@test "all imperative commands error when no services are defined" {
  run "$FLOX_BIN" init

  commands=("logs" "restart" "start" "status" "stop")
  for command in "${commands[@]}"; do
    echo "Testing: flox services $command"
    # NB: No --start-services.
    run "$FLOX_BIN" activate -- "$FLOX_BIN" services "$command"
    assert_failure
    assert_line "✘ ERROR: Environment does not have any services defined."
  done
}

@test "all imperative commands error when no services are defined for the current system" {
  run "$FLOX_BIN" init

  MANIFEST_CONTENTS="$(cat << "EOF"
    version = 1

    [services]
    one.command = "sleep infinity"
    one.systems = ["dummy-system"]
EOF
  )"

  echo "$MANIFEST_CONTENTS" | "$FLOX_BIN" edit -f -


  commands=("logs" "restart" "start" "status" "stop")
  for command in "${commands[@]}"; do
    echo "Testing: flox services $command"
    # NB: No --start-services.
    run "$FLOX_BIN" activate -- "$FLOX_BIN" services "$command"
    assert_failure
    assert_line "✘ ERROR: Environment does not have any services defined for '$NIX_SYSTEM'."
  done
}

# ---------------------------------------------------------------------------- #

# bats test_tags=services:manifest-changes
@test "install: warns about restarting services" {
  skip_x86_64_darwin_replay
  setup_sleeping_services
  export _FLOX_USE_CATALOG_MOCK="$GENERATED_DATA/resolve/hello.yaml"

  run "$FLOX_BIN" activate --start-services -- bash <(cat <<'EOF'
    "$FLOX_BIN" install hello
EOF
)
  assert_success
  assert_line "! Your manifest has changes that may require running 'flox services restart'."
}

# bats test_tags=services:manifest-changes
@test "uninstall: warns about restarting services" {
  skip_x86_64_darwin_replay
  setup_sleeping_services
  export _FLOX_USE_CATALOG_MOCK="$GENERATED_DATA/resolve/hello.yaml"
  run "$FLOX_BIN" install hello

  run "$FLOX_BIN" activate --start-services -- bash <(cat <<'EOF'
    "$FLOX_BIN" uninstall hello
EOF
)
  assert_success
  assert_line "! Your manifest has changes that may require running 'flox services restart'."
}

# bats test_tags=services:manifest-changes
@test "upgrade: warns about restarting services" {
  skip_x86_64_darwin_replay
  setup_sleeping_services
  _FLOX_USE_CATALOG_MOCK="$GENERATED_DATA/resolve/old_hello.yaml" \
    run "$FLOX_BIN" install hello

  run "$FLOX_BIN" activate --start-services -- bash <(cat <<'EOF'
    _FLOX_USE_CATALOG_MOCK="$GENERATED_DATA/resolve/hello.yaml" \
      "$FLOX_BIN" upgrade
EOF
)
  assert_success
  assert_line "! Your manifest has changes that may require running 'flox services restart'."
}

# bats test_tags=services:manifest-changes
@test "edit: warns about restarting services" {
  setup_sleeping_services
  cat > manifest.toml << EOF
version = 1
EOF

  run "$FLOX_BIN" activate --start-services -- bash <(cat <<'EOF'
    "$FLOX_BIN" edit -f manifest.toml
EOF
)
  assert_success
  assert_line "! Your manifest has changes that may require running 'flox services restart'."
}

# bats test_tags=services:manifest-changes
@test "pull: warns about restarting services" {
  skip_x86_64_darwin_replay
  export OWNER="owner"

  setup_isolated_flox
  setup_sleeping_services
  floxhub_setup "$OWNER"

  run "$FLOX_BIN" push --owner "$OWNER"
  assert_success

  _FLOX_USE_CATALOG_MOCK="$GENERATED_DATA/resolve/hello.yaml" \
   "$FLOX_BIN" install hello --reference "$OWNER/$PROJECT_NAME"

  "$FLOX_BIN" push --reference "$OWNER/$PROJECT_NAME"

  run "$FLOX_BIN" activate --start-services -- bash <(cat <<'EOF'
    "$FLOX_BIN" pull
EOF
)
  assert_success
  assert_line "! Your manifest has changes that may require running 'flox services restart'."
}

# ---------------------------------------------------------------------------- #

# bats test_tags=services:restart
@test "restart: errors before restarting if any service doesn't exist" {
  setup_start_counter_services

  run "$FLOX_BIN" activate --start-services -- bash <(cat <<'EOF'
    "$FLOX_BIN" services restart one two invalid
EOF
)
  assert_failure
  assert_output --partial "✘ ERROR: Service 'invalid' does not exist."

  # This doesn't guarantee that the services haven't been restarted _after_
  # we've read the counter files. So an intermittent failure could indicate that
  # our error handling is wrong or that the behaviour of `process-compose` has
  # changed.
  wait_for_file_content start_counter.one 1
  wait_for_file_content start_counter.two 1
  wait_for_file_content start_counter.sleeping 1
}

# bats test_tags=services:restart
@test "restart: errors when used outside an activation" {
  setup_start_counter_services

  run "$FLOX_BIN" services restart one
  assert_failure
  assert_line "✘ ERROR: Cannot restart services for an environment that is not activated."
}

# bats test_tags=services:restart
@test "restart: restarts a single service" {
  setup_start_counter_services

  run "$FLOX_BIN" activate --start-services -- bash <(cat <<'EOF'
    # Wait for completion so that we indicate "start" instead of "restart"
    "${TESTS_DIR}"/services/wait_for_service_status.sh one:Completed
    "$FLOX_BIN" services restart one
EOF
)
  assert_success
  assert_output --partial "✔ Service 'one' started"

  wait_for_file_content start_counter.one 2
  wait_for_file_content start_counter.two 1
  wait_for_file_content start_counter.sleeping 1
}

# bats test_tags=services:restart
@test "restart: restarts multiple services" {
  setup_start_counter_services

  run "$FLOX_BIN" activate --start-services -- bash <(cat <<'EOF'
    # Wait for completion so that we indicate "start" instead of "restart"
    "${TESTS_DIR}"/services/wait_for_service_status.sh one:Completed two:Completed
    "$FLOX_BIN" services restart one two
EOF
)
  assert_success
  assert_output --partial "✔ Service 'one' started"
  assert_output --partial "✔ Service 'two' started"

  wait_for_file_content start_counter.one 2
  wait_for_file_content start_counter.two 2
  wait_for_file_content start_counter.sleeping 1
}

# bats test_tags=services:restart
@test "restart: restarts all services (incl. running and completed)" {
  setup_start_counter_services

  run "$FLOX_BIN" activate --start-services -- bash <(cat <<'EOF'
    # Wait for completion so that we indicate "start" instead of "restart"
    "${TESTS_DIR}"/services/wait_for_service_status.sh one:Completed two:Completed sleeping:Running
    "$FLOX_BIN" services restart
EOF
)
  assert_success
  assert_output --partial "✔ Service 'one' started"
  assert_output --partial "✔ Service 'two' started"
  assert_output --partial "✔ Service 'sleeping' restarted"

  wait_for_file_content start_counter.one 2
  wait_for_file_content start_counter.two 2
  wait_for_file_content start_counter.sleeping 2
}

# bats test_tags=services:restart
@test "restart: restarts stopped services" {
  setup_start_counter_services

  run "$FLOX_BIN" activate --start-services -- bash <(cat <<'EOF'
    "$FLOX_BIN" services stop sleeping
    "$FLOX_BIN" services restart sleeping
EOF
)
  assert_success
  assert_output --partial "✔ Service 'sleeping' stopped"
  assert_output --partial "✔ Service 'sleeping' started"

  wait_for_file_content start_counter.sleeping 2
}

# bats test_tags=services:restart
@test "restart: starts a specified service when activation hasn't already started services" {
  setup_start_counter_services

  # NB: No --start-services.
  run "$FLOX_BIN" activate -- bash <(cat <<'EOF'
    "$FLOX_BIN" services restart one
EOF
)
  assert_success
  assert_output --partial "✔ Service 'one' started"
  refute_output --partial "Service 'two'"
  refute_output --partial "Service 'sleeping'"

  # Can't reliably assert that the other services didn't start.
  wait_for_file_content start_counter.one 1
}

# bats test_tags=services:restart
@test "restart: status still works when activation (re)starts a single shortlived service" {

  run "$FLOX_BIN" init
  assert_success
  run "$FLOX_BIN" edit -f "${TESTS_DIR}/services/touch_file.toml"
  assert_success

  # NB: No --start-services.
  run "$FLOX_BIN" activate -- bash <(cat <<'EOF'
    "$FLOX_BIN" services restart touch_file
    "$FLOX_BIN" services status
EOF
)
  assert_success
  assert_output --partial "✔ Service 'touch_file' started"
  assert_output --regexp "touch_file +(Running|Completed)"
}

# bats test_tags=services:restart
@test "restart: starts all services when activation hasn't already started services" {
  setup_start_counter_services

  # NB: No --start-services.
  run "$FLOX_BIN" activate -- bash <(cat <<'EOF'
    "$FLOX_BIN" services restart
EOF
)
  assert_success
  assert_output --partial "✔ Service 'one' started"
  assert_output --partial "✔ Service 'two' started"
  assert_output --partial "✔ Service 'sleeping' started"

  wait_for_file_content start_counter.one 1
  wait_for_file_content start_counter.two 1
  wait_for_file_content start_counter.sleeping 1
}

# ---------------------------------------------------------------------------- #

# bats test_tags=services:stop,services:start,services:terminating
@test "start and stop report services that are already terminating" {
  run "$FLOX_BIN" init
  assert_success
  run "$FLOX_BIN" edit -f "${TESTS_DIR}/services/terminating_services.toml"
  assert_success

  run "$FLOX_BIN" activate -- bash <(cat <<'EOF'
    set -euo pipefail
    cleanup() {
      touch release-shutdown
      if [ -n "${stop_pid:-}" ]; then
        wait "$stop_pid"
      fi
    }
    trap cleanup EXIT

    "$FLOX_BIN" services start gated
    "${TESTS_DIR}"/services/wait_for_service_status.sh gated:Running
    # The first stop waits for shutdown, so run it concurrently with the checks.
    "$FLOX_BIN" services stop gated > first-stop.log 2>&1 &
    stop_pid=$!
    "${TESTS_DIR}"/services/wait_for_service_status.sh gated:Terminating

    timeout 10s "$FLOX_BIN" services stop
    start_status=0
    timeout 10s "$FLOX_BIN" services start || start_status=$?
    [ "$start_status" -eq 1 ]
    "${TESTS_DIR}"/services/wait_for_service_status.sh gated:Terminating other:Running
EOF
)
  assert_success
  assert_line "! Service 'gated' is already terminating."
  assert_line "✘ ERROR: Service 'gated' is terminating. Try starting it again after it exits."
  assert_line "✘ ERROR: Failed to start 1 services."
  assert_line "✔ Service 'other' started."
  refute_output --partial "Service 'gated' is not running"
  refute_output --partial "already running"
}

# bats test_tags=services:stop
@test "stop: errors if a service doesn't exist" {
  setup_sleeping_services

  run "$FLOX_BIN" activate --start-services -- bash <(cat <<'EOF'
    "$FLOX_BIN" services stop invalid
EOF
)
  assert_failure
  assert_output --partial "✘ ERROR: Service 'invalid' does not exist."
}

# bats test_tags=services:stop
@test "stop: errors before stopping if any service doesn't exist" {
  setup_sleeping_services

  run "$FLOX_BIN" activate --start-services -- bash <(cat <<'EOF'
    exit_code=0
    "$FLOX_BIN" services stop one two invalid || exit_code=$?
    "$FLOX_BIN" services status
    exit $exit_code
EOF
)
  assert_failure
  assert_output --partial "✘ ERROR: Service 'invalid' does not exist."
  assert_output --regexp "one +Running"
  assert_output --regexp "two +Running"
}

# bats test_tags=services:detect-not-started
@test "services: errors if services are not started" {
  setup_sleeping_services

  commands=("logs" "stop")
  for command in "${commands[@]}"; do
    echo "Testing: flox services $command"

    command="$command" run "$FLOX_BIN" activate -- bash <(cat <<'EOF'
      rm -f "$("$FLOX_BIN" services-socket)"
      "$FLOX_BIN" services "$command" one invalid
EOF
)
    assert_failure
    assert_output --partial "✘ ERROR: Services not started or quit unexpectedly."
  done
}

# bats test_tags=services:permit-stopped-for-start-restart
@test "start, restart: do not require active services" {

  setup_sleeping_services

  commands=("start" "restart")
  for command in "${commands[@]}"; do
    echo "Testing: flox services $command"
    command="$command" run "$FLOX_BIN" activate -- bash <(cat <<EOF

      ! [ -e "\$("$FLOX_BIN" services-socket)" ] || exit 2

      "$FLOX_BIN" services "$command"
EOF
)
    assert_success

    # give the executive a chance to clean up the services before the next iteration
    wait_for_activations "$PROJECT_DIR"
  done
}

# NB: There is a corresponding test in `activate.bats`.
@test "start, restart: handles differences in state.json version" {
  setup_sleeping_services

  # Prevent backtraces from `flox-activations` leaking into output.
  unset RUST_BACKTRACE

  export -f jq_edit
  commands=("start" "restart")
  for command in "${commands[@]}"; do
    echo "Testing: flox services $command"
    command="$command" run "$FLOX_BIN" activate -- bash <(
      cat << 'EOF'
        echo "Started outer activation.."
        echo "$$" > activation_pid

        ACTIVATIONS_DIR=$("$FLOX_BIN" activation-state -d "$FLOX_ENV_PROJECT")
        STATE_PATH="${ACTIVATIONS_DIR}/state.json"

        # Stop the executive before making changes to state.json which will
        # cause it to exit with an error on the next polling loop.
        EXECUTIVE_PID=$(jq --exit-status --raw-output '.executive_pid' "$STATE_PATH")
        kill -9 "$EXECUTIVE_PID"

        # Fake an older version.
        jq_edit "$STATE_PATH" '.version = 0'

        # This should fail because the outer activation is still attached and running.
        echo "Attempting inner activation.."
        "$FLOX_BIN" services "$command"
EOF
    )

    # Capture from the previous activation.
    ACTIVATION_PID=$(cat activation_pid)

    assert_failure
    assert_output "Started outer activation..
Attempting inner activation..
✘ ERROR: This environment has already been activated with an incompatible version of 'flox'.

Exit all activations of the environment and try again.
PIDs of the running activations: ${ACTIVATION_PID}"

    # Verify that a subsequent activation succeeds because the state is ignored
    # and reset when the attached pid and executive are no longer running.
    # This also ensures that wait_for_activations will succeed.
    FLOX_SHELL=bash run "$FLOX_BIN" activate -- true
    assert_success
  done

}

# bats test_tags=services:stop
@test "stop: stops all services" {
  setup_sleeping_services

  run "$FLOX_BIN" activate --start-services -- bash <(cat <<'EOF'
    "$FLOX_BIN" services stop
    "$FLOX_BIN" services status
EOF
)
  assert_success
  assert_output --partial "✔ Service 'one' stopped"
  assert_output --partial "✔ Service 'two' stopped"
  assert_output --regexp "one +Completed"
  assert_output --regexp "two +Completed"
}

# bats test_tags=services:stop
@test "stop: stops a single service" {
  setup_sleeping_services

  run "$FLOX_BIN" activate --start-services -- bash <(cat <<'EOF'
    "$FLOX_BIN" services stop one
    "$FLOX_BIN" services status
EOF
)
  assert_success
  assert_output --partial "✔ Service 'one' stopped"
  assert_output --regexp "one +Completed"
  assert_output --regexp "two +Running"
}

# bats test_tags=services:stop
@test "stop: stops multiple services" {
  setup_sleeping_services

  run "$FLOX_BIN" activate --start-services -- bash <(cat <<'EOF'
    "$FLOX_BIN" services stop one two
    "$FLOX_BIN" services status
EOF
)
  assert_success
  assert_output --partial "✔ Service 'one' stopped"
  assert_output --partial "✔ Service 'two' stopped"
  assert_output --regexp "one +Completed"
  assert_output --regexp "two +Completed"
}

# bats test_tags=services:stop
@test "stop: errors if service is already stopped" {
  setup_sleeping_services

  run "$FLOX_BIN" activate --start-services -- bash <(cat <<'EOF'
    "$FLOX_BIN" services stop one
    "$FLOX_BIN" services status
    "$FLOX_BIN" services stop one
EOF
)
  assert_success
  assert_output --regexp "one +Completed"
  assert_output --partial "! Service 'one' is not running"
}

# ---------------------------------------------------------------------------- #

# bats test_tags=services:logs:tail:exactly-one-service
@test "logs: tail: requires exactly one service" {
  setup_logging_services
  run "$FLOX_BIN" activate --start-services -- bash <(
    cat << 'EOF'
    "$FLOX_BIN" services logs one
EOF
  )
  assert_success
}

# bats test_tags=services:logs:tail:exactly-one-service
@test "logs: tail: requires exactly one service - error on multiple services" {
  setup_logging_services

  # try running with multiple services specified
  run "$FLOX_BIN" activate --start-services -- bash <(
    cat << 'EOF'
    "$FLOX_BIN" services logs one two
EOF
  )
  assert_failure
  assert_line "✘ ERROR: A single service name is required when the --follow flag is not specified"
}

# bats test_tags=services:logs:tail:exactly-one-service
@test "logs: tail: requires exactly one service - error without services" {
  setup_logging_services

  # Try running without services specified
  run "$FLOX_BIN" activate --start-services -- bash <(
    cat << 'EOF'
    "$FLOX_BIN" services logs
EOF
  )
  assert_failure
  assert_line "✘ ERROR: A single service name is required when the --follow flag is not specified"
}

# bats test_tags=services:logs:tail:no-such-service
@test "logs: tail: requires exactly one service - error if service doesn't exist" {
  setup_logging_services

  # Try running with a nonexisting services specified
  run "$FLOX_BIN" activate --start-services -- bash <(
    cat << 'EOF'
    "$FLOX_BIN" services logs doesnotexist
EOF
  )
  assert_failure
  assert_line "✘ ERROR: Service 'doesnotexist' does not exist."
}

# Runs a service that will sleep after printing a few lines of logs.
# Assert that flox is _not_ waiting for the service to finish.
# bats test_tags=services:logs:tail:instant
@test "logs: tail does not wait" {
  setup_logging_services

  run --separate-stderr "$FLOX_BIN" activate --start-services -- bash <(
    cat << 'EOF'

    timeout 1 "$FLOX_BIN" services logs mostly-deterministic
EOF
  )

  assert_success
  assert_output - <<EOF
1
2
3
EOF
}

# ---------------------------------------------------------------------------- #

# NOTE: this test will wait out the sleep in the `mostly-deterministic` service.
# We generally avoid sleeping and exit as quickly as possible!
# This is an exception to explicitly test the blocking behavior of `logs --follow`
# bats test_tags=services:logs:follow:blocks
@test "logs: follow will wait for logs" {
  setup_logging_services

  # We expect flox to block and be killed by `timeout`
  run -124 --separate-stderr "$FLOX_BIN" activate --start-services -- bash <(
    cat << 'EOF'

    # At the time of writing, the `mostly-deterministic` service sleeps for 3 seconds
    # Give flox a 4 second timeout to ensure the service has time to wake and log.
    timeout 4 "$FLOX_BIN" services logs --follow mostly-deterministic
EOF
  )

  assert_output - <<EOF
mostly-deterministic: 1
mostly-deterministic: 2
mostly-deterministic: 3
mostly-deterministic: 4
EOF
}

# bats test_tags=services:logs:follow:combines
@test "logs: follow shows logs for multiple services" {
  setup_logging_services

  mkfifo ./resume-one.pipe
  mkfifo ./resume-mostly-deterministic.pipe

  # We expect flox to block and be killed by `timeout`, which will return a 124 exit code
  run --separate-stderr "$FLOX_BIN" activate --start-services -- bash <(
    cat << 'EOF'

    # ensure some logs are printed for both services then stop the log reader
    # both processes write to the pipe once to signal they have written _something_
    # (they will also _wait_ until the pipe is read)
    read < ./resume-one.pipe
    read < ./resume-mostly-deterministic.pipe

    "$FLOX_BIN" services logs --follow > logs 3>&- &
    logs_pid="$!"

    timeout 5s bash -c '
      while ! grep "^mostly-deterministic: " logs || ! grep "^one                 : " logs; do
        sleep .1
      done
      exit 0
    '
    status="$?"

    [ $status = 0 ] || echo "didn't find expected logs"

    # kill log reading, because with `--follow` the process will block indefinitely
    kill -SIGTERM "$logs_pid"

    exit $status
EOF
  )

}

# bats test_tags=services:logs:follow:combines
@test "logs: follow shows logs for all services if no names provided" {
  setup_logging_services

  mkfifo ./resume-one.pipe
  mkfifo ./resume-mostly-deterministic.pipe

  # We expect flox to block and be killed by `timeout`
  "$FLOX_BIN" activate --start-services -- bash <(
    cat << 'EOF'

    # ensure some logs are printed for both services then stop the log reader
    # both processes write to the pipe once to signal they have written _something_
    # (they will also _wait_ until the pipe is read)
    read < ./resume-one.pipe
    read < ./resume-mostly-deterministic.pipe

    "$FLOX_BIN" services logs --follow > logs 3>&- &
    logs_pid="$!"

    timeout 5s bash -c '
      while ! grep "^mostly-deterministic: " logs || ! grep "^one                 : " logs; do
        sleep .1
      done
      exit 0
    '
    status="$?"
    [ $status = 124 ] || echo "didn't find expected logs"


    # kill log reading, because with `--follow` the process will block indefinitely
    kill -SIGTERM "$logs_pid"


    exit $status
EOF
  )
}

# ---------------------------------------------------------------------------- #

# bats test_tags=services:status
@test "status: lists the statuses for services" {
  setup_sleeping_services
  run "$FLOX_BIN" activate --start-services -- bash <(cat <<'EOF'
    "$FLOX_BIN" services status
EOF
)
  assert_success
  assert_output --regexp "NAME +STATUS +PID"
  assert_output --regexp "one +Running +[0-9]+"
  assert_output --regexp "two +Running +[0-9]+"
}

@test "status: prints requested services (before start)" {
  setup_sleeping_services

  run "$FLOX_BIN" services status one
  assert_success


  # Note that the PID is omitted if the service hasn't been started
  assert_output --regexp "NAME +STATUS +PID"
  assert_output --regexp "one +Stopped +"
}

@test "status: prints requested services (after start)" {
  setup_sleeping_services

  run "$FLOX_BIN" activate -s -- bash -c '
    "$FLOX_BIN" services status one
  '
  assert_success

  assert_output --regexp "NAME +STATUS +PID"
  assert_output --regexp "one +Running +[0-9]+"
}

# ---------------------------------------------------------------------------- #

@test "activate services: shows warning when services already running" {
  setup_sleeping_services

  mkfifo activate_started_fifo
  TEARDOWN_FIFO="$PROJECT_DIR/finished"
  mkfifo "$TEARDOWN_FIFO"
  "$FLOX_BIN" activate -s -- bash -c "echo > activate_started_fifo && echo > $TEARDOWN_FIFO" 3>&- &

  # Make sure the first `process-compose` gets up and running
  cat activate_started_fifo
  "${TESTS_DIR}"/services/wait_for_service_status.sh one:Running

  run "$FLOX_BIN" activate -s -- true
  assert_success
  assert_output --partial "! Skipped starting services, services are already running"
}

# bats test_tags=services:stale-socket
@test "stale socket: activation recovers and services run" {
  setup_sleeping_services
  stage_stale_socket

  run "$FLOX_BIN" activate -s -- bash -c '"$FLOX_BIN" services status'
  assert_success
  assert_output --regexp "one +Running"
}

# bats test_tags=services:stale-socket
@test "stale socket: status reports stopped rather than unresponsive" {
  setup_sleeping_services
  stage_stale_socket

  run "$FLOX_BIN" activate -- bash -c '"$FLOX_BIN" services status'
  assert_success
  assert_output --regexp "one +Stopped"
  refute_output --partial "did not respond"
}

# bats test_tags=services:stale-socket
@test "stale socket: restart brings services back" {
  setup_sleeping_services
  stage_stale_socket

  run "$FLOX_BIN" activate -- bash -c '"$FLOX_BIN" services restart'
  assert_success
  refute_output --partial "did not respond"
  "${TESTS_DIR}"/services/wait_for_service_status.sh one:Running
}

# bats test_tags=services:stale-socket
@test "stale socket: stop and logs report not started, not unresponsive" {
  setup_sleeping_services
  stage_stale_socket

  for cmd in stop logs; do
    run "$FLOX_BIN" activate -- bash -c "\"$FLOX_BIN\" services $cmd one"
    assert_failure
    assert_output --partial "Services not started or quit unexpectedly."
    refute_output --partial "did not respond"
  done
}

# A live manager must never be mistaken for a dead one: the cost of that
# mistake is a second `process-compose` and a stranded first.
# bats test_tags=services:stale-socket
@test "live socket: a second activation does not start a second manager" {
  setup_sleeping_services

  mkfifo activate_started_fifo
  TEARDOWN_FIFO="$PROJECT_DIR/finished"
  mkfifo "$TEARDOWN_FIFO"
  "$FLOX_BIN" activate -s -- bash -c "echo > activate_started_fifo && echo > $TEARDOWN_FIFO" 3>&- &
  cat activate_started_fifo
  "${TESTS_DIR}"/services/wait_for_service_status.sh one:Running

  SOCKET="$("$FLOX_BIN" services-socket)"
  managers() { ps -ax -o command= | grep -F "$SOCKET" | grep -cF "process-compose" || true; }
  before="$(managers)"
  # Without this the test passes when nothing is running at all and the
  # assertion below compares zero to zero.
  assert_equal "$before" "1"

  run "$FLOX_BIN" activate -s -- true
  assert_success

  assert_equal "$(managers)" "1"
}

# The whole approach rests on `process-compose` resolving the socket when it
# binds. That is upstream behaviour we depend on and do not control, so pin it.
# bats test_tags=services:stale-socket
@test "upstream: process-compose rebinds over a stale socket and refuses a live one" {
  # Short path: macOS caps AF_UNIX paths near 104 bytes. Exported so teardown
  # can clean up when an assertion below aborts the body.
  PC_DIR="$(mktemp -d /tmp/pcpin.XXXX)"
  PIN_DIR="$PC_DIR"
  PC_SOCK="$PC_DIR/pin.sock"
  cat > "$PC_DIR/p.yaml" <<'EOF'
version: "0.5"
processes:
  svc:
    command: "exec sleep 191919"
EOF

  # Wait for the manager to answer, never for its socket file to appear —
  # that proxy is the defect this suite exists to pin.
  pc_answers() { "$PROCESS_COMPOSE_BIN" process list -u "$PC_SOCK" -o json >/dev/null 2>&1; }
  await_answer() {
    for _ in $(seq 1 100); do
      pc_answers && return 0
      sleep 0.1
    done
    return 1
  }
  # GNU stat in the test environment, BSD stat elsewhere. GNU's -f means
  # something else entirely, so try -c first and fall back.
  # ext4 can hand a just-freed inode number to the next file, so pair
  # the inode with the change time (nanoseconds).
  inode_of() { stat -c '%i %z' "$1" 2>/dev/null || stat -f '%i %Fc' "$1"; }

  "$PROCESS_COMPOSE_BIN" up -f "$PC_DIR/p.yaml" -u "$PC_SOCK" --tui=false -L "$PC_DIR/1.log" 3>&- &
  first=$!
  await_answer
  first_inode="$(inode_of "$PC_SOCK")"

  kill -9 "$first"
  for _ in $(seq 1 100); do
    kill -0 "$first" 2>/dev/null || break
    sleep 0.1
  done
  [ -S "$PC_SOCK" ]

  # Stale: the next manager unlinks it and binds its own.
  "$PROCESS_COMPOSE_BIN" up -f "$PC_DIR/p.yaml" -u "$PC_SOCK" --tui=false -L "$PC_DIR/2.log" 3>&- &
  second=$!
  PIN_MANAGER="$second"
  await_answer
  second_inode="$(inode_of "$PC_SOCK")"
  refute [ "$first_inode" = "$second_inode" ]

  # Live: a third refuses, and leaves both the incumbent and its socket alone.
  run "$PROCESS_COMPOSE_BIN" up -f "$PC_DIR/p.yaml" -u "$PC_SOCK" --tui=false -L "$PC_DIR/3.log"
  assert_failure
  # `kill -0` would be satisfied by a zombie, so ask the manager itself.
  assert pc_answers
  assert_equal "$(inode_of "$PC_SOCK")" "$second_inode"

}

# ---------------------------------------------------------------------------- #

@test "blocking: error messages when startup times out" {
  setup_sleeping_services
  # The assertions below are on a log written by a process we spawn, but the
  # budget is wall-clock, so too short a value fails on a slow machine.
  export _FLOX_SERVICES_ACTIVATE_TIMEOUT=3

  # process-compose will never be able to create this socket,
  # which looks the same as taking a long time to create the socket.
  # Use a path under a non-existent directory so creating the socket fails even
  # when running this test as root.
  export _FLOX_SERVICES_SOCKET_OVERRIDE="/nonexistent_dir/does_not_exist.sock"
  run "$FLOX_BIN" activate -s -- true
  assert_output --partial "✘ ERROR: Failed to start services: the service manager did not respond within"
  # Why it didn't come up is only recorded in the process-compose log, so the
  # error is useless without it.
  assert_output --partial "bind: no such file or directory"
  assert_output --partial "The full log is at"
}

@test "blocking: activation does not return before services are listable" {
  setup_sleeping_services
  # Readiness is decided by `GET /live`. This pins the assumption that lets it
  # stand in for the old `process list` poll: `process-compose` does not bind
  # its API socket until the project is loaded, so a manager that answers is
  # one whose services can already be listed and started.
  run "$FLOX_BIN" activate -s -- bash <(cat <<'EOF'
    SOCKET=$("$FLOX_BIN" services-socket)
    "$PROCESS_COMPOSE_BIN" process list -u "$SOCKET"
EOF
)
  # Just assert that one of our processes shows up in the output, which indicates
  # that process-compose has responded
  assert_output --partial "flox_never_exit"
}

@test "activate: child processes write logs to .flox/log" {
  setup_sleeping_services
  "$FLOX_BIN" activate -s -- bash <(cat <<'EOF'
    # No actual work to do here other than let process-compose
    # start and write to logs
EOF
)

  # Check that a startup log line shows up in the logs
  run grep "process=flox_never_exit" "${PROJECT_DIR}"/.flox/log/services.*.log
  assert_success

  # Poll because executive may not have started by the time the activation finishes.
  executive_log="$(echo $PROJECT_DIR/.flox/log/executive.*.log.*)"
  wait_for_partial_file_content "$executive_log" "woof"
}

@test "activate: --start-services warns if environment does not have services" {
  run "$FLOX_BIN" init
  assert_success

  run "$FLOX_BIN" activate --start-services -- true
  assert_success
  assert_output "! Environment does not have any services defined."
}

@test "activate: outer activation starts services and inner activation doesn't" {
  setup_sleeping_services

  export INNER_PROJECT_DIR="${PROJECT_NAME}-nested"
  "$FLOX_BIN" init -d "$INNER_PROJECT_DIR"
  assert_success

  run "$FLOX_BIN" activate --start-services -- bash <(cat <<'EOF'
    echo "outer FLOX_ACTIVATE_START_SERVICES=${FLOX_ACTIVATE_START_SERVICES}"
    "$FLOX_BIN" activate -d "$INNER_PROJECT_DIR" -- bash -c 'echo "inner FLOX_ACTIVATE_START_SERVICES=${FLOX_ACTIVATE_START_SERVICES}"'
EOF
)
  assert_success
  assert_line "outer FLOX_ACTIVATE_START_SERVICES=true"
  assert_line "inner FLOX_ACTIVATE_START_SERVICES=false"
}

@test "activate: outer activation imperatively starts services and inner activation doesn't" {
  setup_sleeping_services

  export INNER_PROJECT_DIR="${PROJECT_NAME}-nested"
  "$FLOX_BIN" init -d "$INNER_PROJECT_DIR"
  assert_success

  # NB: no --start-services
  run "$FLOX_BIN" activate -- bash <(cat <<'EOF'
    "$FLOX_BIN" services start
    echo "outer FLOX_ACTIVATE_START_SERVICES=${FLOX_ACTIVATE_START_SERVICES}"
    "$FLOX_BIN" activate -d "$INNER_PROJECT_DIR" -- bash -c 'echo "inner FLOX_ACTIVATE_START_SERVICES=${FLOX_ACTIVATE_START_SERVICES}"'
EOF
)
  assert_success
  assert_line "outer FLOX_ACTIVATE_START_SERVICES=false"
  assert_line "inner FLOX_ACTIVATE_START_SERVICES=false"
}

@test "activate: services can be layered" {

  MANIFEST_CONTENTS_1="$(cat << "EOF"
    version = 1

    [services]
    one.command = "echo one"
EOF
  )"

  "$FLOX_BIN" init -d one
  echo "$MANIFEST_CONTENTS_1" | "$FLOX_BIN" edit -d one -f -


  MANIFEST_CONTENTS_2="$(cat << "EOF"
    version = 1

    [services]
    two.command = "echo two"
EOF
  )"

  "$FLOX_BIN" init -d two
  echo "$MANIFEST_CONTENTS_2" | "$FLOX_BIN" edit -d two -f -

  cat <<"EOF" > script_inner.sh
    set -euo pipefail


    "${TESTS_DIR}"/services/wait_for_service_status.sh two:Completed
EOF

  "$FLOX_BIN" activate -d one --start-services -- bash <(cat <<"EOF"
    set -euo pipefail


    "$FLOX_BIN" activate -d two --start-services -- bash script_inner.sh

    "${TESTS_DIR}"/services/wait_for_service_status.sh one:Completed
EOF
  )
}

@test "activate: starts services for in-place activations" {
  setup_sleeping_services

  # Run in a sub-shell so that `wait_for_activations` in `teardown` can verify
  # that the activation is cleaned up on exit and implicitly that services are
  # shutdown.
  run bash -c '
    set -euo pipefail
    eval "$("$FLOX_BIN" activate --start-services)"
    "$FLOX_BIN" services status
  '

  assert_success
  assert_output --regexp "one +Running"
  assert_output --regexp "two +Running"
}

# ---------------------------------------------------------------------------- #

@test "remote: only have a single instance of services" {
  setup_sleeping_services
  floxhub_setup "flox"
  "$FLOX_BIN" push --owner "$OWNER"
  assert_success
  TEARDOWN_FIFO="$PROJECT_DIR/finished"

  ensure_remote_environment_built "$OWNER/$PROJECT_NAME"
  mkfifo started "$TEARDOWN_FIFO"
  _FLOX_TESTING_NO_BUILD=true "$FLOX_BIN" activate --start-services -r "${OWNER}/${PROJECT_NAME}" -- bash <(cat <<'EOF'
    echo > started
    echo > finished
EOF
  ) 3>&- &
  timeout 8 cat started

  run "$FLOX_BIN" activate --start-services -r "${OWNER}/${PROJECT_NAME}" -- true
  assert_success
  assert_output --partial "! Skipped starting services, services are already running"
}

@test "remote: can interact with services from outside the activation" {
  setup_sleeping_services
  floxhub_setup "flox"
  "$FLOX_BIN" push --owner "$OWNER"
  assert_success

  ensure_remote_environment_built "$OWNER/$PROJECT_NAME"
  mkfifo started finished
  _FLOX_TESTING_NO_BUILD=true "$FLOX_BIN" activate --start-services -r "${OWNER}/${PROJECT_NAME}" -- bash <(cat <<'EOF'
    echo > started
    timeout 8 cat finished
EOF
  ) 3>&- &
  timeout 8 cat started

  run "$FLOX_BIN" services status -r "${OWNER}/${PROJECT_NAME}"
  assert_success
  assert_output --regexp "one +Running"
  assert_output --regexp "two +Running"
  echo > finished
}

# ---------------------------------------------------------------------------- #

@test "start: errors if service doesn't exist" {

  MANIFEST_CONTENTS="$(cat << "EOF"
    version = 1

    [services]
    one.command = "sleep infinity"
EOF
  )"

  "$FLOX_BIN" init
  echo "$MANIFEST_CONTENTS" | "$FLOX_BIN" edit -f -

  SCRIPT="$(cat << "EOF"
    "$FLOX_BIN" services start one invalid || true
    "$FLOX_BIN" services status
EOF
  )"

  run "$FLOX_BIN" activate -- bash -c "$SCRIPT"
  assert_success # only a success because we ignore the error from start
  assert_output --partial "Service 'invalid' does not exist."
  assert_output --partial "one   Stopped"
}

@test "start: errors if service not available" {

  MANIFEST_CONTENTS="$(cat << "EOF"
    version = 1

    [services]
    one.command = "sleep infinity"
    invalid.command = "sleep infinity"
    invalid.systems = ["dummy-system"]
EOF
  )"

  "$FLOX_BIN" init
  echo "$MANIFEST_CONTENTS" | "$FLOX_BIN" edit -f -

  SCRIPT="$(cat << "EOF"
    "$FLOX_BIN" services start invalid || true
    "$FLOX_BIN" services status
EOF
  )"

  run "$FLOX_BIN" activate -- bash -c "$SCRIPT"
  assert_success # only a success because we ignore the error from start
  assert_output --partial "Service 'invalid' is not available on '$NIX_SYSTEM'."
  assert_output --partial "invalid  Stopped"
  assert_output --partial "one      Stopped"
}

# Also tests service names with spaces in them, because starting them is handled
# in Bash
@test "start: only starts specified services" {


  MANIFEST_CONTENTS="$(cat << "EOF"
    version = 1

    [services]
    no_space.command = "sleep infinity"
    "with space".command = "sleep infinity"
    skip.command = "sleep infinity"
EOF
  )"

  "$FLOX_BIN" init
  echo "$MANIFEST_CONTENTS" | "$FLOX_BIN" edit -f -

  SCRIPT="$(cat << "EOF"
    set -euo pipefail

    "$FLOX_BIN" services start no_space "with space"
    "$FLOX_BIN" services status
EOF
  )"

  run "$FLOX_BIN" activate -- bash -c "$SCRIPT"
  assert_success
  assert_output --partial "Service 'no_space' started."
  assert_output --partial "Service 'with space' started."
  assert_output --partial "no_space    Running"
  assert_output --partial "with space  Running"
  assert_output --partial "skip        Disabled"
}

@test "start: only starts supported services" {


  MANIFEST_CONTENTS="$(cat << "EOF"
    version = 1

    [services]
    one.command = "sleep infinity"
    two.command = "sleep infinity"
    two.systems = ["dummy-system"]
EOF
  )"

  "$FLOX_BIN" init
  echo "$MANIFEST_CONTENTS" | "$FLOX_BIN" edit -f -

  SCRIPT="$(cat << "EOF"
    "$FLOX_BIN" -vvv services start || true
    "$FLOX_BIN" -vvvv services status
EOF
  )"

  run "$FLOX_BIN" activate -- bash -c "$SCRIPT" 3>&-
  assert_success
  assert_output --partial "Service 'one' started."
  assert_output --partial "one   Running"
}

@test "start: defaults to all services" {


  MANIFEST_CONTENTS="$(cat << "EOF"
    version = 1

    [services]
    one.command = "sleep infinity"
    two.command = "sleep infinity"
EOF
  )"

  "$FLOX_BIN" init
  echo "$MANIFEST_CONTENTS" | "$FLOX_BIN" edit -f -

  SCRIPT="$(cat << "EOF"
    set -euo pipefail

    "$FLOX_BIN" services start
    "$FLOX_BIN" services status
EOF
  )"

  run "$FLOX_BIN" activate -- bash -c "$SCRIPT"
  assert_success
  assert_output --partial "Service 'one' started."
  assert_output --partial "Service 'two' started."
  assert_output --partial "one   Running"
  assert_output --partial "two   Running"
}

@test "start: status still works when activation starts a single shortlived service" {

  MANIFEST_CONTENTS="$(cat << "EOF"
    version = 1

    [services]
    one.command = "echo done"
EOF
  )"

  "$FLOX_BIN" init
  echo "$MANIFEST_CONTENTS" | "$FLOX_BIN" edit -f -

  SCRIPT="$(cat << "EOF"
    set -euo pipefail

    "$FLOX_BIN" services start one
    "$FLOX_BIN" services status
EOF
  )"

  run "$FLOX_BIN" activate -- bash -c "$SCRIPT"
  assert_success
  assert_output --partial "Service 'one' started."
  assert_output --regexp "one +(Running|Completed)"
}

# ---------------------------------------------------------------------------- #

@test "start: errors when called from hook.on-activate" {
  MANIFEST_CONTENTS="$(cat << "EOF"
    version = 1

    [services]
    one.command = "echo done"

    [hook]
    on-activate = '''
      echo "== hook.on-activate: before"
      "$FLOX_BIN" services start
      echo "== hook.on-activate: after"
    '''
EOF
  )"

  "$FLOX_BIN" init
  echo "$MANIFEST_CONTENTS" | "$FLOX_BIN" edit -f -

  unset RUST_BACKTRACE
  run "$FLOX_BIN" activate -- true
  assert_success # Exit codes in hooks don't fail an activation.
  assert_output - <<EOF
== hook.on-activate: before
✘ ERROR: Cannot start services from 'hook.on-activate'.

Starting services from the activation hook would cause a deadlock.
Activate the environment with 'flox activate --start-services' instead.
== hook.on-activate: after
EOF
}

@test "restart: errors when called from hook.on-activate" {
  MANIFEST_CONTENTS="$(cat << "EOF"
    version = 1

    [services]
    one.command = "echo done"

    [hook]
    on-activate = '''
      echo "== hook.on-activate: before"
      "$FLOX_BIN" services restart
      echo "== hook.on-activate: after"
    '''
EOF
  )"

  "$FLOX_BIN" init
  echo "$MANIFEST_CONTENTS" | "$FLOX_BIN" edit -f -

  unset RUST_BACKTRACE
  run "$FLOX_BIN" activate -- true
  assert_success # Exit codes in hooks don't fail an activation.
  assert_output - <<EOF
== hook.on-activate: before
✘ ERROR: Cannot start services from 'hook.on-activate'.

Starting services from the activation hook would cause a deadlock.
Activate the environment with 'flox activate --start-services' instead.
== hook.on-activate: after
EOF
}

# ---------------------------------------------------------------------------- #

@test "config reload: start: picks up environment modifications when all services have stopped" {
  MANIFEST_CONTENTS_1="$(cat << "EOF"
    version = 1

    [services]
    one.command = "echo $FOO"

    [hook]
    on-activate = "export FOO=foo_one"
EOF
  )"

  "$FLOX_BIN" init
  echo "$MANIFEST_CONTENTS_1" | "$FLOX_BIN" edit -f -

  # Edit the manifest adding a second service and changing the value of FOO.
  # Then start services again.
  run "$FLOX_BIN" activate -s -- bash <(cat <<'EOF'
    set -euo pipefail

    MANIFEST_CONTENTS_2="$(cat << "MANIFEST"
      version = 1

      [services]
      one.command = "echo $FOO"
      two.command = "sleep infinity"

      [hook]
      on-activate = "export FOO=foo_two"
MANIFEST
    )"

    echo "$MANIFEST_CONTENTS_2" | "$FLOX_BIN" edit -f -

    # Make sure we avoid a race of service one failing to complete
    "${TESTS_DIR}"/services/wait_for_service_status.sh one:Completed

    "$FLOX_BIN" services start
    "$FLOX_BIN" services status
    "$FLOX_BIN" services logs one
EOF
  )
  assert_success

  # The added service should be running.
  assert_output --partial "two   Running"
  # The updated value of FOO should be printed
  assert_output --partial "foo_two"
}

@test "config reload: start: does not pick up changes after environment modification when some services still running" {
  MANIFEST_CONTENTS_1="$(cat << "EOF"
    version = 1

    [services]
    one.command = "sleep infinity"
EOF
  )"

  "$FLOX_BIN" init
  echo "$MANIFEST_CONTENTS_1" | "$FLOX_BIN" edit -f -

  # Edit the manifest adding a second service.
  # Then try to start the second service.
  run "$FLOX_BIN" activate -s -- bash <(cat <<'EOF'
    set -euo pipefail

    MANIFEST_CONTENTS_2="$(cat << "MANIFEST"
      version = 1

      [services]
      one.command = "sleep infinity"
      two.command = "sleep infinity"
MANIFEST
    )"

    echo "$MANIFEST_CONTENTS_2" | "$FLOX_BIN" edit -f -

    "$FLOX_BIN" services start two
EOF
  )
  assert_failure
  assert_output --partial "Service 'two' was defined after services were started."
}

@test "config reload: activate: picks up environment modifications when all services have stopped" {
  MANIFEST_CONTENTS_1="$(cat << "EOF"
    version = 1

    [services]
    one.command = "echo $FOO > out"

    [hook]
    on-activate = "export FOO=foo_one"
EOF
  )"

  "$FLOX_BIN" init
  echo "$MANIFEST_CONTENTS_1" | "$FLOX_BIN" edit -f -

  # Start a background activation with an initial value of FOO.
  TEARDOWN_FIFO="$PROJECT_DIR/finished"
  mkfifo "$TEARDOWN_FIFO"
  "$FLOX_BIN" activate -s -c "echo > \"$TEARDOWN_FIFO\"" 3>&- &

  # The initial value of FOO should be written.
  wait_for_file_content out foo_one

  MANIFEST_CONTENTS_2="$(cat << "EOF"
    version = 1

    [services]
    one.command = "echo $FOO > out"
    two.command = "sleep infinity"

    [hook]
    on-activate = "export FOO=foo_two"
EOF
  )"

  echo "$MANIFEST_CONTENTS_2" | "$FLOX_BIN" edit -f -

  # Start a new and concurrent activation and services with a modified value of FOO.
  "$FLOX_BIN" activate -s -- true

  # The modified value of FOO should be written.
  wait_for_file_content out foo_two

  # The added service should be running.
  "${TESTS_DIR}"/services/wait_for_service_status.sh two:Running

}

@test "config reload: restart: does not pick up environment modifications when some services still running" {
  setup_start_counter_services

  run "$FLOX_BIN" activate --start-services -- bash <(cat <<'EOF'
    # Wait for completion so that we indicate "start" instead of "restart"
    "${TESTS_DIR}"/services/wait_for_service_status.sh one:Completed
    "$FLOX_BIN" edit -f "${TESTS_DIR}/services/touch_file.toml"
    "$FLOX_BIN" services restart one
EOF
)
  assert_success
  assert_output --partial "✔ Service 'one' started"
  refute_output --partial "Service 'two'"
  refute_output --partial "Service 'sleeping'"
  refute_output --partial "Service 'touch_file'"

  wait_for_file_content start_counter.one 2
}

@test "config reload: restart: picks up environment modifications when all services are restarted" {
  setup_start_counter_services

  run "$FLOX_BIN" activate --start-services -- bash <(cat <<'EOF'
    "$FLOX_BIN" edit -f "${TESTS_DIR}/services/touch_file.toml"
    "$FLOX_BIN" services restart
    "${TESTS_DIR}"/services/wait_for_service_status.sh touch_file:Completed
EOF
)
  assert_success
  assert_output --partial "✔ Service 'touch_file' started"
  [ -e hello.txt ]
}

@test "config reload: restart: picks up environment modifications when all services are stopped" {
  setup_start_counter_services

  run "$FLOX_BIN" activate --start-services -- bash <(cat <<'EOF'
    "$FLOX_BIN" services stop
    "$FLOX_BIN" edit -f "${TESTS_DIR}/services/touch_file.toml"
    "$FLOX_BIN" services restart
    "${TESTS_DIR}"/services/wait_for_service_status.sh touch_file:Completed
EOF
)
  assert_success
  assert_output --partial "✔ Service 'touch_file' started"
  [ -e hello.txt ]
}

@test "config reload: restart <service>: picks up environment modifications when all services are stopped" {
  setup_start_counter_services

  run "$FLOX_BIN" activate --start-services -- bash <(cat <<'EOF'
    "$FLOX_BIN" services stop
    "$FLOX_BIN" edit -f "${TESTS_DIR}/services/touch_file.toml"
    "$FLOX_BIN" services restart touch_file
    "${TESTS_DIR}"/services/wait_for_service_status.sh touch_file:Completed
EOF
)
  assert_success
  assert_output --partial "✔ Service 'touch_file' started"
  [ -e hello.txt ]
}

@test "config reload: restart <service>: errors when given service isn't in reloaded config" {
  setup_start_counter_services

  run "$FLOX_BIN" activate --start-services -- bash <(cat <<'EOF'
    "$FLOX_BIN" services stop
    "$FLOX_BIN" edit -f "${TESTS_DIR}/services/touch_file.toml"
    "$FLOX_BIN" services restart one
EOF
)
  assert_failure
  assert_output --partial "✘ ERROR: Service 'one' does not exist."
  refute_output --partial "Service 'touch_file'"
  [ ! -e hello.txt ]
}

# ---------------------------------------------------------------------------- #

@test "start: respects activation mode" {
  # Run a service that checks if CPATH is set
  # CPATH should be set in dev mode but not in run mode
  MANIFEST_CONTENTS="$(cat << 'EOF'
    version = 1

    [services]
    one.command = "[[ -n \"$CPATH\" ]]"
EOF
  )"

  "$FLOX_BIN" init
  echo "$MANIFEST_CONTENTS" | "$FLOX_BIN" edit -f -

  SCRIPT="$(cat << "EOF"
    set -euo pipefail

    "$FLOX_BIN" services start
    "${TESTS_DIR}"/services/wait_for_service_status.sh one:Completed
    "$FLOX_BIN" services status --json
EOF
  )"

  CPATH= \
    run "$FLOX_BIN" activate --mode dev -- bash -c "$SCRIPT"

  assert_success
  assert_output --partial '"exit_code": 0'

  wait_for_activations "$PROJECT_DIR"

  CPATH= \
    run "$FLOX_BIN" activate --mode run -- bash -c "$SCRIPT"
  assert_success
  assert_output --partial '"exit_code": 1'
}


@test "start: shuts down process-compose started by imperative start" {
  MANIFEST_CONTENTS="$(cat << "EOF"
    version = 1

    [services]
    one.command = "sleep infinity"
EOF
  )"

  "$FLOX_BIN" init
  echo "$MANIFEST_CONTENTS" | "$FLOX_BIN" edit -f -

  SCRIPT="$(cat << "EOF"
    set -euo pipefail

    "$FLOX_BIN" services start
EOF
  )"

  run "$FLOX_BIN" activate -- bash -c "$SCRIPT"
  assert_success
  assert_output --partial "Service 'one' started."


  executive_log="$(echo $PROJECT_DIR/.flox/log/executive.*.log.*)"
  wait_for_partial_file_content "$executive_log" "woof"
  wait_for_partial_file_content "$executive_log" "finished cleanup"
}

@test "kills daemon process" {
  skip_x86_64_darwin_replay

  MANIFEST_CONTENTS="$(cat <<"EOF"
    version = 1

    [install]
    daemonize.pkg-path = "daemonize"

    [services.daemonized_sleep]
    command = '''
      daemonize -p "$FLOX_ENV_PROJECT/pidfile" "$(which sleep)" 999999
    '''
    is-daemon = true
    shutdown.command = '''
      kill -9 "$(cat $(pwd)/pidfile)"
    '''
EOF
)"

  "$FLOX_BIN" init
  export _FLOX_USE_CATALOG_MOCK="$GENERATED_DATA/resolve/daemonize.yaml"
  echo "$MANIFEST_CONTENTS" | "$FLOX_BIN" edit -f -

  run "$FLOX_BIN" activate -s -- bash <(cat <<'EOF'
    set -euxo pipefail

    timeout 10 bash -c 'set -x; while [ ! -e "$(pwd)/pidfile" ]; do sleep .1; done'

    "$FLOX_BIN" services status
    "$FLOX_BIN" services stop

    timeout 10 bash -c 'set -x; while kill -0 "$(cat "$(pwd)/pidfile")"; do sleep .1; done'
EOF
  )
  assert_success
}


@test "services stop after multiple activations of an environment exit" {
  setup_sleeping_services

  # Start a first activation
  mkfifo started_1
  # Will get cat'ed in teardown
  TEARDOWN_FIFO="$PROJECT_DIR/finished_1"
  mkfifo "$TEARDOWN_FIFO"
  "$FLOX_BIN" activate --start-services -- bash -c "echo > started_1 && echo > $TEARDOWN_FIFO" 3>&- &
  timeout 10 cat started_1

  # Check that services and executive are both running
  "${TESTS_DIR}"/services/wait_for_service_status.sh one:Running
  executive_log="$(echo $PROJECT_DIR/.flox/log/executive.*.log.*)"
  run cat "$executive_log"
  assert_success
  assert_output --partial "woof"

  # Start a second activation
  MANIFEST_APPEND="$(cat << "EOF"
[vars]
dummy = "whatever"
EOF
  )"
  NEW_MANIFEST_CONTENTS="$("$FLOX_BIN" list -c | cat - <(echo "$MANIFEST_APPEND"))"
  echo "$NEW_MANIFEST_CONTENTS"
  export NEW_MANIFEST_CONTENTS
  run bash -c 'echo "$NEW_MANIFEST_CONTENTS" | "$FLOX_BIN" edit -f -'
  assert_success
  assert_output --partial "Environment successfully updated."

  mkfifo started_2
  mkfifo finished_2

  "$FLOX_BIN" activate --start-services -- bash -c "echo > started_2 && echo > finished_2" 2>output 3>&- &

  timeout 10 cat started_2
  # Swap out teardown fifo and immediately teardown first activation
  # Wait for 2nd activation to start before tearing down the 1st
  # otherwise services might get stopped
  TEARDOWN_FIFO="$PROJECT_DIR/finished_2"
  timeout 10 cat finished_1
  run cat output
  assert_output --partial "! Skipped starting services, services are already running"

  # Services should still be running after the 1st activation exited.
  wait_for_partial_file_content "$executive_log" "detaching terminated PID"
  "${TESTS_DIR}"/services/wait_for_service_status.sh one:Running

  # Teardown 2nd activation and wait for executive to cleanup
  cat finished_2
  unset TEARDOWN_FIFO
  wait_for_partial_file_content "$executive_log" "finished cleanup"

  # Make sure services have stopped
  "${TESTS_DIR}"/services/wait_for_service_status.sh one:Stopped two:Stopped
}

# bats test_tags=services
@test "services: concurrent activations do not restart services" {
  MANIFEST_CONTENTS="$(cat << "EOF"
    version = 1

    [hook]
    on-activate = '''
      echo > "$FLOX_ENV_PROJECT/hook_entered"
      timeout 10 cat "$FLOX_ENV_PROJECT/hook_release"
    '''

    [services.one]
    command = 'echo $(($(cat "$FLOX_ENV_PROJECT/start_counter.one" 2>/dev/null || echo 0) + 1)) > "$FLOX_ENV_PROJECT/start_counter.one" && sleep infinity'

    [services.two]
    command = 'echo $(($(cat "$FLOX_ENV_PROJECT/start_counter.two" 2>/dev/null || echo 0) + 1)) > "$FLOX_ENV_PROJECT/start_counter.two" && sleep infinity'
EOF
  )"

  "$FLOX_BIN" init
  echo "$MANIFEST_CONTENTS" | "$FLOX_BIN" edit -f -

  mkfifo hook_entered hook_release started_1 started_2
  TEARDOWN_FIFO="$PROJECT_DIR/finished_1"
  mkfifo "$TEARDOWN_FIFO"

  # Hold the first activation in hook.on-activate before any process-compose
  # manager exists so the second activation also computes non-empty
  # services_to_start and reaches the AlreadyStarting barrier before proceeding.
  "$FLOX_BIN" activate -s -- bash -c "echo > started_1 && echo > \"$TEARDOWN_FIFO\"" 3>&- &
  pid_act1=$!

  timeout 10 cat hook_entered

  "$FLOX_BIN" activate -s -- bash -c "echo > started_2" 2>act2.err 3>&- &
  pid_act2=$!

  wait_for_partial_file_content act2.err "Waiting for another activation to complete"
  echo > hook_release

  timeout 10 cat started_1
  timeout 10 cat started_2
  wait "$pid_act2"

  "${TESTS_DIR}"/services/wait_for_service_status.sh one:Running two:Running
  wait_for_file_content start_counter.one 1
  wait_for_file_content start_counter.two 1

  # Verify only a single service manager was started
  shopt -s nullglob
  local logs=("$PROJECT_DIR"/.flox/log/services.*.log)
  shopt -u nullglob
  assert_equal "${#logs[@]}" 1

  timeout 10 cat "$TEARDOWN_FIFO"
  unset TEARDOWN_FIFO
  wait "$pid_act1"
}

# bats test_tags=services:auto-deactivate
@test "services stop after auto-activated environment is deactivated" {
  # The only services test that drives the prompt hook: it needs `_flox_hook`
  # registered and auto-activation live for the env it allows below, so opt out
  # of the suite-wide `disable_hook = true` / `auto_activate = disabled`.
  enable_prompt_hook
  export FLOX_AUTO_ACTIVATE=allowlist

  setup_sleeping_services

  "$FLOX_BIN" activate allow -d "$PROJECT_DIR"

  # Minimal outer project to register _flox_hook without services.
  local OUTER_DIR="$BATS_TEST_TMPDIR/outer-$BATS_TEST_NUMBER"
  mkdir -p "$OUTER_DIR"
  "$FLOX_BIN" init -d "$OUTER_DIR"

  # Make the poll helper callable inside bash -c below.
  export -f wait_for_partial_file_content

  run --separate-stderr bash -c "
    set -euo pipefail
    export FLOX_SHELL=\$(which bash)

    # Manually activate the outer project to get _flox_hook defined.
    eval \"\$('$FLOX_BIN' activate -d '$OUTER_DIR')\"

    # CD into the services project; _flox_hook auto-activates it.
    cd '$PROJECT_DIR'
    _flox_hook

    # Start services after auto-activation.
    '$FLOX_BIN' services start
    '${TESTS_DIR}'/services/wait_for_service_status.sh one:Running


    # CD away; _flox_hook auto-deactivates the services project.
    cd '$BATS_TEST_TMPDIR'
    _flox_hook

    executive_log=\"\$(echo '$PROJECT_DIR/.flox/log/executive.'*.log.*)\"
    wait_for_partial_file_content \"\$executive_log\" 'woof'
    # Poll while the shell is still alive: we want to test that detach
    # succeeded, not that the executive detected an exiting PID
    wait_for_partial_file_content \"\$executive_log\" 'finished cleanup'
  "
  assert_success
}

@test "vars: service-level variables are set" {

  MANIFEST_CONTENTS="$(cat << "EOF"
    version = 1

    [services]
    one.command = '''
      echo "hello $myvar"
    '''
    one.vars.myvar = "some_value"
EOF
  )"

  "$FLOX_BIN" init
  echo "$MANIFEST_CONTENTS" | "$FLOX_BIN" edit -f -

  SCRIPT="$(cat << "EOF"
    set -euo pipefail

    "$FLOX_BIN" services start one
    "$FLOX_BIN" services logs -n 10 one
EOF
  )"

  run "$FLOX_BIN" activate -- bash -c "$SCRIPT"
  assert_success
  assert_output --partial "Service 'one' started."
  assert_output --partial "some_value"
}

@test "vars: aren't overridden by .env file" {
  echo "myvar=wrong_value" > .env

  MANIFEST_CONTENTS="$(cat << "EOF"
    version = 1

    [vars]
    myvar = "right_value"

    [services]
    one.command = '''
      echo "hello $myvar"
    '''
EOF
  )"

  "$FLOX_BIN" init
  echo "$MANIFEST_CONTENTS" | "$FLOX_BIN" edit -f -

  SCRIPT="$(cat << "EOF"
    set -euo pipefail

    "$FLOX_BIN" services start one
    "$FLOX_BIN" services logs -n 10 one
EOF
  )"

  run "$FLOX_BIN" activate -- bash -c "$SCRIPT"
  assert_success
  assert_output --partial "Service 'one' started."
  assert_output --partial "right_value"
}

# The base environment is captured at the time the executive is started from the
# initial activation, not for subsequent activations and [re]starts, in order to
# provide as much determinism as possible.
@test "vars: don't leak from outer shells of subsequent starts" {
  MANIFEST_CONTENTS_INITIAL="$(cat << "EOF"
    version = 1

    [hook]
    on-activate = '''
      export MANIFEST_VAR="initial_manifest_value"
    '''

    [services]
    initial.command = 'echo "OUTER_VAR=$OUTER_VAR MANIFEST_VAR=$MANIFEST_VAR" > initial_values'
EOF
  )"

  "$FLOX_BIN" init
  echo "$MANIFEST_CONTENTS_INITIAL" | "$FLOX_BIN" edit -f -

  mkfifo started
  TEARDOWN_FIFO="$PROJECT_DIR/finished"
  mkfifo "$TEARDOWN_FIFO"
  OUTER_VAR="initial_outer_value" "$FLOX_BIN" activate --start-services -- bash <(cat << EOF
    echo > started
    echo > "$TEARDOWN_FIFO"
EOF
  ) 3>&- &
  timeout 10 cat started

  "${TESTS_DIR}"/services/wait_for_service_status.sh initial:Completed
  run cat initial_values
  assert_success
  assert_output "OUTER_VAR=initial_outer_value MANIFEST_VAR=initial_manifest_value"

  MANIFEST_CONTENTS_UPDATED="$(cat << "EOF"
    version = 1

    [hook]
    on-activate = '''
      export MANIFEST_VAR="updated_manifest_value"
    '''

    [services]
    updated.command = 'echo "OUTER_VAR=$OUTER_VAR MANIFEST_VAR=$MANIFEST_VAR" > updated_values'
EOF
  )"
  echo "$MANIFEST_CONTENTS_UPDATED" | "$FLOX_BIN" edit -f -

  # Start a second activation with different outer and inner variables and restart services
  OUTER_VAR="updated_outer_value" "$FLOX_BIN" activate -- bash <(cat << EOF
    "$FLOX_BIN" services restart
EOF
  )

  "${TESTS_DIR}"/services/wait_for_service_status.sh updated:Completed
  run cat updated_values
  assert_output "OUTER_VAR=initial_outer_value MANIFEST_VAR=updated_manifest_value"
}
