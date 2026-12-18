#! /usr/bin/env bats
# -*- mode: bats; -*-
# ============================================================================ #
#
# Test flox edit
#
# ---------------------------------------------------------------------------- #

load test_support.bash
# bats file_tags=edit

# ---------------------------------------------------------------------------- #

setup_file() {
  common_file_setup
  # An empty recording that is not a catch-all, so the replay server answers
  # the default-systems request itself while locking.
  export _FLOX_USE_CATALOG_MOCK="$MANUALLY_GENERATED/store/empty.yaml"
}

teardown_file() {
  unset _FLOX_USE_CATALOG_MOCK
  common_file_teardown
}

# Helpers for project based tests.

project_setup() {
  export PROJECT_NAME="test"
  export PROJECT_DIR="${BATS_TEST_TMPDIR?}/$PROJECT_NAME"
  export MANIFEST_PATH="$PROJECT_DIR/.flox/env/manifest.toml"
  export TMP_MANIFEST_PATH="${BATS_TEST_TMPDIR}/manifest.toml"
  export EXTERNAL_MANIFEST_PATH="${TESTS_DIR}/edit/manifest.toml"

  export Hello_HOOK=$(
    cat << EOF
[hook]
on-activate = """
  echo "Welcome to your flox environment!";
"""
EOF
  )

  rm -rf "$PROJECT_DIR"
  mkdir -p "$PROJECT_DIR"
  pushd "$PROJECT_DIR" > /dev/null || return
}

project_teardown() {
  popd > /dev/null || return
  rm -rf "${PROJECT_DIR?}"
  rm -f "${TMP_MANIFEST_PATH?}"
  unset PROJECT_DIR
  unset MANIFEST_PATH
  unset TMP_MANIFEST_PATH
}

# ---------------------------------------------------------------------------- #

setup() {
  common_test_setup
  setup_isolated_flox
  project_setup
}
teardown() {
  project_teardown
  common_test_teardown
}

# ---------------------------------------------------------------------------- #

check_manifest_unchanged() {
  current_contents=$(cat "$MANIFEST_PATH")
  [[ $current_contents == "$ORIGINAL_MANIFEST_CONTENTS" ]]
}

check_manifest_updated() {
  current_contents=$(cat "$MANIFEST_PATH")
  [[ $current_contents == "$NEW_MANIFEST_CONTENTS" ]]
}

# ---------------------------------------------------------------------------- #

@test "'flox edit' confirms successful edit" {
  skip_x86_64_darwin_replay
  "$FLOX_BIN" init
  cp "$MANIFEST_PATH" "$TMP_MANIFEST_PATH"
  cat << "EOF" > "$TMP_MANIFEST_PATH"
version = 1
[install]
hello.pkg-path = "hello"
EOF

  _FLOX_USE_CATALOG_MOCK="$GENERATED_DATA/resolve/hello.yaml" \
    run "$FLOX_BIN" edit -f "$TMP_MANIFEST_PATH"
  assert_success
  assert_output --partial "✔ Environment successfully updated."
}

@test "'flox edit' warns when implicit default systems change on re-lock" {
  skip_x86_64_darwin_replay

  "$FLOX_BIN" init
  cp "$MANUALLY_GENERATED"/hello_before_three_system_relock/manifest.{toml,lock} \
    "$PROJECT_DIR/.flox/env"
  cp "$MANUALLY_GENERATED/hello_before_three_system_relock/manifest.toml" \
    "$TMP_MANIFEST_PATH"
  # Files copied from the store are read-only
  chmod +w "$TMP_MANIFEST_PATH"
  tomlq --in-place --toml-output \
    '.install.curl."pkg-path" = "curl"' "$TMP_MANIFEST_PATH"

  _FLOX_USE_CATALOG_MOCK="$GENERATED_DATA/resolve/curl_three_systems_after_hello.yaml" \
    run "$FLOX_BIN" edit -f "$TMP_MANIFEST_PATH"
  assert_success
  assert_output --partial "! packages have been removed from lockfile for 'x86_64-darwin'"
  assert_output --partial "Flox no longer supports 'x86_64-darwin'"
}

