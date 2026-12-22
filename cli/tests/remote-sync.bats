#!/usr/bin/env bats
# bats file_tags=remote,remote:sync

load test_support.bash

setup() {
  common_test_setup
  setup_isolated_flox
  cd "$BATS_TEST_TMPDIR" || return
  floxhub_setup owner
  export _FLOX_USE_CATALOG_MOCK="$GENERATED_DATA/empty.yaml"
  python3 "$TESTS_DIR/remote-sync/preflight.py" 3>&- &
  validator=$!
  timeout 10 bash -c 'until [ -s port ]; do sleep 0.1; done'
  export FLOX_FLOXHUB_URL="http://127.0.0.1:$(cat port)"
  ref="$OWNER/test"
  cache="$FLOX_CACHE_DIR/remote/$ref/.flox"
  "$FLOX_BIN" init --name test
  "$FLOX_BIN" push --owner "$OWNER"
  before=$(upstream)
  export FLOX_REMOTE_SYNC=true
  with_latest_schema $'[vars]\nONE = "first line"\nTWO = "second line"' >draft.toml
}

teardown() {
  if [[ -n "$validator" ]]; then
    kill "$validator" || true
  fi
  common_test_teardown
}

upstream() {
  git -C "$FLOXHUB_FLOXMETA_DIR" rev-parse refs/heads/test
}

assert_published() {
  local id
  id=$(jq -er .preflight_id request.json)
  git -C "$FLOXHUB_FLOXMETA_DIR" show test:metadata.json |
    jq -e --arg id "$id" '.history[-1].preflight_id == $id'
  jq -e --slurpfile request request.json '. == $request[0].lockfile' "$cache/env/manifest.lock"
  jq -e --arg rev "$(upstream)" '.rev == $rev and .local_rev == null' "$cache/env.lock"
  assert_not_equal "$before" "$(upstream)"
}

@test "a draft created before enabling synchronization must pass preflight on explicit push" {
  FLOX_REMOTE_SYNC=false "$FLOX_BIN" edit -r "$ref" -f draft.toml
  assert [ ! -f request.json ]
  echo failed >outcome
  run "$FLOX_BIN" push -r "$ref"
  assert_failure
  assert_output --partial "aarch64-linux"
  assert_output --partial "missing dependency"
  assert_equal "$(upstream)" "$before"
  echo built >outcome
  "$FLOX_BIN" push -r "$ref"
  assert_published
}

@test "first publication fails closed if validation is unavailable" {
  mkdir new
  "$FLOX_BIN" init -d new --name new
  echo unavailable >outcome
  run "$FLOX_BIN" push -d new --owner "$OWNER"
  assert_failure
  assert_output --partial "unavailable"
  run git -C "$FLOXHUB_FLOXMETA_DIR" rev-parse --verify refs/heads/new
  assert_failure
}

reject_push() {
  cat >"$FLOXHUB_FLOXMETA_DIR/hooks/pre-receive" <<'EOF'
#!/usr/bin/env bash
touch attempted
echo "policy refused this change" >&2
exit 1
EOF
  chmod +x "$FLOXHUB_FLOXMETA_DIR/hooks/pre-receive"
}

assert_unchanged() {
  assert_equal "$(upstream)" "$before"
  jq -e --arg rev "$before" '.rev == $rev and .local_rev == null' "$cache/env.lock"
}

@test "online edit publishes a validated generation" {
  "$FLOX_BIN" edit -r "$ref" -f draft.toml
  assert_published
  grep -q "second line" "$cache/env/manifest.toml"
}

@test "local opt-out keeps a draft until explicit validation and push" {
  "$FLOX_BIN" edit --local -r "$ref" -f draft.toml
  assert [ ! -f request.json ]
  assert_equal "$(upstream)" "$before"
  run "$FLOX_BIN" upgrade -r "$ref"
  assert_failure
  assert_output --partial "existing local changes"
  grep -q "second line" "$cache/env/manifest.toml"
  "$FLOX_BIN" push -r "$ref"
  assert_published
}

@test "rejected edit leaves the cache untouched and offers a verbatim retry" {
  reject_push
  run "$FLOX_BIN" edit -r "$ref" -f draft.toml
  assert_failure
  assert_output --partial "FloxHub rejected the push"
  assert_output --partial "policy refused this change"
  assert_unchanged
  local saved
  saved=$(find "$FLOX_STATE_DIR" -name 'manifest-*.toml')
  cmp draft.toml "$saved"
  assert_output --partial "flox edit -r $ref -f $saved"
  chmod -x "$FLOXHUB_FLOXMETA_DIR/hooks/pre-receive"
  "$FLOX_BIN" edit -r "$ref" -f "$saved"
  assert_published
}

