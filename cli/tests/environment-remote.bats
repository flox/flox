#! /usr/bin/env bats
# -*- mode: bats; -*-
# ============================================================================ #
#
# Test rust impl of `flox install`
#
# ---------------------------------------------------------------------------- #

load test_support.bash
# bats file_tags=remote

# ---------------------------------------------------------------------------- #

# Helpers for project based tests.

project_setup() {
  export PROJECT_NAME="test"
  export PROJECT_DIR="${BATS_TEST_TMPDIR?}/$PROJECT_NAME"

  rm -rf "$PROJECT_DIR"
  mkdir -p "$PROJECT_DIR"
  pushd "$PROJECT_DIR" >/dev/null || return

}

project_teardown() {
  popd >/dev/null || return
  rm -rf "${PROJECT_DIR?}"
  unset PROJECT_DIR
}

setup() {
  common_test_setup
  setup_isolated_flox
  project_setup
  floxhub_setup owner
  export _FLOX_USE_CATALOG_MOCK="$GENERATED_DATA/empty.yaml"
}

teardown() {
  cat_teardown_fifo
  wait_for_activations "$PROJECT_DIR" || return 1
  project_teardown
  common_test_teardown
}

# ---------------------------------------------------------------------------- #

function make_empty_remote_env() {
  skip_x86_64_darwin_replay
  NAME="${1:-test}"

  mkdir local
  pushd local
  # init path environment and push to remote
  "$FLOX_BIN" init --name "$NAME"
  "$FLOX_BIN" push --owner "$OWNER"
  "$FLOX_BIN" delete -f
  popd
  rm -rf local
}

function make_composer_with_remote_include() {
  REMOTE_NAME="test"
  make_empty_remote_env "$REMOTE_NAME"

  "$FLOX_BIN" init
  "$FLOX_BIN" edit -f - <<EOF
version = 1

[include]
environments = [
  { remote = "${OWNER}/${REMOTE_NAME}" },
]
EOF
}

# ---------------------------------------------------------------------------- #

# bats test_tags=hermetic,remote,remote:hermetic
@test "r0: listing a remote environment does not create (visible) local files" {
  make_empty_remote_env

  run --separate-stderr "$FLOX_BIN" list --name --reference "$OWNER/test"
  assert_success
  assert_output ""

  run ls -lA .
  assert_success
  assert_output "total 0"
}

# bats test_tags=hermetic,remote,remote:outlink
@test "r0: building a remote environment creates outlink" {
  export _FLOX_USE_CATALOG_MOCK="$GENERATED_DATA/resolve/hello.yaml"
  make_empty_remote_env

  run --separate-stderr "$FLOX_BIN" install hello --reference "$OWNER/test"
  assert_success

  assert [ -h "$FLOX_CACHE_DIR/remote/$OWNER/test/.flox/run/$NIX_SYSTEM.test-dev" ]
  assert [ -h "$FLOX_CACHE_DIR/remote/$OWNER/test/.flox/run/$NIX_SYSTEM.test-run" ]
}

# bats test_tags=hermetic,remote,remote:outlink
@test "r0: remote environment deletes old outlinks" {
  export _FLOX_USE_CATALOG_MOCK="$GENERATED_DATA/resolve/hello.yaml"
  make_empty_remote_env


  mkdir -p "$FLOX_CACHE_DIR/run/$OWNER/"
  ln -s /nix/store/unused "$FLOX_CACHE_DIR/run/$OWNER/$NIX_SYSTEM.test.dev"
  ln -s /nix/store/unused "$FLOX_CACHE_DIR/run/$OWNER/$NIX_SYSTEM.test.run"
  assert [ -h "$FLOX_CACHE_DIR/run/$OWNER/$NIX_SYSTEM.test.dev" ]
  assert [ -h "$FLOX_CACHE_DIR/run/$OWNER/$NIX_SYSTEM.test.run" ]

  run --separate-stderr "$FLOX_BIN" install hello --reference "$OWNER/test"
  assert_success

  assert [ ! -h "$FLOX_CACHE_DIR/run/$OWNER/$NIX_SYSTEM.test.dev" ]
  assert [ ! -h "$FLOX_CACHE_DIR/run/$OWNER/$NIX_SYSTEM.test.run" ]


}


# bats test_tags=install,remote,remote:install
@test "m1: install a package to a remote environment" {
  export _FLOX_USE_CATALOG_MOCK="$GENERATED_DATA/resolve/hello.yaml"
  make_empty_remote_env

  run "$FLOX_BIN" install hello --reference "$OWNER/test"
  assert_success
  assert_output --partial "environment '$OWNER/test' (local)"

  run --separate-stderr "$FLOX_BIN" list --name --reference "$OWNER/test"
  assert_success
  assert_output "hello"
}

# bats test_tags=uninstall,remote,remote:uninstall
@test "m2: uninstall a package from a remote environment" {
  export _FLOX_USE_CATALOG_MOCK="$GENERATED_DATA/resolve/emacs_vim.yaml"
  make_empty_remote_env

  "$FLOX_BIN" install emacs vim --reference "$OWNER/test"

  run "$FLOX_BIN" uninstall vim --reference "$OWNER/test"
  assert_success

  run --separate-stderr "$FLOX_BIN" list --name --reference "$OWNER/test"
  assert_success
  assert_output "emacs"
}