# ---------------------------------------------------------------------------- #

# bats test_tags=edit:manifest:file
@test "'flox edit' accepts contents via filename" {
  skip_x86_64_darwin_replay
  NEW_MANIFEST_CONTENTS="$(cat "$EXTERNAL_MANIFEST_PATH")"
  "$FLOX_BIN" init

  _FLOX_USE_CATALOG_MOCK="$GENERATED_DATA/resolve/hello.yaml" \
    run "$FLOX_BIN" edit -f "$EXTERNAL_MANIFEST_PATH"
  assert_success

  WRITTEN="$(cat "$MANIFEST_PATH")"
  assert_equal "$WRITTEN" "$NEW_MANIFEST_CONTENTS"
}

# ---------------------------------------------------------------------------- #

# bats test_tags=edit:manifest:stdin
@test "'flox edit' accepts contents via pipe to stdin" {
  skip_x86_64_darwin_replay
  NEW_MANIFEST_CONTENTS="$(cat "$EXTERNAL_MANIFEST_PATH")"
  "$FLOX_BIN" init

  export _FLOX_USE_CATALOG_MOCK="$GENERATED_DATA/resolve/hello.yaml"
  run sh -c "cat ${EXTERNAL_MANIFEST_PATH} | ${FLOX_BIN} edit -f -"
  assert_success
  # Get the contents as they appear in the actual manifest after the operation
  WRITTEN="$(cat "$MANIFEST_PATH")"
  # Assert that it's the same as the contents we supplied
  assert_equal "$WRITTEN" "$NEW_MANIFEST_CONTENTS"
}

# ---------------------------------------------------------------------------- #

# bats test_tags=edit:manifest:file:invalid
@test "'flox edit' fails with invalid contents supplied via filename" {

  "$FLOX_BIN" init
  ORIGINAL_MANIFEST_CONTENTS="$(cat "$MANIFEST_PATH")" # for check_manifest_unchanged

  cat "$EXTERNAL_MANIFEST_PATH" > ./manifest.toml
  echo "foo = ;" > ./manifest.toml

  RUST_BACKTRACE=0 run "$FLOX_BIN" edit -f ./manifest.toml
  assert_failure
  assert_output --partial - <<'EOF'
✘ ERROR: Failed to parse manifest:

TOML parse error at line 1, column 7
  |
1 | foo = ;
  |       ^
string values must be quoted, expected literal string
EOF

  run check_manifest_unchanged
  assert_success
}

# ---------------------------------------------------------------------------- #
# bats test_tags=edit:manifest:stdin:invalid
@test "'flox edit' fails with invalid contents supplied via stdin" {

  "$FLOX_BIN" init
  ORIGINAL_MANIFEST_CONTENTS="$(cat "$MANIFEST_PATH")" # for check_manifest_unchanged

  RUST_BACKTRACE=0 run sh -c "echo 'foo = ;' | ${FLOX_BIN} edit -f -"
  assert_failure
  assert_output --partial - <<'EOF'
✘ ERROR: Failed to parse manifest:

TOML parse error at line 1, column 7
  |
1 | foo = ;
  |       ^
string values must be quoted, expected literal string
EOF

  run check_manifest_unchanged
  assert_success
}

# ---------------------------------------------------------------------------- #

