#! /usr/bin/env bash
# ============================================================================ #
#
# Helper utilities shared in common by most tests - particularly
# the routines `setup_*' and `teardown_*'.
#
# By loading this file you will get the common routines as your default; but
# these can be redefined in a particular test file at any point after loading
# and before writing test definitions.
#
# ---------------------------------------------------------------------------- #
#
# NOTE: This file is processed after `setup_suite.bash'.
#
# ---------------------------------------------------------------------------- #

load setup_suite.bash

# ---------------------------------------------------------------------------- #

require_expect() {
  if ! command -v expect > /dev/null 2>&1; then
    echo "ERROR: expect library needs to be in PATH."
    return 1
  fi
}

# ---------------------------------------------------------------------------- #

# `/foo/bar/flox/tests/foo.bats' -> `foo'
setup_test_basename() {
  BATS_TEST_BASENAME="${BATS_TEST_FILENAME##*/}"
  export BATS_TEST_BASENAME="${BATS_TEST_BASENAME%.bats}"
}

# ---------------------------------------------------------------------------- #

# Generate an env name base on the test file's name, setting `TEST_ENVIRONMENT'.
#
# Ex: `test/foo.bats'  ->  `_testing_foo'
setup_file_envname() {
  setup_test_basename
  # Append random number to test environment to avoid collisions when
  # pushing/pulling to floxhub.
  local _random_8digits=$(shuf -i 10000000-99999999 -n 1)
  : "${TEST_ENVIRONMENT:=${FLOX_TEST_ENVNAME_PREFIX}${BATS_TEST_BASENAME}-$_random_8digits}"
  export TEST_ENVIRONMENT
}

# ---------------------------------------------------------------------------- #

# Generate an env name base on the test file's name and the current test number,
# setting `TEST_ENVIRONMENT'.
#
# Ex: `test/foo.bats:@test#4'  ->  `_testing_foo_4'
setup_test_envname() {
  setup_test_basename
  setup_file_envname
  TEST_ENVIRONMENT="$TEST_ENVIRONMENT-$BATS_TEST_NUMBER"
  export TEST_ENVIRONMENT
}

# ---------------------------------------------------------------------------- #

# Build `hello' and root it temporarily so it can be used as an
# install target in various tests.
# This symlink is deleted by `common_teardown'.
hello_pkg_setup() {
  if [[ -n "${__FT_RAN_HELLO_PKG_SETUP:-}" ]]; then return 0; fi
  export HELLO_LINK="$BATS_SUITE_TMPDIR/gc-roots/hello"
  mkdir -p "${HELLO_LINK%/*}"
  $NIX_BIN --experimental-features "nix-command flakes" build 'nixpkgs#hello' --out-link "$HELLO_LINK"
  HELLO_PACKAGE="$(readlink -f "$HELLO_LINK")"
  # Get first 8 characters of store path hash.
  HELLO_PACKAGE_FIRST8="${HELLO_PACKAGE#"${NIX_STORE:-/nix/store}/"}"
  HELLO_PACKAGE_FIRST8="${HELLO_PACKAGE_FIRST8:0:8}"
  export HELLO_PACKAGE HELLO_PACKAGE_FIRST8
  export __FT_RAN_HELLO_PKG_SETUP=:
}

# ---------------------------------------------------------------------------- #

# floxhub_setup <owner>
#
# * sets up a local "floxhub" repo for the given owner.
#   can be called multiple times with different owners.
# * sets `FLOX_FLOXHUB_TOKEN` to a dummy value so flox _thinks_ its logged in.
#   the token is a valid JWT token with a dummy payload:
#
#     { "https://flox.dev/handler": "test", "exp": 9999999999 }
#
# This is used by tests that need to push/pull to/from floxhub.
# In the future we may want to use a local floxhub server instead.
floxhub_setup() {
  OWNER="$1"
  shift
  export FLOX_FLOXHUB_TOKEN="eyJ0eXAiOiJKV1QiLCJhbGciOiJIUzI1NiJ9.eyJodHRwczovL2Zsb3guZGV2L2hhbmRsZSI6InRlc3QiLCJleHAiOjk5OTk5OTk5OTl9.6-nbzFzQEjEX7dfWZFLE-I_qW2N_-9W2HFzzfsquI74"
  export FLOX_FLOXHUB_PATH="$BATS_TEST_TMPDIR/floxhub"
  export FLOXHUB_FLOXMETA_DIR="$FLOX_FLOXHUB_PATH/$OWNER/floxmeta"

  mkdir -p "$FLOX_FLOXHUB_PATH"
  mkdir -p "$FLOXHUB_FLOXMETA_DIR"
  git -C "$FLOXHUB_FLOXMETA_DIR" init --bare
  git -C "$FLOXHUB_FLOXMETA_DIR" config user.name "test"
  git -C "$FLOXHUB_FLOXMETA_DIR" config user.email "test@email.address"

  export _FLOX_FLOXHUB_GIT_URL="file://$FLOX_FLOXHUB_PATH"
}