# bats test_tags=edit,remote,remote:edit
@test "m3: edit a package from a managed environment" {
  skip_x86_64_darwin_replay
  export _FLOX_USE_CATALOG_MOCK="$GENERATED_DATA/resolve/hello.yaml"
  make_empty_remote_env

  TMP_MANIFEST_PATH="$BATS_TEST_TMPDIR/manifest.toml"

  cat <<"EOF" >>"$TMP_MANIFEST_PATH"
version = 1

[install]
hello.pkg-path = "hello"
EOF

  run "$FLOX_BIN" edit -f "$TMP_MANIFEST_PATH" --reference "$OWNER/test"
  assert_success
  assert_output --partial "✔ Environment successfully updated."

  run --separate-stderr "$FLOX_BIN" list --name --reference "$OWNER/test"
  assert_success
  assert_output "hello"
}

# ---------------------------------------------------------------------------- #

# bats test_tags=remote,activate,remote:activate
@test "m9: activate works in remote environment" {
  export _FLOX_USE_CATALOG_MOCK="$GENERATED_DATA/resolve/hello.yaml"
  make_empty_remote_env
  "$FLOX_BIN" install hello --reference "$OWNER/test"

  export FLOX_CACHE_DIR="$(realpath $FLOX_CACHE_DIR)"
  run "$FLOX_BIN" activate --trust --reference "$OWNER/test" -c 'command -v hello'
  assert_success
  assert_output --partial "$FLOX_CACHE_DIR/remote/$OWNER/test/.flox/run/$NIX_SYSTEM.test-dev/bin/hello"
}

# Activating a pip-providing remote environment must not fail (or write
# anything) when the working directory has no `.flox` directory; pip.ini is
# written to the environment's own cache instead.
# bats test_tags=remote,activate,remote:activate:pip
@test "m9.1: 'activate --reference' works with pip when cwd has no .flox" {
  export _FLOX_USE_CATALOG_MOCK="$GENERATED_DATA/resolve/python311Packages.pip.yaml"
  make_empty_remote_env
  "$FLOX_BIN" install python311Packages.pip --reference "$OWNER/test"

  run "$FLOX_BIN" activate --trust --reference "$OWNER/test" -c 'if [ "$PIP_CONFIG_FILE" = "$FLOX_ENV_CACHE/pip.ini" ]; then echo "PIP_CONFIG_FILE is in FLOX_ENV_CACHE"; fi'
  assert_success
  assert_line "PIP_CONFIG_FILE is in FLOX_ENV_CACHE"
}

# We need to trust the remote environment before we can activate it.
# bats test_tags=remote,activate,trust,remote:activate:trust-required
@test "m10.0: 'activate --reference' fails if remote environment is not trusted" {
  make_empty_remote_env

  run "$FLOX_BIN" activate --reference "$OWNER/test"
  assert_failure
  assert_output --partial "The environment $OWNER/test is not trusted."
}

@test "m10.0: 'activate' fails if included remote environment is not trusted" {
  make_composer_with_remote_include

  run "$FLOX_BIN" activate -- true
  assert_failure
  assert_output --partial "The included environment $OWNER/test is not trusted."
}

# We can use the `--trust` flag to trust the environment temporarily.
# bats test_tags=remote,activate,trust,remote:activate:trust-option
@test "m10.1: 'activate --reference --trust' succeeds" {
  make_empty_remote_env

  run "$FLOX_BIN" activate --reference "$OWNER/test" --trust -- true
  assert_success
}

@test "m10.1: 'activate --trust' succeeds for included remote environment" {
  make_composer_with_remote_include

  run "$FLOX_BIN" activate --trust -- true
  assert_success
}

# We can use the `config to trust a specific remote environment.
# The `trust` flag is not required when activating a trusted environment.
# bats test_tags=remote,activate,trust,remote:activate:trust-config
@test "m10.2: 'activate --reference' succeeds if trusted by config" {
  make_empty_remote_env

  run "$FLOX_BIN" config --set "trusted_environments.$OWNER/test" "trust"
  run "$FLOX_BIN" activate --reference "$OWNER/test" -- true
  assert_success
}

@test "m10.2: 'activate' succeeds if included remote environment is trusted by config" {
  make_composer_with_remote_include

  run "$FLOX_BIN" config --set "trusted_environments.$OWNER/test" "trust"
  run "$FLOX_BIN" activate -- true
  assert_success
}

# bats test_tags=remote,activate,trust,remote:activate:trust-config
@test "m10.2: 'activate --reference' succeeds if trusted by config (case-sensitive)" {
  make_empty_remote_env CaseSensitive

  run "$FLOX_BIN" config --set "trusted_environments.$OWNER/CaseSensitive" "trust"
  run "$FLOX_BIN" activate --reference "$OWNER/CaseSensitive" -- true
  assert_success
}

# We can use the `config to trust a specific remote environment.
# The `trust` flag is not required when activating a trusted environment.
# bats test_tags=remote,activate,trust,remote:activate:deny-config
@test "m10.3: 'activate --reference' fails if denied by config, --trust overrides" {
  make_empty_remote_env

  run "$FLOX_BIN" config --set "trusted_environments.$OWNER/test" "deny"

  run "$FLOX_BIN" activate --reference "$OWNER/test" -- true
  assert_failure

  run "$FLOX_BIN" activate --reference "$OWNER/test" --trust -- true
  assert_success
}

