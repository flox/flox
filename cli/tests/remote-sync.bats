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