# The suggestions are the ones 'flox install' prints,
# see "resolution message: single package not found, with curation" in install.bats.
# bats test_tags=edit:manifest:unknown-package:suggestions
@test "'flox edit' suggests alternatives for a package not in the catalog" {
  skip_x86_64_darwin_replay
  "$FLOX_BIN" init
  ORIGINAL_MANIFEST_CONTENTS="$(cat "$MANIFEST_PATH")" # for check_manifest_unchanged

  cat << 'EOF' > ./manifest.toml
version = 1

[install]
node.pkg-path = "node"
EOF

  RUST_BACKTRACE=0 \
  _FLOX_USE_CATALOG_MOCK="$GENERATED_DATA/resolve/node_suggestions.yaml" \
    run "$FLOX_BIN" edit -f ./manifest.toml

  assert_failure
  SPACE=" "
  assert_output --partial "$(
    cat << EOF
✘ ERROR: resolution failed:$SPACE
Could not find package 'node'.
Try 'flox install nodejs' instead.

Here are a few other similar options:
EOF
  )"
  assert_output --partial "  $ flox install nodejs"

  run check_manifest_unchanged
  assert_success
}

# bats test_tags=edit:manifest:unknown-package:no-suggestions
@test "'flox edit' points to search for a package not in the catalog with no alternatives" {
  skip_x86_64_darwin_replay
  "$FLOX_BIN" init
  ORIGINAL_MANIFEST_CONTENTS="$(cat "$MANIFEST_PATH")" # for check_manifest_unchanged

  cat << 'EOF' > ./manifest.toml
version = 1

[install]
badpkg.pkg-path = "badpkg"
EOF

  RUST_BACKTRACE=0 \
  _FLOX_USE_CATALOG_MOCK="$GENERATED_DATA/resolve/badpkg.yaml" \
    run "$FLOX_BIN" edit -f ./manifest.toml

  assert_failure
  SPACE=" "
  assert_output --partial "$(
    cat << EOF
✘ ERROR: resolution failed:$SPACE
Could not find package 'badpkg'.
Try 'flox search' with a broader search term.
EOF
  )"

  run check_manifest_unchanged
  assert_success
}

# ---------------------------------------------------------------------------- #

@test "'flox edit' fails when provided filename doesn't exist" {
  run "$FLOX_BIN" edit -f "does_not_exist.toml"
  assert_failure
}

# ---------------------------------------------------------------------------- #

@test "'flox edit' fails when EDITOR is not set" {
  run "$FLOX_BIN" edit
  assert_failure
}

# ---------------------------------------------------------------------------- #

# bats test_tags=edit:rename
@test "'flox edit --name' edits .flox/env.json" {
  "$FLOX_BIN" init --name "before"

  BEFORE="$(jq -r .name .flox/env.json)"
  assert_equal "$BEFORE" "before"
  BEFORE_ENV_ID="$(jq -r .env_id .flox/env.json)"
  assert_not_equal "$BEFORE_ENV_ID" "null"

  run "$FLOX_BIN" edit --name "after"
  assert_success

  AFTER="$(jq -r .name .flox/env.json)"
  assert_equal "$AFTER" "after"

  # The rename rewrites env.json but keeps the environment's id
  AFTER_ENV_ID="$(jq -r .env_id .flox/env.json)"
  assert_equal "$AFTER_ENV_ID" "$BEFORE_ENV_ID"
}

# bats test_tags=edit:rename-remote
@test "'flox edit --name' fails with a remote environment" {
  floxhub_setup "owner"

  "$FLOX_BIN" init --name name
  "$FLOX_BIN" push --owner "owner"

  run "$FLOX_BIN" edit --reference "owner/name" --name "renamed"
  assert_failure
  assert_output --partial - <<EOF
✘ ERROR: FloxHub environments must currently be renamed on FloxHub.
Rename this environment at https://hub.flox.dev/owner/name/settings
Then pull the renamed environment.
EOF
}

# ---------------------------------------------------------------------------- #

# bats test_tags=edit:unchanged
@test "'flox edit' returns if it does not detect changes" {
  skip_x86_64_darwin_replay
  "$FLOX_BIN" init

  _FLOX_USE_CATALOG_MOCK="$GENERATED_DATA/resolve/hello.yaml" \
    run "$FLOX_BIN" edit -f "$TESTS_DIR/edit/manifest.toml"
  assert_success

  # applying the same edit again should return early
  # (simulates quitting the editor without saving)
  run "$FLOX_BIN" edit -f "$TESTS_DIR/edit/manifest.toml"
  assert_success
  assert_output --partial "No changes made to environment."
}