@test "m10.0: 'activate' fails if included remote environment is denied by config, --trust overrides" {
  make_composer_with_remote_include

  run "$FLOX_BIN" config --set "trusted_environments.$OWNER/test" "deny"
  run "$FLOX_BIN" activate -- true
  assert_failure
  assert_output --partial "The included environment $OWNER/test is not trusted."

  run "$FLOX_BIN" activate --trust -- true
  assert_success
}

# bats test_tags=remote,activate,trust,remote:activate:trust-config
@test "m10.2: 'activate --reference' succeeds if owner org is trusted by wildcard config" {
  make_empty_remote_env

  run "$FLOX_BIN" config --set "trusted_environments.$OWNER/*" "trust"
  run "$FLOX_BIN" activate --reference "$OWNER/test" -- true
  assert_success
}


# bats test_tags=remote,activate,trust,remote:activate:trust-current-user
#
# If the remotely accessed environment is owned by the currently logged in user,
# we trust it automatically.
#
# flox reads the user handle from the auth token.
# The default floxhub test token has the user handle "test".
@test "m10.4: 'activate --reference' succeeds if owned by current user" {
  export OWNER="test"
  floxhub_setup "$OWNER"
  make_empty_remote_env

  run "$FLOX_BIN" activate --reference "$OWNER/test" -- true
  assert_success
}

# bats test_tags=remote,activate,trust,remote:activate:trust-current-user-expired
#
# Expired tokens should still preserve user identity for trust verification.
# An environment owned by the current user should be trusted even with an expired token.
#
# The expired token below has the user handle "test".
@test "m10.4.1: 'activate --reference' succeeds if owned by current user with expired token" {
  export OWNER="test"
  floxhub_setup "$OWNER"
  make_empty_remote_env

  # Use an expired token (exp: 2024-01-01T00:00:00+00:00, handle: "test")
  export FLOX_FLOXHUB_TOKEN="eyJ0eXAiOiJKV1QiLCJhbGciOiJIUzI1NiJ9.eyJodHRwczovL2Zsb3guZGV2L2hhbmRsZSI6InRlc3QiLCJleHAiOjE3MDQwNjM2MDB9.-5VCofPtmYQuvh21EV1nEJhTFV_URkRP0WFu4QDPFxY"

  # The logged-out warning should appear, but activation should succeed
  # because the user handle from the expired token matches the environment owner.
  run "$FLOX_BIN" activate --reference "$OWNER/test" -- true
  assert_success
  assert_output --partial "You are not logged in to FloxHub."
}

# bats test_tags=remote,activate,trust,remote:activate:trust-flox
#
# If the remotely accessed environment is owned by Flox,
# we trust it automatically.
#
# flox reads the user handle from the auth token.
# Here we set a floxhub token with the user handle "test".
@test "m10.5: 'activate --reference' succeeds if owned by Flox" {
  floxhub_setup "flox"
  OWNER=flox make_empty_remote_env

  run "$FLOX_BIN" activate --reference "flox/test" -- true
  assert_success
}

# ---------------------------------------------------------------------------- #

@test "sanity check upgrade works for remote environments" {
  skip "will be fixed by https://github.com/flox/flox/issues/1485"

  make_empty_remote_env

  _FLOX_USE_CATALOG_MOCK="$GENERATED_DATA/resolve/old_hello.yaml" \
    "$FLOX_BIN" install hello --reference "$OWNER/test"

  run "$FLOX_BIN" list --reference "$OWNER/test"
  assert_success
  assert_output --partial "2.0"

  _FLOX_USE_CATALOG_MOCK="$GENERATED_DATA/resolve/hello.yaml" \
    run "$FLOX_BIN" upgrade --reference "$OWNER/test"

  run "$FLOX_BIN" list --reference "$OWNER/test"
  assert_success
  assert_output --partial "2.12.1"

  assert_output --partial "Upgraded 'hello'"
}

# ---------------------------------------------------------------------------- #

# bats test_tags=remote,remote:not-found
@test "activate --reference fails on a nonexistent environment" {
  run "$FLOX_BIN" activate -r "$OWNER/i-dont-exist"
  assert_failure
  assert_output --partial "Environment not found in FloxHub."
}

# bats test_tags=remote,remote:not-found
@test "edit --reference fails on a nonexistent environment" {
  run "$FLOX_BIN" edit -r "$OWNER/i-dont-exist"
  assert_failure
  assert_output --partial "Environment not found in FloxHub."
}

# bats test_tags=remote,remote:not-found
@test "install --reference fails on a nonexistent environment" {
  run "$FLOX_BIN" install hello -r "$OWNER/i-dont-exist"
  assert_failure
  assert_output --partial "Environment not found in FloxHub."
}

# bats test_tags=remote,remote:not-found,remote:auth-required
@test "activate --reference hints at logging in when logged out" {
  unset FLOX_FLOXHUB_TOKEN # logout, effectively
  run "$FLOX_BIN" activate -r "$OWNER/i-dont-exist"
  assert_failure
  assert_output --partial "Environment not found in FloxHub."
  assert_output --partial "you may need to run 'flox auth login'"
}

# ---------------------------------------------------------------------------- #

# bats test_tags=remote,remote:auth-required,remote:auth-required:install
@test "'install --reference' fails if not authenticated" {
  unset FLOX_FLOXHUB_TOKEN # logout, effectively
  run "$FLOX_BIN" install hello --reference "$OWNER/test"
  assert_failure
  assert_output --partial "You are not logged in to FloxHub."
}