# Isolate flox config, data, and cache from the potentially shared
# xdg directories.
# This is necessary as otherwise multiple tests contest for the same
# resources, e.g.:
# * the global manifest and lockfile
#   + created by multiple processes
#   + deleted by some but assumed present by others
#   + updated, upgraded, reset
# * floxmeta clones for managed environments
#   + same _owner_ and project name being reused
#   + environments are created/deleted/edited concurrently
#     -> git errors, and just plain data corruption
# * local ephemeral environments by `--reference` commands.
#   + git concurrency
#
# nix caches and pkgdb caches remain shared, since they are effectively read-only.
# XDG_RUNTIME_DIR is also shared since everything in there should be unique
setup_isolated_flox() {
  export FLOX_CONFIG_DIR="${BATS_TEST_TMPDIR?}/flox-config"
  export FLOX_DATA_DIR="${BATS_TEST_TMPDIR?}/flox-data"
  export FLOX_STATE_DIR="${BATS_TEST_TMPDIR?}/flox-state"
  # Don't use BATS_TEST_TMPDIR since we store sockets in FLOX_CACHE_DIR,
  # and BATS_TEST_TMPDIR will likely be too long.
  # Create within the existing FLOX_CACHE_DIR so this gets cleaned up by
  # `common_suite_teardown`.
  FLOX_CACHE_DIR="$(mktemp -d -p "$FLOX_CACHE_DIR")"
  export FLOX_CACHE_DIR
}


# ---------------------------------------------------------------------------- #

# common_file_setup [HOME_STYLE ::= (suite|file|test)]
# ----------------------------------------------------
# Run once for a given `bats' test file.
# This function may be redefined by individual test files, but running
# `common_file_setup' is the recommended minimum.
#shellcheck disable=SC2120
common_file_setup() {
  # Generate a `TEST_ENVIRONMENT' name.
  setup_file_envname
  # Remove any vestiges of previous test runs.
  deleteEnvForce "$TEST_ENVIRONMENT"
  # Set up a homedir associated with this file.
  if [[ "${1:-suite}" != test ]]; then home_setup "${1:-suite}"; fi
}

#shellcheck disable=SC2119
setup_file() { common_file_setup; }

# Added for consistency with `teardown' routines.
common_test_setup() {
  # Auto-activation and the prompt hook are on by default. Turn both off for
  # the whole suite so that neither can influence a test that is not about
  # them: walking past a discovered `.flox` never auto-activates or prompts,
  # and activation registers no prompt hook. This keeps tests hermetic and
  # independent of the developer's own shell/config leaking in.
  #
  # Files that exercise this machinery opt back in:
  #   - hook.bats overrides FLOX_AUTO_ACTIVATE to `prompt` file-wide.
  #   - the deactivate and hook tests call `enable_prompt_hook` (see below).
  export FLOX_AUTO_ACTIVATE=disabled
  export FLOX_DISABLE_HOOK=true
}

# Undo the suite-wide `disable_hook = true` for tests that need activation to
# register a prompt hook. Required by anything that runs a plain
# `flox deactivate` (which refuses to run with the hook disabled) and by
# anything that runs `flox deactivate --print-script` after an interactive or
# in-place activation, since the emitted script is gated on the
# `_FLOX_PROMPT_HOOK_VERSION` marker that only hook registration exports.
#
# Unsets rather than exporting `false`: environment variables outrank
# `$FLOX_CONFIG_DIR/flox.toml`, so an exported value would defeat a test that
# sets `disable_hook` itself via `flox config --set`. Unset falls through to
# the shipped default, which is already `false`.
enable_prompt_hook() {
  unset FLOX_DISABLE_HOOK
}

setup() { common_test_setup; }

# ---------------------------------------------------------------------------- #