# bats test_tags=edit:unlocked
@test "'flox edit' locks when there are no changes and no lockfile" {
  skip_x86_64_darwin_replay
  "$FLOX_BIN" init

  # Lock once and delete the lock.
  _FLOX_USE_CATALOG_MOCK="$GENERATED_DATA/resolve/hello.yaml" \
    run "$FLOX_BIN" edit -f "$TESTS_DIR/edit/manifest.toml"
  rm .flox/env/manifest.lock

  _FLOX_USE_CATALOG_MOCK="$GENERATED_DATA/resolve/hello.yaml" \
    run "$FLOX_BIN" edit -f "$TESTS_DIR/edit/manifest.toml"
  assert_success
  assert_output --partial "✔ Environment successfully updated."
}

# ---------------------------------------------------------------------------- #

# bats test_tags=edit:priority
@test "'flox edit' priority" {
  skip_x86_64_darwin_replay
  "$FLOX_BIN" init

WITHOUT_PRIORITY=$(cat <<EOF
version = 1
[install]
vim.pkg-path = "vim"
vim-full.pkg-path = "vim-full"
EOF
)

WITH_PRIORITY=$(cat <<EOF
version = 1
[install]
vim.pkg-path = "vim"
vim-full.pkg-path = "vim-full"
vim-full.priority = 4
EOF
)
  export _FLOX_USE_CATALOG_MOCK="$GENERATED_DATA/resolve/vim-vim-full-conflict.yaml"
  run "$FLOX_BIN" edit -f <(echo "$WITHOUT_PRIORITY")
  assert_failure

  run "$FLOX_BIN" edit -f <(echo "$WITH_PRIORITY")
  assert_success

  run "$FLOX_BIN" edit -f <(echo "$WITHOUT_PRIORITY")
  assert_failure
}

# ---------------------------------------------------------------------------- #

# Regression test for #2958: explicitly installed packages should take
# priority over propagated dependencies from other packages.
# Two builds: 'foo' provides bin/collide (FAIL) and 'bar' also provides
# bin/collide (SUCCESS) while propagating foo via propagated-build-inputs.
# When bar is installed, bar's own bin/collide must win over foo's propagated one.
# bats test_tags=edit:priority-propagated-deps
@test "'flox edit' explicit package wins over propagated dependency" {
  skip_x86_64_darwin_replay
  "$FLOX_BIN" init

  MANIFEST=$(cat << "EOF"
version = 1

[install]
hello.pkg-path = "hello"

[build]
foo.command = """
  mkdir -p $out/bin
  printf '#!/bin/sh\necho FAIL && false\n' > $out/bin/collide
  chmod +x $out/bin/collide
"""

bar.command = """
  mkdir -p $out/bin $out/nix-support
  printf '#!/bin/sh\necho SUCCESS && true\n' > $out/bin/collide
  chmod +x $out/bin/collide
  echo ${foo} > $out/nix-support/propagated-build-inputs
"""
EOF
  )

  echo "$MANIFEST" | \
    _FLOX_USE_CATALOG_MOCK="$GENERATED_DATA/resolve/hello.yaml" \
    "$FLOX_BIN" edit -f -
  "$FLOX_BIN" build bar

  # Install bar into a separate environment and verify bar's own
  # bin/collide wins over the propagated foo's bin/collide.
  consumer_dir="${BATS_TEST_TMPDIR}/consumer"
  "$FLOX_BIN" init -d "$consumer_dir"
  "$FLOX_BIN" install -d "$consumer_dir" "$(readlink result-bar)"

  run "$FLOX_BIN" activate -d "$consumer_dir" -- collide
  assert_success
  assert_output "SUCCESS"
}