# bats test_tags=remote,remote:auth-required,remote:auth-required:uninstall
@test "'uninstall --reference' fails if not authenticated" {
  unset FLOX_FLOXHUB_TOKEN # logout, effectively
  run "$FLOX_BIN" uninstall hello --reference "$OWNER/test"
  assert_failure
  assert_output --partial "You are not logged in to FloxHub."
}

# bats test_tags=remote,remote:auth-required,remote:auth-required:edit
@test "'edit --reference' fails if not authenticated" {
  unset FLOX_FLOXHUB_TOKEN # logout, effectively
  run "$FLOX_BIN" edit --reference "$OWNER/test"
  assert_failure
  assert_output --partial "You are not logged in to FloxHub."
}

# bats test_tags=remote,remote:auth-required,remote:auth-required:upgrade
@test "'upgrade --reference' fails if not authenticated" {
  unset FLOX_FLOXHUB_TOKEN # logout, effectively
  run "$FLOX_BIN" upgrade hello --reference "$OWNER/test"
  assert_failure
  assert_output --partial "You are not logged in to FloxHub."
}

# bats test_tags=activate,activate:attach
@test "remote environments can attach" {
  project_setup
  export OWNER="owner"
  floxhub_setup "$OWNER"

  "$FLOX_BIN" init
  MANIFEST_CONTENTS="$(cat << "EOF"
    version = 1
    [hook]
    on-activate = """
      echo "sourcing hook.on-activate"
    """
EOF
  )"
  echo "$MANIFEST_CONTENTS" | "$FLOX_BIN" edit -f -
  "$FLOX_BIN" push --owner "$OWNER"

  mkfifo started
  # Will get cat'ed in teardown
  TEARDOWN_FIFO="$PROJECT_DIR/finished"
  mkfifo "$TEARDOWN_FIFO"

  ensure_remote_environment_built "$OWNER/test"
  _FLOX_TESTING_NO_BUILD=true "$FLOX_BIN" activate --trust -r "$OWNER/test" -- bash -c "echo > started && echo > \"$TEARDOWN_FIFO\"" >> output 2>&1 3>&- &
  timeout 8 cat started
  run cat output
  assert_success
  assert_output --partial "sourcing hook.on-activate"


  run "$FLOX_BIN" activate --trust -r "$OWNER/test" -- true
  assert_success
  refute_output --partial "sourcing hook.on-activate"
}

# bats test_tags=activate,activate:attach
@test "activating a remote environment doesn't create a writable instance" {
  project_setup
  export OWNER="owner"
  floxhub_setup "$OWNER"

  "$FLOX_BIN" init
  MANIFEST_CONTENTS="$(cat << "EOF"
    version = 1
EOF
  )"
  echo "$MANIFEST_CONTENTS" | "$FLOX_BIN" edit -f -
  "$FLOX_BIN" push --owner "$OWNER"

  ensure_remote_environment_built "$OWNER/test"
  _FLOX_TESTING_NO_WRITABLE=true "$FLOX_BIN" activate --trust -r "$OWNER/test" -- true
}

# bats test_tags=hermetic,remote,remote:envs
# Regression test for DEV-337: activating a remote environment must not cause
# the backing cache checkout to appear as an inactive managed environment in
# `flox envs` output.
@test "activated remote env appears once under Active, not under Inactive" {
  make_empty_remote_env

  export FLOX_CACHE_DIR="$(realpath $FLOX_CACHE_DIR)"

  # Capture `flox envs` output from inside the activated remote environment.
  # The `-c` command is executed with _FLOX_ACTIVE_ENVIRONMENTS set, so
  # `flox envs` sees the remote as active.
  run "$FLOX_BIN" activate --trust --reference "$OWNER/test" \
    -c "$FLOX_BIN envs"
  assert_success

  # The remote must appear in the Active section.
  assert_output --partial "Active environments:"
  assert_output --partial "$OWNER/test"

  # The cache checkout path must not appear anywhere — it must not leak into
  # the Inactive section as a second entry for the same environment.
  refute_output --partial "$FLOX_CACHE_DIR/remote/$OWNER/test"
}

@test "force pull warns when undoing a switch without discarding generation IDs" {
  make_empty_remote_env
  "$FLOX_BIN" pull owner/test
  printf 'version = 1\n# published\n' | "$FLOX_BIN" edit -f -
  "$FLOX_BIN" push
  "$FLOX_BIN" generations switch 1
  run "$FLOX_BIN" pull --force
  assert_success
  assert_output --partial "Discarded unpushed local changes."
  grep -q 'published' .flox/env/manifest.toml

  run "$FLOX_BIN" pull --force
  assert_success
  refute_output --partial "Discarded"
}

@test "force pull still resets when the common ancestor lookup fails" {
  make_empty_remote_env
  "$FLOX_BIN" pull owner/test
  cp .flox/env/manifest.toml original
  printf 'version = 1\n# draft\n' | "$FLOX_BIN" edit -f -

  export REAL_GIT="$(command -v git)"
  export GIT_PKG="$BATS_TEST_TMPDIR/git-wrapper"
  mkdir -p "$GIT_PKG/bin"
  cat >"$GIT_PKG/bin/git" <<'EOF'
#!/usr/bin/env bash
if [[ " $* " == *" merge-base "* && " $* " != *" --is-ancestor "* ]]; then
  exit 128
fi
exec "$REAL_GIT" "$@"
EOF
  chmod +x "$GIT_PKG/bin/git"

  run "$FLOX_BIN" pull --force
  assert_success
  assert_output --partial "Discarded unpushed local changes."
  cmp original .flox/env/manifest.toml
}