# Create a set of dotfiles to simulate the sorts of things users can do that
# disrupt flox's attempts to configure the environment. Please append to this
# growing list of nightmare scenarios as you encounter them in the wild.
user_dotfiles_setup() {
  # Make sure FLOX_BIN is set to an absolute PATH so that setting BADPATH
  # doesn't cause `flox` to be found in e.g. `/usr/local/bin`
  export FLOX_BIN="$(which "$FLOX_BIN")"
  # N.B. $HOME is set to a test-isolated directory by `common_file_setup`,
  # `home_setup`, and `flox_vars_setup` so none of the files below should exist
  # and we abort if we find otherwise.
  set -o noclobber

  BADPATH="/usr/local/bin:/usr/bin:/bin:/nix/var/nix/profiles/default/bin:/run/current-system/sw/bin"

  # Allow predictable output from interactive tests that use expect.
  export KNOWN_PROMPT="myprompt> "
  # fish >= 4.1 queries the terminal at startup and waits for the reply before
  # showing a prompt. expect's pty never answers, and the wait grew to 10s in
  # 4.9, past the expect timeouts, so turn the queries off.
  export fish_features="no-query-term"
  # This isn't honoured by zsh or fish.
  cat >"${HOME}/.inputrc" <<EOF
set enable-bracketed-paste off
EOF

  # Posix-compliant shells
  for i in "profile" "bashrc" "zshrc" "zshenv" "zlogin" "zlogout" "zprofile"; do
    cat >"$HOME/.$i" <<EOF
echo "Sourcing .$i" >&2
echo "Setting PATH from .$i" >&2
export PATH="$BADPATH"
export PS1="$KNOWN_PROMPT"
if [ -f "$HOME/.$i.extra" ]; then
  source "$HOME/.$i.extra";
fi
EOF
  done

  # Fish
  mkdir -p "$HOME/.config/fish"
  cat >"$HOME/.config/fish/config.fish" <<EOF
echo "Sourcing config.fish" >&2
echo "Setting PATH from config.fish" >&2
set -gx PATH "$BADPATH"
function fish_prompt
  echo -n "$KNOWN_PROMPT"
end
if test -e "$HOME/.config/fish/config.fish.extra"
  source "$HOME/.config/fish/config.fish.extra"
end
EOF

  # Csh-based shells
  for i in "cshrc" "tcshrc" "login" "logout"; do
    cat >"$HOME/.$i" <<EOF
sh -c "echo 'Sourcing .$i' >&2"
sh -c "echo 'Setting PATH from .$i' >&2"
setenv PATH "$BADPATH"
set prompt = "$KNOWN_PROMPT"
if ( -e "$HOME/.$i.extra" ) then
  source "$HOME/.$i.extra"
endif
EOF
  done

  set +o noclobber
}

# ---------------------------------------------------------------------------- #

common_file_teardown() {
  # Delete file tmpdir and env unless the user requests to preserve them.
  if [[ -z "${FLOX_TEST_KEEP_TMP:-}" ]]; then
    deleteEnvForce "$TEST_ENVIRONMENT"
    rm -rf "$BATS_FILE_TMPDIR"
    rm -rf "$FLOX_CACHE_DIR"
  fi
  unset FLOX_TEST_HOME
}

teardown_file() { common_file_teardown; }

# Check the original path before expanding the cleanup glob so a concurrent
# rename cannot make both checks miss the state directory.
activation_cleanup_pending() {
  local state_dir="${1?}"
  if [ -d "$state_dir" ]; then
    return 0
  fi

  # Match rename_state_for_removal's Path::with_extension, including projects
  # whose names contain dots.
  local state_name="${state_dir##*/}"
  local cleanup_dir
  for cleanup_dir in "${state_dir%/*}/${state_name%.*}.cleanup."*; do
    if [ -d "$cleanup_dir" ]; then
      return 0
    fi
  done
  return 1
}

# Wait for all activations started by the current test to be cleaned up by the
# executive. Detects activations from the per-test `FLOX_CACHE_DIR`
# that is created by `setup_isolated_flox`. This is safe to call before the
# executive has started. The `project_dir` argument is only used to
# report logs.
#
# This is primarily used in `teardown()` to prevent us leaving stray
# activations, services, and other processes running after a test has finished.
# These are problematic because they're both a waste of resources (in CI and for
# real users) and the suite will block without feedback if a processes inherits
# FD3 from BATS.
#
# NB1: It must be appended with `|| return 1` to fail the offending test and
# preserve other output, at the expense of aborting any other cleanup.
wait_for_activations() {
  project_dir="${1?}"
  if [ -z "$project_dir" ]; then
    echo "ERROR: cannot wait for executives with empty project_dir" >&3
    return 1
  fi

  activation_state_dir="$("$FLOX_BIN" activation-state -d "$project_dir")"

  # Cleanup renames the state directory before running on-deactivate hooks.
  # Wait for both the original and renamed directories to disappear.
  local tries=0
  while true; do
    if ! activation_cleanup_pending "$activation_state_dir"; then
      echo "wait_for_activations: all activations cleaned up, exiting" >&2
      break
    fi

    tries=$((tries + 1))
    if [[ $tries -gt 1000 ]]; then
      echo "ERROR: activations not get cleaned up activations after 10 seconds" >&3

      echo "Activation state dir: $activation_state_dir" >&3

      # Cleanup finishing between the check above and here means the wait was
      # only just too short, which is worth knowing before reading any further.
      if ! activation_cleanup_pending "$activation_state_dir"; then
        echo "(cleaned up while this output was being collected)" >&3
      fi

      echo "state.json:" >&3
      cat "${activation_state_dir}"/state.json >&3 2>&3 || true

      echo "Executive logs:" >&3
      cat "${project_dir}"/.flox/log/executive.* >&3 2>&3 || true

      echo "Bats processes:" >&3
      pstree -ws "$BATS_RUN_TMPDIR" >&3 2>&3 || true

      return 1
    fi

    sleep 0.01
  done
}