# ---------------------------------------------------------------------------- #

# Regression test for #4217: propagated-build-inputs must drain transitively.
# Three builds form a chain — 'top' propagates 'middle', 'middle' propagates
# 'bottom'. When 'top' is installed in a consumer env, the merged closure
# must contain executables from all three. A single-pass `foreach (keys
# %postponed)` over the propagation worklist would link 'top' and 'middle'
# (one hop) but silently drop 'bottom' (two hops, queued by addPkg() during
# iteration).
# bats test_tags=edit:priority-propagated-deps-transitive
@test "'flox edit' propagated dependencies drain transitively" {
  skip_x86_64_darwin_replay
  "$FLOX_BIN" init

  MANIFEST=$(cat << "EOF"
version = 1

[install]
hello.pkg-path = "hello"

[build]
bottom.command = """
  mkdir -p $out/bin
  printf '#!/bin/sh\necho BOTTOM\n' > $out/bin/bottom-bin
  chmod +x $out/bin/bottom-bin
"""

middle.command = """
  mkdir -p $out/bin $out/nix-support
  printf '#!/bin/sh\necho MIDDLE\n' > $out/bin/middle-bin
  chmod +x $out/bin/middle-bin
  echo ${bottom} > $out/nix-support/propagated-build-inputs
"""

top.command = """
  mkdir -p $out/bin $out/nix-support
  printf '#!/bin/sh\necho TOP\n' > $out/bin/top-bin
  chmod +x $out/bin/top-bin
  echo ${middle} > $out/nix-support/propagated-build-inputs
"""
EOF
  )

  echo "$MANIFEST" | \
    _FLOX_USE_CATALOG_MOCK="$GENERATED_DATA/resolve/hello.yaml" \
    "$FLOX_BIN" edit -f -
  "$FLOX_BIN" build top

  consumer_dir="${BATS_TEST_TMPDIR}/consumer-multihop"
  "$FLOX_BIN" init -d "$consumer_dir"
  "$FLOX_BIN" install -d "$consumer_dir" "$(readlink result-top)"

  # All three binaries must be reachable in the activated env. The
  # bottom-bin assertion is the actual regression check — it is only
  # present if propagation drained beyond the first hop.
  run "$FLOX_BIN" activate -d "$consumer_dir" -- top-bin
  assert_success
  assert_output "TOP"

  run "$FLOX_BIN" activate -d "$consumer_dir" -- middle-bin
  assert_success
  assert_output "MIDDLE"

  run "$FLOX_BIN" activate -d "$consumer_dir" -- bottom-bin
  assert_success
  assert_output "BOTTOM"
}

# ---------------------------------------------------------------------------- #