@test "force pull resets unpublished remote generations" {
  make_empty_remote_env
  "$FLOX_BIN" pull owner/test
  cp .flox/env/manifest.toml original
  printf 'version = 1\n# draft\n' | "$FLOX_BIN" edit -r owner/test -f -
  "$FLOX_BIN" pull -r owner/test
  printf 'version = 1\n# another draft\n' | "$FLOX_BIN" edit -r owner/test -f -
  run "$FLOX_BIN" pull -r owner/test --force
  assert_success
  assert_output --partial "Discarded local generations 2, 3."
  run "$FLOX_BIN" edit -r owner/test -f original
  assert_success
  assert_output --partial "No changes made"
}

@test "force pull restores the linked directory manifest and lock" {
  make_empty_remote_env
  "$FLOX_BIN" pull owner/test
  cp .flox/env/manifest.toml original
  cp .flox/env/manifest.lock original.lock
  printf 'version = 1\n# draft\n' | "$FLOX_BIN" edit -f -
  run "$FLOX_BIN" pull --force
  assert_success
  assert_output --partial "Discarded local generation 2."
  cmp original .flox/env/manifest.toml
  cmp original.lock .flox/env/manifest.lock
}

@test "generation changes confirm success before suggesting a push" {
  make_empty_remote_env
  "$FLOX_BIN" pull owner/test
  printf 'version = 1\n# second generation\n' | "$FLOX_BIN" edit -f -

  run "$FLOX_BIN" generations switch 1
  assert_success
  assert_output --regexp "Switched to generation 1.*Changes to owner/test are local.*Run 'flox push'"

  run "$FLOX_BIN" generations rollback
  assert_success
  assert_output --regexp "Switched to generation 2.*Changes to owner/test are local.*Run 'flox push'"
}

@test "only a linked directory edit names its local copy and suggests push" {
  make_empty_remote_env
  "$FLOX_BIN" pull owner/test
  printf 'version = 1\n# local\n' >draft.toml
  run "$FLOX_BIN" edit -f draft.toml
  assert_success
  assert_output --partial "Changes to owner/test are local to '$(pwd -P)'."
  assert_output --partial "Run 'flox push'"
  run "$FLOX_BIN" edit -f draft.toml
  assert_success
  refute_output --partial "are local to"
  run "$FLOX_BIN" edit -r owner/test -f draft.toml
  assert_success
  refute_output --partial "are local to"
}

reject_updates() {
  cat >"$FLOXHUB_FLOXMETA_DIR/hooks/pre-receive" <<'EOF'
#!/usr/bin/env bash
echo "aarch64-linux: cannot build package" >&2
exit 1
EOF
  chmod +x "$FLOXHUB_FLOXMETA_DIR/hooks/pre-receive"
}

@test "a refused explicit push keeps the complete local batch" {
  make_empty_remote_env
  local original
  original=$(git -C "$FLOXHUB_FLOXMETA_DIR" rev-parse test)
  for n in 2 3 4; do
    printf 'version = 1\n# draft %s\n' "$n" | "$FLOX_BIN" edit -r owner/test -f -
  done
  reject_updates
  run "$FLOX_BIN" push -r owner/test
  assert_failure
  assert_output --partial "aarch64-linux: cannot build package"
  assert_equal "$(git -C "$FLOXHUB_FLOXMETA_DIR" rev-parse test)" "$original"
  chmod -x "$FLOXHUB_FLOXMETA_DIR/hooks/pre-receive"
  "$FLOX_BIN" push -r owner/test
  assert_equal "$(git -C "$FLOXHUB_FLOXMETA_DIR" rev-list --count "$original..test")" 3
}

@test "a refused explicit push without a reason gives one actionable message" {
  make_empty_remote_env
  printf 'version = 1\n# draft\n' | "$FLOX_BIN" edit -r owner/test -f -
  printf '#!/usr/bin/env bash\nexit 1\n' >"$FLOXHUB_FLOXMETA_DIR/hooks/pre-receive"
  chmod +x "$FLOXHUB_FLOXMETA_DIR/hooks/pre-receive"
  run "$FLOX_BIN" push -r owner/test
  assert_failure
  assert_output --partial "FloxHub rejected the push without giving a reason."
  assert_output --partial "Ask your FloxHub administrator to check the server logs."
  refute_output --partial "Correct the problem"
}

# Intercept only the upstream submission and its confirming fetch.
intercept_push() {
  export PUSH_SCENARIO="$1"
  export REAL_SYNC_GIT="$(command -v git)"
  export GIT_PKG="$BATS_TEST_TMPDIR/git-wrapper"
  export PUSH_LOG="$BATS_TEST_TMPDIR/push-log"
  mkdir -p "$GIT_PKG/bin"
  cat >"$GIT_PKG/bin/git" <<'EOF'
#!/usr/bin/env bash
if [[ " $* " == *" push --porcelain dynamicorigin "* ]]; then
  echo push >>"$PUSH_LOG"
  case "$PUSH_SCENARIO" in
    edit)
      printf 'version = 1\n# newer draft\n' | "$FLOX_BIN" edit -d "$PROJECT_DIR" -f - >&2 || exit 1
      ;;
    unreachable)
      echo "fatal: unable to access 'https://example.invalid/': Could not resolve host: example.invalid" >&2
      exit 128
      ;;
    lose-reply)
      if [[ "$DROP_BEFORE" != 1 ]]; then
        "$REAL_SYNC_GIT" "$@" >/dev/null 2>&1
      fi
      exit 128
      ;;
  esac
