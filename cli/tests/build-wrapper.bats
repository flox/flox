#! /usr/bin/env bats
# -*- mode: bats; -*-
# ============================================================================ #
#
# bats file_tags=build
#
# ---------------------------------------------------------------------------- #

load test_support.bash

# ---------------------------------------------------------------------------- #

# Helpers for project based tests.

project_setup() {
  export PROJECT_DIR="${BATS_TEST_TMPDIR?}/test"
  rm -rf "$PROJECT_DIR"
  mkdir -p "$PROJECT_DIR"
  pushd "$PROJECT_DIR" >/dev/null || return
  run "$FLOX_BIN" init
  assert_success
  unset output
  export LOCKFILE_PATH="$PROJECT_DIR/.flox/env/manifest.lock"
}

project_teardown() {
  popd >/dev/null || return
  rm -rf "${PROJECT_DIR?}"
  unset PROJECT_DIR
  unset LOCKFILE_PATH
}

setup() {
  common_test_setup
  setup_isolated_flox
  project_setup
  # Not a catch-all, so the replay server answers /info/systems itself.
  export _FLOX_USE_CATALOG_MOCK="$MANUALLY_GENERATED/store/empty.yaml"
}

teardown() {
  project_teardown
  common_test_teardown
}


# ---------------------------------------------------------------------------- #

@test "Build wrapper doesn't modify FLOX_ENV_DIRS" {
  skip_x86_64_darwin_replay
  MANIFEST_CONTENTS="$(cat << "EOF"
    version = 1
    [install]
    # Install hello so we don't have to mock a catalog response for a base page
    hello.pkg-path = "hello"

    [build.print-FLOX_ENV_DIRS]
    command = """
      mkdir -p $out/bin
      cat > "$out/bin/print-FLOX_ENV_DIRS" <<'EOF'
        #!/usr/bin/env bash
        echo "$FLOX_ENV_DIRS"
    EOF

      chmod +x "$out/bin/print-FLOX_ENV_DIRS"
    """
EOF
  )"

  echo "$MANIFEST_CONTENTS" | \
    _FLOX_USE_CATALOG_MOCK="$GENERATED_DATA/resolve/hello.yaml" \
    "$FLOX_BIN" edit -f -

  "$FLOX_BIN" build

  # A wrapped program should not set FLOX_ENV_DIRS
  run ./result-print-FLOX_ENV_DIRS/bin/print-FLOX_ENV_DIRS
  assert_success
  assert_output ""

  "$FLOX_BIN" init -d consumer
  "$FLOX_BIN" install -d consumer ./result-print-FLOX_ENV_DIRS/bin/print-FLOX_ENV_DIRS

  # The wrapped program should pass through FLOX_ENV_DIRS
  run "$FLOX_BIN" activate -d consumer -- print-FLOX_ENV_DIRS
  assert_success
  assert_output --regexp ".*consumer/.flox/run/$NIX_SYSTEM.consumer-dev"
}