@test "rejected install never replaces the existing generation" {
  reject_push
  export _FLOX_USE_CATALOG_MOCK="$GENERATED_DATA/resolve/hello.yaml"
  run "$FLOX_BIN" install -r "$ref" hello
  assert_failure
  assert_output --partial "FloxHub rejected the push"
  assert_unchanged
  grep -q hello "$FLOX_STATE_DIR"/manifest-*.toml
  run grep hello "$cache/env/manifest.toml"
  assert_failure
}

@test "failed preflight preserves the edit without pushing" {
  reject_push
  echo failed >outcome
  run "$FLOX_BIN" edit -r "$ref" -f draft.toml
  assert_failure
  assert_output --partial "missing dependency"
  assert_unchanged
  assert [ ! -e "$FLOXHUB_FLOXMETA_DIR/attempted" ]
  cmp draft.toml "$FLOX_STATE_DIR"/manifest-*.toml
}

@test "automatic publication reconciles a lost response" {
  lose_push_response
  export PUBLISH=yes
  "$FLOX_BIN" edit -r "$ref" -f draft.toml
  assert_published
}

@test "uncertain publication keeps the local candidate for reconciliation" {
  lose_push_response
  export PUBLISH=no
  run "$FLOX_BIN" edit -r "$ref" -f draft.toml
  assert_failure
  assert_output --partial "Could not confirm whether FloxHub accepted"
  assert_equal "$(upstream)" "$before"
  jq -e .local_rev "$cache/env.lock"
  export PUBLISH=yes
  "$FLOX_BIN" push -r "$ref"
  assert_published
}

@test "install, upgrade and uninstall publish from the latest upstream generation" {
  skip_x86_64_darwin_replay
  "$FLOX_BIN" list -r "$ref"
  "$FLOX_BIN" edit -d . -f draft.toml
  "$FLOX_BIN" push -d .
  before=$(upstream)
  _FLOX_USE_CATALOG_MOCK="$GENERATED_DATA/resolve/old_hello.yaml" \
    "$FLOX_BIN" install -r "$ref" hello
  assert_published
  grep -q "second line" "$cache/env/manifest.toml"
  before=$(upstream)
  _FLOX_USE_CATALOG_MOCK="$GENERATED_DATA/resolve/hello.yaml" \
    "$FLOX_BIN" upgrade -r "$ref"
  assert_published
  before=$(upstream)
  "$FLOX_BIN" uninstall -r "$ref" hello
  assert_published
}

@test "generation switch and rollback validate the selected generation" {
  "$FLOX_BIN" edit -r "$ref" -f draft.toml
  before=$(upstream)
  "$FLOX_BIN" generations switch -r "$ref" 1
  assert_published
  before=$(upstream)
  "$FLOX_BIN" generations rollback -r "$ref"
  assert_published
}

@test "upstream changes during validation cannot be overwritten" {
  local tree other
  tree=$(git -C "$FLOXHUB_FLOXMETA_DIR" rev-parse 'test^{tree}')
  other=$(git -C "$FLOXHUB_FLOXMETA_DIR" commit-tree "$tree" -p "$before" -m "Concurrent update")
  echo "$other" >advance
  run "$FLOX_BIN" edit -r "$ref" -f draft.toml
  assert_failure
  assert_output --partial "changed on FloxHub"
  assert_equal "$(upstream)" "$other"
  jq -e --arg rev "$before" '.rev == $rev and .local_rev == null' "$cache/env.lock"
  cmp draft.toml "$FLOX_STATE_DIR"/manifest-*.toml
}

@test "a failed pull leaves the cached render available and skips validation" {
  "$FLOX_BIN" edit -r "$ref" -f draft.toml
  before=$(upstream)
  mv request.json first.json
  local repo="$FLOX_DATA_DIR/meta/$OWNER"
  git -C "$repo" config remote.dynamicorigin.uploadpack false
  run "$FLOX_BIN" edit -r "$ref" -f .flox/env/manifest.toml
  assert_failure
  assert_output --partial "flox pull -r $ref"
  assert [ ! -f request.json ]
  assert_unchanged
  run "$FLOX_BIN" activate --trust -r "$ref" -c 'echo "$TWO"'
  assert_success
  assert_line "second line"
}

@test "local validation failure keeps the exact input and skips server validation" {
  printf 'malformed = [\n' >invalid.toml
  run "$FLOX_BIN" edit -r "$ref" -f invalid.toml
  assert_failure
  assert [ ! -f request.json ]
  cmp invalid.toml "$FLOX_STATE_DIR"/manifest-*.toml
  assert_unchanged
}

@test "a dirty checkout blocks automatic include upgrades without losing local work" {
  "$FLOX_BIN" list -r "$ref"
  cp draft.toml "$cache/env/manifest.toml"
  run "$FLOX_BIN" include upgrade -r "$ref"
  assert_failure
  assert_output --partial "existing local changes"
  cmp draft.toml "$cache/env/manifest.toml"
  assert [ ! -f request.json ]
  assert_unchanged
}