fi
if [[ "$PUSH_SCENARIO" == fail-restore && -f "$PUSH_LOG" && " $* " == *" update-ref "* ]]; then
  exit 128
fi
if [[ "$PUSH_SCENARIO" == fail-fetch && -f "$PUSH_LOG" && " $* " == *" fetch dynamicorigin "* ]]; then
  exit 128
fi
exec "$REAL_SYNC_GIT" "$@"
EOF
  chmod +x "$GIT_PKG/bin/git"
}

lose_push_reply() {
  intercept_push lose-reply
}

@test "a concurrent edit stays local while the submitted revision is confirmed" {
  make_empty_remote_env
  "$FLOX_BIN" pull owner/test
  printf 'version = 1\n# submitted\n' | "$FLOX_BIN" edit -f -
  local submitted newer
  submitted=$(jq -er .local_rev .flox/env.lock)
  intercept_push edit
  run "$FLOX_BIN" push
  assert_success
  assert_equal "$(cat "$PUSH_LOG")" push
  assert_equal "$(git -C "$FLOXHUB_FLOXMETA_DIR" rev-parse test)" "$submitted"
  assert_equal "$(jq -er .rev .flox/env.lock)" "$submitted"
  newer=$(jq -er .local_rev .flox/env.lock)
  grep '# newer draft' .flox/env/manifest.toml
  unset GIT_PKG
  "$FLOX_BIN" push
  assert_equal "$(git -C "$FLOXHUB_FLOXMETA_DIR" rev-parse test)" "$newer"
}

@test "an accepted push reports a failed refresh without suggesting another push" {
  make_empty_remote_env
  printf 'version = 1\n# submitted\n' | "$FLOX_BIN" edit -r owner/test -f -
  intercept_push fail-fetch
  run "$FLOX_BIN" push -r owner/test
  assert_failure
  assert_output --partial "FloxHub accepted the push"
  assert_output --partial "Pull the latest changes"
  refute_output --partial "Could not confirm"
  assert_equal "$(cat "$PUSH_LOG")" push
  git -C "$FLOXHUB_FLOXMETA_DIR" show test:2/env/manifest.toml | grep '# submitted'
}

@test "a connection failure before submission keeps the draft for a later push" {
  make_empty_remote_env
  printf 'version = 1\n# draft\n' | "$FLOX_BIN" edit -r owner/test -f -
  intercept_push unreachable
  run "$FLOX_BIN" push -r owner/test
  assert_failure
  assert_output --partial "Could not connect to FloxHub."
  refute_output --partial "Could not confirm"
  unset GIT_PKG
  "$FLOX_BIN" push -r owner/test
  git -C "$FLOXHUB_FLOXMETA_DIR" show test:2/env/manifest.toml | grep '# draft'
}

@test "a lost push response is confirmed without resubmitting" {
  make_empty_remote_env
  printf 'version = 1\n# draft\n' | "$FLOX_BIN" edit -r owner/test -f -
  lose_push_reply
  run "$FLOX_BIN" push -r owner/test
  assert_success
  assert_equal "$(cat "$PUSH_LOG")" push
  git -C "$FLOXHUB_FLOXMETA_DIR" show test:2/env/manifest.toml | grep '# draft'
}

@test "an unconfirmed push keeps the unpublished draft" {
  make_empty_remote_env
  printf 'version = 1\n# draft\n' | "$FLOX_BIN" edit -r owner/test -f -
  lose_push_reply
  export DROP_BEFORE=1
  run "$FLOX_BIN" push -r owner/test
  assert_failure
  assert_output --partial "Could not confirm"
  assert_output --partial "Check the environment on FloxHub for your changes before retrying."
  assert_equal "$(cat "$PUSH_LOG")" push
  unset GIT_PKG
  "$FLOX_BIN" push -r owner/test
  git -C "$FLOXHUB_FLOXMETA_DIR" show test:2/env/manifest.toml | grep '# draft'
}

@test "remote sync leaves local drafts alone until explicit push" {
  make_empty_remote_env
  export FLOX_REMOTE_SYNC=true
  local original
  original=$(git -C "$FLOXHUB_FLOXMETA_DIR" rev-parse test)
  printf 'version = 1\n# draft\n' | "$FLOX_BIN" edit --local -r owner/test -f -
  run "$FLOX_BIN" edit -r owner/test -f - <<<"version = 1"
  assert_failure
  assert_output --partial "Unpublished changes"
  assert_equal "$(git -C "$FLOXHUB_FLOXMETA_DIR" rev-parse test)" "$original"
  "$FLOX_BIN" push -r owner/test
  git -C "$FLOXHUB_FLOXMETA_DIR" show test:2/env/manifest.toml | grep draft
}