common_test_teardown() {
  # Delete test tmpdir unless the user requests to preserve them.
  # XXX: We do not attempt to delete envs here.
  if [[ -z "${FLOX_TEST_KEEP_TMP:-}" ]]; then
    rm -rf "$BATS_TEST_TMPDIR" || (ls -laR "$BATS_TEST_TMPDIR"; exit 1);
  fi
}

teardown() { common_test_teardown; }

# Get a system different from the current one.
get_system_other_than_current() {
  # replace linux with darwin or darwin with linux
  case "$NIX_SYSTEM" in
    *-darwin)
      extra_system="${NIX_SYSTEM%%-darwin}-linux"
      ;;
    *-linux)
      # Locking rejects x86_64-darwin, so it can't stand in for x86_64-linux.
      extra_system="aarch64-darwin"
      ;;
    *)
      echo "Unsupported system: $NIX_SYSTEM"
      return 1
  esac
  echo "$extra_system"
}

# Edit a JSON file with `jq' in-place.
jq_edit() {
  local _file="${1?You must provide a target file}"
  local _command="${2?You must provide a jq command}"
  local _tmp
  _tmp="${_file}~"
  # This function requires jq in the PATH, and for those tests where that
  # is not the case, the full path can instead be passed in by way of the
  # $_jq environment variable.
  _jq="${_jq:-$(command -v jq)}"
  $_jq "$_command" "$_file" > "$_tmp"
  mv "$_tmp" "$_file"
}

cat_teardown_fifo() {
  if [ -n "${TEARDOWN_FIFO:-}" ]; then
    # Wait generously: with a short timeout, a slow activation may reach its
    # `echo > $TEARDOWN_FIFO` only after the reader has given up, after which
    # the writer blocks in open() forever and project_teardown orphans the
    # FIFO inode — leaking the activation process and its executive.
    timeout 10 cat "$TEARDOWN_FIFO" \
      || echo "cat_teardown_fifo: timed out waiting for writer on $TEARDOWN_FIFO" >&2
  fi

}

ensure_remote_environment_built() {
  envRef="${1?}"
  "$FLOX_BIN" list -c -r "$envRef" | sed -e '1i\' > edited-manifest.toml
  "$FLOX_BIN" edit -r "$envRef" -f edited-manifest.toml
}

with_latest_schema() {
  body="$1"
  if [ -z "$body" ]; then
    printf "schema-version = \"1.19.0\"\n"
  else
    printf "schema-version = \"1.19.0\"\n\n%s" "$body"
  fi
}

# The catalog recordings in "$GENERATED_DATA" were made for the implicit default
# systems, which don't include x86_64-darwin. An environment locked from them has
# nothing locked for an x86_64-darwin host, so tests that replay a recording and
# then build or activate can't run there.
skip_x86_64_darwin_replay() {
  if [ "$NIX_SYSTEM" == "x86_64-darwin" ]; then
    skip "catalog recordings don't cover x86_64-darwin"
  fi
}

# `flox init` no longer adds the host to the default systems, which don't
# include x86_64-darwin. An environment locked with them has nothing locked
# for an x86_64-darwin host, so tests that then list, build or activate it
# can't run there.
skip_x86_64_darwin_default_systems() {
  if [ "$NIX_SYSTEM" == "x86_64-darwin" ]; then
    skip "the default systems no longer include x86_64-darwin"
  fi
}

# The nixpkgs revision of the first package in the resolve response of a
# catalog recording, which may also record other requests.
recorded_resolved_rev() {
  yq -r 'select(.when.path == "/api/v1/catalog/resolve") | .then.body' "$1" \
    | jq -r '.items[].page.packages[0].rev'
}

# ---------------------------------------------------------------------------- #
#
#
#
# ============================================================================ #

function lose_push_response() {
  export REAL_GIT
  REAL_GIT=$(command -v git)
  export GIT_PKG="$BATS_TEST_TMPDIR/git-wrapper"
  mkdir -p "$GIT_PKG/bin"
  cat >"$GIT_PKG/bin/git" <<'EOF'
#!/usr/bin/env bash
if [[ " $* " == *" push --porcelain dynamicorigin "* ]]; then
  if [[ "$PUBLISH" == yes ]]; then
    "$REAL_GIT" "$@" >/dev/null || exit 1
  fi
  echo "fatal: connection lost" >&2
  exit 1
fi
exec "$REAL_GIT" "$@"
EOF
  chmod +x "$GIT_PKG/bin/git"
}