# Check that
# - A built package can find Python modules it was built with
# - A built package can't find Python modules from an environment it's installed
#   to
@test "Build wrapper provides Python modules" {
  skip_x86_64_darwin_replay
  cp "$GENERATED_DATA"/envs/build_with_requests/* "$PROJECT_DIR/.flox/env"

  "$FLOX_BIN" build

  run ./result-print-modules/bin/print-modules
  assert_success
  # requests can be found
  assert_output --regexp "\['/nix/store/.*-environment-build-print-modules/lib/python3.14/site-packages/requests'\]"
  # Confirm toml cannot be found
  assert_output --partial "Cannot import toml"

  "$FLOX_BIN" init -d consumer
  "$FLOX_BIN" install -d consumer ./result-print-modules/bin/print-modules
  _FLOX_USE_CATALOG_MOCK="$GENERATED_DATA/resolve/python-toml.yaml" \
    "$FLOX_BIN" install -d consumer python314Packages.toml

  # Double check toml module can be found with environment activated
  run "$FLOX_BIN" activate -d consumer -- python3 -c "import toml; print(toml.__path__)"
  assert_success
  assert_output --regexp "\['.*consumer/.flox/run/$NIX_SYSTEM.consumer-dev/lib/python3.14/site-packages/toml'\]"

  # Wrapped program can find requests but not toml
  run "$FLOX_BIN" activate -d consumer -- print-modules
  assert_success
  assert_output --regexp "\['/nix/store/.*-environment-build-print-modules/lib/python3.14/site-packages/requests'\]"
  assert_output --partial "Cannot import toml"
}

# ---------------------------------------------------------------------------- #

# The build wrapper must source profile.d scripts from the environment given
# via --env, not just the scripts provided by the interpreter package.
#
# Packages installed by store path aren't part of the `toplevel` package
# group, and no mocked catalog package ships an etc/profile.d script, so
# invoke the wrapper directly against a fabricated environment instead of
# driving it through `flox build`.
@test "Build wrapper sources package-provided profile.d scripts" {
  _wrapper="${FLOX_INTERPRETER_WRAPPER?}"

  # Fabricate a rendered environment the way buildenv would: the wrapper
  # package's own profile.d contents merged with a package-provided script.
  fake_env="$BATS_TEST_TMPDIR/env"
  mkdir -p "$fake_env/etc/profile.d"
  cp -RL "$_wrapper/etc/profile.d/." "$fake_env/etc/profile.d/"
  cat > "$fake_env/etc/profile.d/0900_from-package.sh" <<'EOF'
export _FLOX_PROFILE_D_TEST_VAR="from-package-profile.d"
EOF

  run "$_wrapper/wrapper" --env "$fake_env" -- \
    bash -c 'echo "VAR: ${_FLOX_PROFILE_D_TEST_VAR:-unset}"'
  assert_success
  assert_output "VAR: from-package-profile.d"
}

# ---------------------------------------------------------------------------- #

# Install the build_with_requests fixture (python3 + requests, with a recorded
# lockfile) and add builds that show what the wrapper does to PYTHONPATH. The
# `[install]` section is unchanged from the fixture so the lockfile is reused
# without a catalog request.
python_builds_setup() {
  cp "$GENERATED_DATA"/envs/build_with_requests/* "$PROJECT_DIR/.flox/env"
  MANIFEST_CONTENTS="$(cat << "EOF"
    schema-version = "1.19.0"

    [install]
    requests.pkg-path = "python314Packages.requests"
    requests.outputs = "all"
    python3.pkg-path = "python3"
    python3.outputs = "all"

    [build.print-PYTHONPATH]
    command = '''
      mkdir -p "$out/bin"
      cat > "$out/bin/print-PYTHONPATH" <<'EOT'
#!/usr/bin/env bash
echo "PYTHONPATH is ${PYTHONPATH-unset}"
EOT
      chmod +x "$out/bin/print-PYTHONPATH"
    '''

    # A venv-shaped output: $out/pyvenv.cfg exists and $out/bin/python3 is the
    # venv's interpreter, which only sees the venv's own site-packages.
    [build.venv-app]
    command = '''
      python3 -m venv --without-pip "$out"
      cat > "$out/bin/venv-app" <<EOT
#!/usr/bin/env bash
echo "PYTHONPATH is \${PYTHONPATH-unset}"
exec "$out/bin/python3" -c 'import sys
print("prefix is", sys.prefix)
try:
    import requests
    print("requests from", requests.__path__)
except ImportError:
    print("Cannot import requests")'
EOT
      chmod +x "$out/bin/venv-app"
    '''
EOF
  )"
  echo "$MANIFEST_CONTENTS" | "$FLOX_BIN" edit -f -
}

# A library in runtime-packages is on PYTHONPATH for a non-venv output.
@test "Build wrapper sets PYTHONPATH to the runtime environment's site-packages" {
  skip_x86_64_darwin_replay
  python_builds_setup

  "$FLOX_BIN" build print-PYTHONPATH

  run ./result-print-PYTHONPATH/bin/print-PYTHONPATH
  assert_success
  assert_output --regexp "^PYTHONPATH is /nix/store/[^:/]*-environment-build-print-PYTHONPATH/lib/python3.14/site-packages$"
}

# A wrapped program sees only its build's runtime modules, never the caller's.
@test "Build wrapper replaces the caller's PYTHONPATH" {
  skip_x86_64_darwin_replay
  python_builds_setup

  "$FLOX_BIN" build print-PYTHONPATH

  PYTHONPATH="/some/other/pythonpath" run ./result-print-PYTHONPATH/bin/print-PYTHONPATH
  assert_success
  assert_output --regexp "^PYTHONPATH is /nix/store/[^:/]*-environment-build-print-PYTHONPATH/lib/python3.14/site-packages$"
}

# PYTHONPATH precedes site-packages on sys.path, so setting it for a venv would
# put the runtime environment's requests ahead of whatever the venv installed.
# The caller's value is removed too, as it is for every other output.
@test "Build wrapper unsets PYTHONPATH for a venv-shaped output" {
  skip_x86_64_darwin_replay
  python_builds_setup

  "$FLOX_BIN" build venv-app

  PYTHONPATH="/some/other/pythonpath" run ./result-venv-app/bin/venv-app
  assert_success
  assert_line "PYTHONPATH is unset"
  assert_line --regexp "^prefix is /nix/store/[^/]*-venv-app-[0-9.]+$"
  assert_line "Cannot import requests"
}

# No mocked catalog package ships an interpreter without site-packages, so
# fabricate one, as the profile.d test above does.
@test "Build wrapper unsets PYTHONPATH when the environment has no site-packages" {
  _wrapper="${FLOX_INTERPRETER_WRAPPER?}"

  fake_env="$BATS_TEST_TMPDIR/env"
  mkdir -p "$fake_env/bin" "$fake_env/etc/profile.d"
  cp -RL "$_wrapper/etc/profile.d/." "$fake_env/etc/profile.d/"
  # Stands in for python3's version query; the env has no lib/python3.99.
  cat > "$fake_env/bin/python3" <<'EOF'
#!/usr/bin/env bash
echo "3.99"
EOF
  chmod +x "$fake_env/bin/python3"

  PYTHONPATH="/some/other/pythonpath" run "$_wrapper/wrapper" --env "$fake_env" -- \
    bash -c 'echo "PYTHONPATH is ${PYTHONPATH-unset}"'
  assert_success
  assert_output "PYTHONPATH is unset"
}

# ---------------------------------------------------------------------------- #