@test "remote sync saves a refused interactive edit for retry" {
  make_empty_remote_env
  export FLOX_REMOTE_SYNC=true
  reject_updates
  export EDITOR="$PWD/editor"
  export VISUAL="$EDITOR"
  printf 'version = 1\n\n# exact edit\n# another line\n' >proposal.toml
  cat >editor <<'EOF'
#!/usr/bin/env bash
cp proposal.toml "$1"
EOF
  chmod +x editor
  require_expect
  run expect -c '
    set timeout 30
    spawn $env(FLOX_BIN) edit -r owner/test
    expect eof
    exit [lindex [wait] 3]
  '
  assert_failure
  assert_output --partial "aarch64-linux: cannot build package"
  assert_output --partial "Undid the local change."
  assert_output --partial "Delete this file when you no longer need it."
  assert_output --partial "flox edit -r owner/test -f"
  local saved
  saved=$(find "$FLOX_CACHE_DIR" -maxdepth 1 -name 'manifest-*.toml')
  cmp proposal.toml "$saved"
  assert_output --partial "$saved"
  chmod -x "$FLOXHUB_FLOXMETA_DIR/hooks/pre-receive"
  "$FLOX_BIN" edit -r owner/test -f "$saved"
  git -C "$FLOXHUB_FLOXMETA_DIR" show test:2/env/manifest.toml | grep 'exact edit'
}

@test "remote sync retries a refused install and publishes upgrade and uninstall" {
  make_empty_remote_env
  export FLOX_REMOTE_SYNC=true
  export _FLOX_USE_CATALOG_MOCK="$GENERATED_DATA/resolve/old_hello.yaml"
  reject_updates
  run "$FLOX_BIN" install -r owner/test hello
  assert_failure
  assert_output --partial "aarch64-linux: cannot build package"
  assert_output --partial "Undid the local change."
  assert_output --partial "run the command again."
  chmod -x "$FLOXHUB_FLOXMETA_DIR/hooks/pre-receive"
  "$FLOX_BIN" install -r owner/test hello
  export _FLOX_USE_CATALOG_MOCK="$GENERATED_DATA/resolve/hello.yaml"
  "$FLOX_BIN" upgrade -r owner/test
  export _FLOX_USE_CATALOG_MOCK="$GENERATED_DATA/empty.yaml"
  "$FLOX_BIN" uninstall -r owner/test hello
  assert_equal "$(git -C "$FLOXHUB_FLOXMETA_DIR" show test:metadata.json | jq -r .total_generations)" 4
}

@test "remote sync fetches upstream before editing and uses the current generation" {
  make_empty_remote_env
  export FLOX_REMOTE_SYNC=true
  "$FLOX_BIN" pull -r owner/test
  "$FLOX_BIN" pull owner/test
  printf 'version = 1\n# upstream\n' | "$FLOX_BIN" edit -f -
  "$FLOX_BIN" push
  # Model a server that accepts a generation then records the previous live
  # generation as current in a descendant commit.
  cat >"$FLOXHUB_FLOXMETA_DIR/hooks/post-receive" <<'EOF'
#!/usr/bin/env bash
set -eu
read -r old new ref
export GIT_INDEX_FILE="$PWD/hook-index"
git read-tree "$new"
blob=$(git show "$new:metadata.json" | jq '.history += [(.history[-1] |
    .kind = "switch_generation" | .previous_generation = .current_generation | .current_generation = "2")]' | git hash-object -w --stdin)
git update-index --add --cacheinfo "100644,$blob,metadata.json"
git update-ref "$ref" "$(git commit-tree "$(git write-tree)" -p "$new" -m 'keep previous generation current')" "$new"
EOF
  chmod +x "$FLOXHUB_FLOXMETA_DIR/hooks/post-receive"
  printf 'version = 1\n# pending\n' >pending.toml
  run "$FLOX_BIN" edit -r owner/test -f pending.toml
  assert_success
  assert_output --partial "accepted generation 3"
  assert_output --partial "Generation 2 is current"
  local cached="$FLOX_CACHE_DIR/remote/owner/test/.flox"
  assert_equal "$(jq -r .rev "$cached/env.lock")" "$(git -C "$FLOXHUB_FLOXMETA_DIR" rev-parse test)"
  grep upstream "$cached/env/manifest.toml"
  # Activation must use the cached current render, even if the server disappears.
  mv "$FLOXHUB_FLOXMETA_DIR" "$FLOXHUB_FLOXMETA_DIR.offline"
  _FLOX_TESTING_NO_BUILD=true run "$FLOX_BIN" activate --trust -r owner/test -- true
  assert_success
  mv "$FLOXHUB_FLOXMETA_DIR.offline" "$FLOXHUB_FLOXMETA_DIR"
  chmod -x "$FLOXHUB_FLOXMETA_DIR/hooks/post-receive"
  printf 'version = 1\n# fresh\n' | "$FLOX_BIN" edit -r owner/test -f -
  git -C "$FLOXHUB_FLOXMETA_DIR" show test:3/env/manifest.toml | grep pending
  git -C "$FLOXHUB_FLOXMETA_DIR" show test:4/env/manifest.toml | grep fresh
  mv "$FLOXHUB_FLOXMETA_DIR" "$FLOXHUB_FLOXMETA_DIR.offline"
  run "$FLOX_BIN" edit -r owner/test -f pending.toml
  assert_failure
  grep fresh "$cached/env/manifest.toml"
}

