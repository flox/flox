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

# bats test_tags=hermetic,remote,remote:push
@test "remote push reports a server refusal and keeps the explicit draft for retry" {
  make_empty_remote_env
  local hook="$FLOXHUB_FLOXMETA_DIR/hooks/pre-receive"
  local lock="$FLOX_CACHE_DIR/remote/$OWNER/test/.flox/env.lock"
  local before
  before=$(git -C "$FLOXHUB_FLOXMETA_DIR" rev-parse refs/heads/test)
  with_latest_schema $'[vars]\nMESSAGE = "first"\nOTHER = "second"' >draft.toml
  "$FLOX_BIN" edit -r "$OWNER/test" -f draft.toml
  local candidate
  candidate=$(jq -er .local_rev "$lock")

  cat >"$hook" <<'EOF'
#!/usr/bin/env bash
echo "Environment is locked by another editor." >&2
exit 1
EOF
  chmod +x "$hook"
  run "$FLOX_BIN" push -r "$OWNER/test"
  assert_failure
  assert_output --partial "FloxHub rejected the push."
  assert_output --partial "Environment is locked by another editor."
  assert_equal "$(git -C "$FLOXHUB_FLOXMETA_DIR" rev-parse refs/heads/test)" "$before"
  assert_equal "$(jq -r .local_rev "$lock")" "$candidate"

  chmod -x "$hook"
  "$FLOX_BIN" push -r "$OWNER/test"
  assert_equal "$(git -C "$FLOXHUB_FLOXMETA_DIR" rev-parse refs/heads/test)" "$candidate"
  jq -e --arg rev "$candidate" '.rev == $rev and .local_rev == null' "$lock"
}

# Suppress the client's push response, optionally after the server accepted it.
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

# bats test_tags=install,remote,remote:push
@test "remote push confirms a lost response against the exact upstream revision" {
  make_empty_remote_env
  _FLOX_USE_CATALOG_MOCK="$GENERATED_DATA/resolve/hello.yaml" \
    "$FLOX_BIN" install hello -r "$OWNER/test"
  local lock="$FLOX_CACHE_DIR/remote/$OWNER/test/.flox/env.lock"
  local candidate
  candidate=$(jq -er .local_rev "$lock")
  lose_push_response

  export PUBLISH=no
  run "$FLOX_BIN" push -r "$OWNER/test"
  assert_failure
  assert_output --partial "Could not confirm whether FloxHub accepted the push"
  assert_equal "$(jq -r .local_rev "$lock")" "$candidate"

  export PUBLISH=yes
  run "$FLOX_BIN" push -r "$OWNER/test"
  assert_success
  assert_equal "$(git -C "$FLOXHUB_FLOXMETA_DIR" rev-parse refs/heads/test)" "$candidate"
  jq -e --arg rev "$candidate" '.rev == $rev and .local_rev == null' "$lock"
}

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

# bats test_tags=remote,activate,remote:activate
@test "cached remote activation works offline and does not wait for a stalled fetch" {
  make_empty_remote_env
  local ref="$OWNER/test"
  _FLOX_USE_CATALOG_MOCK="$GENERATED_DATA/resolve/hello.yaml" \
    "$FLOX_BIN" install hello -r "$ref"

  local repo="$FLOX_DATA_DIR/meta/$OWNER"
  git -C "$repo" config remote.dynamicorigin.uploadpack false
  run "$FLOX_BIN" list -r "$ref" --upstream
  assert_failure
  run "$FLOX_BIN" activate --trust -r "$ref" -c 'hello'
  assert_success
  assert_line "Hello, world!"

  # Even a fetch whose errors are ignored must not block activation.
  local stalled="$BATS_TEST_TMPDIR/stalled-upload-pack"
  printf '#!/usr/bin/env bash\nsleep 30\n' >"$stalled"
  chmod +x "$stalled"
  git -C "$repo" config remote.dynamicorigin.uploadpack "$stalled"
  run timeout 15 "$FLOX_BIN" activate --trust -r "$ref" -c 'hello'
  assert_success
  assert_line "Hello, world!"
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

# bats test_tags=upgrade,remote,remote:push
@test "an explicit push publishes the upgraded remote generation" {
  make_empty_remote_env
  local ref="$OWNER/test"
  _FLOX_USE_CATALOG_MOCK="$GENERATED_DATA/resolve/old_hello.yaml" \
    "$FLOX_BIN" install hello -r "$ref"
  "$FLOX_BIN" push -r "$ref"

  local old new
  old=$("$FLOX_BIN" list -r "$ref" --upstream)
  _FLOX_USE_CATALOG_MOCK="$GENERATED_DATA/resolve/hello.yaml" \
    "$FLOX_BIN" upgrade -r "$ref"
  new=$("$FLOX_BIN" list -r "$ref")
  assert_not_equal "$new" "$old"
  assert_equal "$("$FLOX_BIN" list -r "$ref" --upstream)" "$old"

  "$FLOX_BIN" push -r "$ref"
  assert_equal "$("$FLOX_BIN" list -r "$ref" --upstream)" "$new"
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