# bats test_tags=edit:install-store-path
@test "'flox edit' install-store-path" {
  "$FLOX_BIN" init
  hello_store_path="$(nix build \
    --extra-experimental-features 'nix-command flakes' \
    "github:nixos/nixpkgs/$TEST_NIXPKGS_REV_NEW#hello^out" --no-link --print-out-paths)"

  run "$FLOX_BIN" edit -f <(echo "
    version = 1
    [install]
    hello.store-path = \"$hello_store_path\"
    hello.systems = [\"$NIX_SYSTEM\"]
  ")
  assert_success

  PROJECT_DIR="$(realpath "$PROJECT_DIR")"
  run "$FLOX_BIN" activate -- bash -c 'command -v hello'
  assert_success
  assert_output "${PROJECT_DIR}/.flox/run/${NIX_SYSTEM}.${PROJECT_NAME}-dev/bin/hello"

  run "$FLOX_BIN" activate -- bash -c 'realpath "$(command -v hello)"'
  assert_success
  assert_output "$hello_store_path/bin/hello"
}

# bats test_tags=edit:stability
@test "'flox edit' changing a pkg-group's stability re-resolves its packages" {
  skip_x86_64_darwin_replay
  "$FLOX_BIN" init
  _FLOX_USE_CATALOG_MOCK="$GENERATED_DATA/resolve/ripgrep_lts.yaml" \
    "$FLOX_BIN" edit -f <(with_latest_schema '
[install]
ripgrep.pkg-path = "ripgrep"

[pkg-groups.toplevel]
stability = "lts"
')
  # 'lts' trails 'unstable' by months, so the two resolve against different
  # nixpkgs revisions even when a package's version is the same in both.
  lts_rev="$(recorded_resolved_rev "$GENERATED_DATA/resolve/ripgrep_lts.yaml")"
  unstable_rev="$(recorded_resolved_rev "$GENERATED_DATA/resolve/ripgrep_lts_to_unstable.yaml")"
  assert_not_equal "$lts_rev" "$unstable_rev"

  sed 's/^stability = "lts"$/stability = "unstable"/' "$MANIFEST_PATH" > "$TMP_MANIFEST_PATH"
  # The recording only matches a request that sets the new stability and
  # doesn't keep the packages locked against the old one.
  _FLOX_USE_CATALOG_MOCK="$GENERATED_DATA/resolve/ripgrep_lts_to_unstable.yaml" \
    run "$FLOX_BIN" edit -f "$TMP_MANIFEST_PATH"
  assert_success

  run jq -c '[.packages[] | {install_id, rev}] | unique' "$PROJECT_DIR/.flox/env/manifest.lock"
  assert_success
  assert_output "[{\"install_id\":\"ripgrep\",\"rev\":\"$unstable_rev\"}]"
}

# bats test_tags=edit:stability
@test "'flox edit' warns about pkg-group settings that no package uses" {
  "$FLOX_BIN" init

  run "$FLOX_BIN" edit -f <(with_latest_schema '
[install]

[pkg-groups.legcy]
stability = "lts"
')
  assert_success
  assert_output --partial "No package is in pkg-group 'legcy', so 'pkg-groups.legcy' has no effect."
}

# bats test_tags=edit:stability
@test "'flox edit' explains a stability the catalog doesn't provide" {
  skip_x86_64_darwin_replay
  "$FLOX_BIN" init

  RUST_BACKTRACE=0 \
  _FLOX_USE_CATALOG_MOCK="$GENERATED_DATA/resolve/ripgrep_unknown_stability.yaml" \
    run "$FLOX_BIN" edit -f <(with_latest_schema '
[install]
ripgrep.pkg-path = "ripgrep"

[pkg-groups.toplevel]
stability = "lst"
')
  assert_failure
  assert_output - << EOF
✘ ERROR: Stability 'lst' for pkg-group 'toplevel' does not exist.
Available stabilities are: unstable, staging, stable, lts
Change 'pkg-groups.toplevel.stability' with 'flox edit'.
EOF
}

# ---------------------------------------------------------------------------- #

# bats test_tags=edit:schema-upgrade
# When a manifest declares an older schema-version but uses a field that only
# exists in the latest schema, 'flox edit' should:
#   - succeed (not fail with a parse error)
#   - write schema-version = "1.17.0" to disk (description introduced in 1.17.0)
#   - warn the user that the schema was upgraded
@test "'flox edit' upgrades schema-version when older version uses newer-schema fields" {
  "$FLOX_BIN" init

  # Build a manifest that declares version = 1 (legacy schema) but includes
  # 'description', a field that was introduced in schema-version 1.17.0.
  cat << "EOF" > "$TMP_MANIFEST_PATH"
version = 1

description = "my test environment"
EOF

  run "$FLOX_BIN" edit -f "$TMP_MANIFEST_PATH"
  assert_success

  # A legacy manifest declares 'version = 1', not 'schema-version = "1"'
  # (which is not valid TOML) — the warning must name the key it really used.
  assert_output --partial 'Manifest declared version = 1'
  assert_output --partial 'Upgraded it to schema-version = "1.17.0"'

  # Upgrading from v1 crosses the only non-lossless boundary (v1 -> 1.10.0
  # sets output defaults), so the caveat must appear.
  assert_output --partial "Package output defaults may have changed"

  # The manifest on disk must carry the bumped schema-version key.
  run grep 'schema-version' "$MANIFEST_PATH"
  assert_success
  assert_output --partial 'schema-version = "1.17.0"'
}

# bats test_tags=edit:schema-upgrade
# When a manifest at schema-version 1.10.0 uses minimum-cli-version (a field
# introduced in 1.11.0), 'flox edit' should bump to 1.11.0 — not to the
# latest version. This proves the bump is minimal, not always-to-latest.
@test "'flox edit' bumps to minimum required schema-version, not always to latest" {
  "$FLOX_BIN" init

  # minimum-cli-version was introduced in schema-version 1.11.0.
  # Using it in a 1.10.0 manifest must trigger a bump to 1.11.0 only.
  cat << "EOF" > "$TMP_MANIFEST_PATH"
schema-version = "1.10.0"

[minimum-cli-version]
version = "1.0.0"
reason = "uses outputs"

[install]
EOF

  run "$FLOX_BIN" edit -f "$TMP_MANIFEST_PATH"
  assert_success

  assert_output --partial 'Manifest declared schema-version = "1.10.0"'
  assert_output --partial 'Upgraded it to schema-version = "1.11.0"'

  # This is a purely additive bump (1.10.0 -> 1.11.0), so the outputs
  # caveat must not appear.
  refute_output --partial "Package output defaults may have changed"

  # The manifest on disk must carry 1.11.0, not a later version.
  run grep 'schema-version' "$MANIFEST_PATH"
  assert_success
  assert_output --partial 'schema-version = "1.11.0"'
}

# bats test_tags=edit:schema-upgrade
# When a manifest at schema-version 1.16.0 uses 'description' (introduced in
# 1.17.0), the schema bump is purely additive and must NOT warn about output
# default changes — only the v1 -> 1.10.0 boundary is non-lossless.
@test "'flox edit' does not warn about output defaults on additive schema bumps" {
  "$FLOX_BIN" init

  # description was introduced in schema-version 1.17.0.
  # Using it in a 1.16.0 manifest is a purely additive bump.
  cat << "EOF" > "$TMP_MANIFEST_PATH"
schema-version = "1.16.0"

description = "my test environment"
EOF

  run "$FLOX_BIN" edit -f "$TMP_MANIFEST_PATH"
  assert_success

  assert_output --partial 'Manifest declared schema-version = "1.16.0"'
  assert_output --partial 'Upgraded it to schema-version = "1.17.0"'

  # Purely additive bump — output defaults cannot change.
  refute_output --partial "Package output defaults may have changed"

  # The manifest on disk must carry the bumped schema-version key.
  run grep 'schema-version' "$MANIFEST_PATH"
  assert_success
  assert_output --partial 'schema-version = "1.17.0"'
}

# bats test_tags=edit:schema-upgrade:invalid
# A manifest with genuinely invalid syntax (not just a version mismatch) must
# still fail — the schema-upgrade fallback must not swallow real errors.
@test "'flox edit' still fails when manifest has genuinely invalid syntax" {
  "$FLOX_BIN" init
  ORIGINAL_MANIFEST_CONTENTS="$(cat "$MANIFEST_PATH")"

  # Use a type error that is invalid in every schema version: pkg-path must be
  # a string, not an integer. When both the stated and latest schema fail, the
  # function returns the original parse error rather than masking it.
  cat << "EOF" > "$TMP_MANIFEST_PATH"
version = 1

[install]
hello.pkg-path = 42
EOF

  RUST_BACKTRACE=0 run "$FLOX_BIN" edit -f "$TMP_MANIFEST_PATH"
  assert_failure
}