@test "remote sync leaves a disconnected automatic edit available to push" {
  make_empty_remote_env
  export FLOX_REMOTE_SYNC=true DROP_BEFORE=1
  lose_push_reply
  run "$FLOX_BIN" edit -r owner/test -f - <<'EOF'
version = 1
# disconnected
EOF
  assert_failure
  assert_output --partial "Could not confirm"
  assert_output --partial "flox push -r owner/test"
  refute_output --partial "flox edit -r owner/test -f"
  refute_output --partial "Undid the local change."
  assert_equal "$(cat "$PUSH_LOG")" push
  unset GIT_PKG
  "$FLOX_BIN" push -r owner/test
  git -C "$FLOXHUB_FLOXMETA_DIR" show test:2/env/manifest.toml | grep disconnected
}

@test "remote sync reports both rejection and a failed restore" {
  make_empty_remote_env
  export FLOX_REMOTE_SYNC=true
  reject_updates
  intercept_push fail-restore
  run "$FLOX_BIN" edit -r owner/test -f - <<'EOF'
version = 1
# save me
EOF
  assert_failure
  assert_output --partial "aarch64-linux: cannot build package"
  assert_output --partial "Could not restore the local environment"
  refute_output --partial "Undid the local change."
  refute_output --partial "flox edit -r owner/test -f"
  grep 'save me' "$FLOX_CACHE_DIR"/manifest-*.toml
}

@test "remote sync suggests a pull when only the refresh failed" {
  make_empty_remote_env
  export FLOX_REMOTE_SYNC=true
  intercept_push fail-fetch
  run "$FLOX_BIN" edit -r owner/test -f - <<'EOF'
version = 1
# accepted
EOF
  assert_failure
  assert_output --partial "FloxHub accepted the push"
  assert_output --partial "flox pull -r owner/test"
  refute_output --partial "flox edit -r owner/test -f"
  refute_output --partial "flox push -r owner/test"
  git -C "$FLOXHUB_FLOXMETA_DIR" show test:2/env/manifest.toml | grep accepted
}

@test "remote sync does not publish directory changes or unchanged edits" {
  make_empty_remote_env
  export FLOX_REMOTE_SYNC=true
  "$FLOX_BIN" pull owner/test
  local original
  original=$(git -C "$FLOXHUB_FLOXMETA_DIR" rev-parse test)
  "$FLOX_BIN" edit -r owner/test -f .flox/env/manifest.toml
  printf 'version = 1\n# directory\n' | "$FLOX_BIN" edit -f -
  assert_equal "$(git -C "$FLOXHUB_FLOXMETA_DIR" rev-parse test)" "$original"
}

@test "remote sync deployment setting can be overridden per command" {
  make_empty_remote_env
  export FLOX_SYSTEM_CONFIG_DIR="$BATS_TEST_TMPDIR/site"
  mkdir -p "$FLOX_SYSTEM_CONFIG_DIR"
  echo 'remote_sync = true' >"$FLOX_SYSTEM_CONFIG_DIR/flox.toml"
  printf 'version = 1\n# auto\n' | "$FLOX_BIN" edit -r owner/test -f -
  git -C "$FLOXHUB_FLOXMETA_DIR" show test:2/env/manifest.toml | grep auto
  printf 'version = 1\n# manual\n' | "$FLOX_BIN" edit --local -r owner/test -f -
  assert_equal "$(git -C "$FLOXHUB_FLOXMETA_DIR" show test:metadata.json | jq -r .total_generations)" 2
}

@test "remote sync keeps a concurrent upstream edit when the local editor closes" {
  make_empty_remote_env
  export FLOX_REMOTE_SYNC=true
  "$FLOX_BIN" pull owner/test
  export EDITOR="$PWD/editor"
  export VISUAL="$EDITOR"
  cat >editor <<'EOF'
#!/usr/bin/env bash
set -e
printf 'version = 1\n# concurrent writer\n' | "$FLOX_BIN" edit -f -
"$FLOX_BIN" push
printf 'version = 1\n# local edit\n' >"$1"
EOF
  chmod +x editor
  require_expect
  run expect -c '
    set timeout 30
    spawn $env(FLOX_BIN) edit -r owner/test
    expect eof
    exit [lindex [wait] 3]
  '
  assert_failure
  assert_output --partial "environment changed on FloxHub"
  assert_output --partial "flox pull -r owner/test"
  assert_output --partial "flox edit -r owner/test"
  assert_output --partial "merge your saved edits"
  refute_output --partial "flox edit -r owner/test -f"
  git -C "$FLOXHUB_FLOXMETA_DIR" show test:2/env/manifest.toml | grep 'concurrent writer'
  grep 'local edit' "$FLOX_CACHE_DIR"/manifest-*.toml
  "$FLOX_BIN" pull -r owner/test
  cat >editor <<'EOF'
#!/usr/bin/env bash
grep 'local edit' "$FLOX_CACHE_DIR"/manifest-*.toml >>"$1"
EOF
  run expect -c '
    set timeout 30
    spawn $env(FLOX_BIN) edit -r owner/test
    expect eof
    exit [lindex [wait] 3]
  '
  assert_success
  git -C "$FLOXHUB_FLOXMETA_DIR" show test:3/env/manifest.toml | grep 'concurrent writer'
  git -C "$FLOXHUB_FLOXMETA_DIR" show test:3/env/manifest.toml | grep 'local edit'
}
