#! /usr/bin/env bats
# -*- mode: bats; -*-
# ============================================================================ #
#
# Test of rust impl of `flox search`
#
# bats file_tags=search
#
# ---------------------------------------------------------------------------- #

load test_support.bash

# ---------------------------------------------------------------------------- #

# Helpers for project based tests
# Note in this file, these aren't added to setup() and teardown()

project_setup() {
  export PROJECT_DIR="${BATS_TEST_TMPDIR?}/test"
  rm -rf "$PROJECT_DIR"
  mkdir -p "$PROJECT_DIR"
  pushd "$PROJECT_DIR" >/dev/null || return
  run "$FLOX_BIN" init
  assert_success
  unset output
  export MANIFEST_PATH="$PROJECT_DIR/.flox/env/manifest.toml"
}

project_teardown() {
  popd >/dev/null || return
  rm -rf "${PROJECT_DIR?}"
  unset PROJECT_DIR
  unset MANIFEST_PATH
}

# ---------------------------------------------------------------------------- #

setup() {
  common_test_setup
  setup_isolated_flox

  export _FLOX_USE_CATALOG_MOCK="$GENERATED_DATA/empty.yaml"
}

teardown() {
  common_test_teardown
}

setup_file() {
  common_file_setup

  export SHOW_HINT="Use 'flox show <package>' to see available versions"
  # Separator character for ambiguous package sources
  export SEP=":"
}

# ---------------------------------------------------------------------------- #

@test "'flox search' can be called at all" {
  export _FLOX_USE_CATALOG_MOCK="$GENERATED_DATA/search/hello.yaml"
  run "$FLOX_BIN" search hello
  assert_success
}

# ---------------------------------------------------------------------------- #

@test "'flox search' error with no search term" {
  run "$FLOX_BIN" search
  assert_failure
  assert_output - <<EOF
✘ ERROR: No search term provided.
Try searching for a package. For example, 'flox search curl'
EOF
}

# ---------------------------------------------------------------------------- #

@test "'flox search' warns about and strips version specifiers" {
  export _FLOX_USE_CATALOG_MOCK="$GENERATED_DATA/search/hello.yaml"
  run --separate-stderr "$FLOX_BIN" search hello@2.12.1
  assert_success
  assert_regex "$stderr" "'flox search' ignores version specifiers."
}

# ---------------------------------------------------------------------------- #

@test "'flox search' returns JSON" {
  export _FLOX_USE_CATALOG_MOCK="$GENERATED_DATA/search/hello.yaml"
  run "$FLOX_BIN" search hello --json
  version="$(echo "$output" | jq '.[0].pname')"
  assert_equal "$version" '"hello"'
}

# ---------------------------------------------------------------------------- #

@test "'flox search' hints at 'flox show'" {
  export _FLOX_USE_CATALOG_MOCK="$GENERATED_DATA/search/hello.yaml"
  run --separate-stderr "$FLOX_BIN" search hello
  assert_success
  assert_equal "${stderr_lines[-1]}" "$SHOW_HINT"
}

# ---------------------------------------------------------------------------- #

# The notice is on stdout, in the table, on the line under its row, and
# nothing is warned on stderr.
# The catalog reports `php81` as deprecated with a message and no replacement.
@test "'flox search' - deprecated result without a replacement" {
  export _FLOX_USE_CATALOG_MOCK="$GENERATED_DATA/search/php81.yaml"
  run --separate-stderr "$FLOX_BIN" search php81
  assert_success
  assert_equal "${lines[0]}" "php81  HTML-embedded scripting language"
  assert_equal "${lines[1]}" "       ! php81 is EOL"
  assert_equal "${#lines[@]}" 2
  assert_equal "$stderr" "$SHOW_HINT"
}

# The catalog reports `aria` as renamed to `aria2`, and `aria2` as not
# deprecated, so only the `aria` row is followed by a notice.
@test "'flox search' - deprecated result with a replacement" {
  export _FLOX_USE_CATALOG_MOCK="$GENERATED_DATA/search/aria.yaml"
  run --separate-stderr "$FLOX_BIN" search aria
  assert_success
  assert_equal "${lines[0]}" "aria         Lightweight, multi-protocol, multi-source, command-line download utility"
  assert_equal "${lines[1]}" "             ! 'aria' has been renamed to/replaced by 'aria2'"
  assert_equal "${lines[2]}" "aria2        Lightweight, multi-protocol, multi-source, command-line download utility"
  assert_equal "$stderr" $'Showing 10 of 1062 results. Use \'flox search aria --all\' to see the full list.\n\n'"$SHOW_HINT"
}

# ---------------------------------------------------------------------------- #

@test "'flox search' error message when no results" {
  export _FLOX_USE_CATALOG_MOCK="$GENERATED_DATA/search/surely_doesnt_exist.yaml"
  # disable backtrace; we expect this to fail and assert output
  export RUST_BACKTRACE=0
  run "$FLOX_BIN" search surely_doesnt_exist
  assert_equal "${#lines[@]}" 1
  assert_output --partial "No packages matched this search term: 'surely_doesnt_exist'"
}

# ---------------------------------------------------------------------------- #

@test "'flox search' accepts '--all' flag" {
  export _FLOX_USE_CATALOG_MOCK="$GENERATED_DATA/search/ello_all.yaml"
  run "$FLOX_BIN" search --all hello
  assert_success
}

# ---------------------------------------------------------------------------- #

@test "'flox search' shows limited results when requested" {
  export _FLOX_USE_CATALOG_MOCK="$GENERATED_DATA/search/python.yaml"
  run --separate-stderr "$FLOX_BIN" search python
  assert_success
  # default limit is 10 results; deprecation notices are indented continuation lines
  assert_equal "$(grep -c "^[^ ]" <<< "$output")" 10
  assert_output --partial "! python2 has been removed; Python 2 is end-of-life."
  assert_output --partial "! python27 has been removed from the top-level package set; Python 2 is end-of-life."
}

# ---------------------------------------------------------------------------- #

@test "'flox search' shows total number of results" {
  export _FLOX_USE_CATALOG_MOCK="$GENERATED_DATA/search/python.yaml"
  run --separate-stderr "$FLOX_BIN" search python
  assert_success
  assert_regex "$stderr" '[0-9]+ of [0-9]+'
}

# ---------------------------------------------------------------------------- #

@test "'flox search' no 'X of Y' message when X=Y" {
  export _FLOX_USE_CATALOG_MOCK="$GENERATED_DATA/search/exactly_ten.yaml"
  run --separate-stderr "$FLOX_BIN" search hello
  assert_equal "$stderr" "$SHOW_HINT"
}

# ---------------------------------------------------------------------------- #

# bats test_tags=search:hint
@test "'flox search' includes search term in hint" {
  export _FLOX_USE_CATALOG_MOCK="$GENERATED_DATA/search/python.yaml"
  run --separate-stderr "$FLOX_BIN" search python
  assert_regex "$stderr" "flox search python --all"
}

# bats test_tags=search:suggestions
@test "'flox search' shows suggested results" {
  _FLOX_USE_CATALOG_MOCK="$GENERATED_DATA/search/java_suggestions.yaml" \
    run "$FLOX_BIN" search java
  assert_success
  assert_output --partial "Related search results for 'jdk'"
}

# ---------------------------------------------------------------------------- #
#
#
#
# ============================================================================ #
