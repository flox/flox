#! /usr/bin/env bats
# -*- mode: bats; -*-
# ============================================================================ #
#
# Test the `flox activate' subcommand.
# We are especially interested in ensuring that the activation script works
# with most common shells, since that routine will be executed using the users
# running shell.
#
#
# ---------------------------------------------------------------------------- #

load test_support.bash

# bats file_tags=activate

# ---------------------------------------------------------------------------- #

setup_file() {
  common_file_setup
}

# ---------------------------------------------------------------------------- #

# Helpers for project based tests.

project_setup_common() {
  export PROJECT_DIR="${BATS_TEST_TMPDIR?}/project-${BATS_TEST_NUMBER?}"
  export PROJECT_NAME="${PROJECT_DIR##*/}"

  rm -rf "$PROJECT_DIR"
  mkdir -p "$PROJECT_DIR"
  pushd "$PROJECT_DIR" >/dev/null || return

}

# setup with catalog
project_setup() {
  project_setup_common
  "$FLOX_BIN" init -d "$PROJECT_DIR"
}

project_teardown() {
  popd >/dev/null || return
  rm -rf "${PROJECT_DIR?}"
  unset PROJECT_DIR
  unset PROJECT_NAME
}

# Wait for a backgrounded activation to start, signalled by a blocking writing
# to a FIFO file.
# $1: background_pid
#       This PID must be in a new process group otherwise this will kill bats as
#       well
# $2: (optional) timeout
wait_for_background_activation() {
  background_pid="${1?}"
  shift
  timeout="${1:-2s}"
  fifo_file="activate_started_fifo"
  output_file="output"

  timeout "$timeout" cat "$fifo_file" || (
    echo "Background activation did not start within timeout: $timeout" >&2
    # activate may be running a command like bash -c "cmd1 && cmd2"
    # Bash won't kill its children when it receives SIGTERM,
    # so we need to kill the whole process group.
    background_group="$(ps -o pgid= -p "$background_pid")"
    kill -SIGTERM -"$background_group"
    [ -f "$output_file" ] && cat "$output_file" >&2
    exit 1
  )
}

# ---------------------------------------------------------------------------- #

setup() {
  common_test_setup
  home_setup test # Isolate $HOME for each test.
  user_dotfiles_setup

  # concurrent pkgdb database creation
  # todo: still needed now that there is no pkgdb?
  setup_isolated_flox

  # An empty recording that is not a catch-all, so the replay server answers
  # the default-systems request itself while locking.
  export _FLOX_USE_CATALOG_MOCK="$MANUALLY_GENERATED/store/empty.yaml"
}
teardown() {
  # fifo is in PROJECT_DIR and keeps executive running,
  # so cat_teardown_fifo must be run before wait_for_activations and
  # project_teardown
  cat_teardown_fifo
  # Cleaning up the `BATS_TEST_TMPDIR` occasionally fails,
  # because of an 'env-registry.json' that gets concurrently written
  # by the executive as the activation terminates.
  if [ -n "${PROJECT_DIR:-}" ]; then
    # Not all tests call project_setup
    wait_for_activations "$PROJECT_DIR" || return 1
    project_teardown
  fi
  common_test_teardown
}

# ---------------------------------------------------------------------------- #

# Some constants

export VARS=$(
  cat <<EOF
[vars]
foo = "baz"
EOF
)

# `alpha` references `omega`, which sorts after it. The reference must resolve
# regardless of the entries' alphabetical order.
export VARS_INTERPOLATED=$(
  cat <<'EOF'
[vars]
alpha = "${omega}-suffix"
omega = "base"
EOF
)

export VARS_CYCLE=$(
  cat <<'EOF'
[vars]
foo = "${bar}"
bar = "${foo}"
EOF
)

export HELLO_PROFILE_SCRIPT=$(
  cat <<-EOF
[profile]
common = """
  echo "sourcing profile.common";
"""
bash = """
  echo "sourcing profile.bash";
"""
fish = """
  echo "sourcing profile.fish";
"""
tcsh = """
  echo "sourcing profile.tcsh";
"""
zsh = """
  echo "sourcing profile.zsh";
"""
EOF
)

export VARS_HOOK_SCRIPT=$(
  cat <<EOF
[hook]
on-activate = """
  echo "sourcing hook.on-activate";
"""
EOF
)

export VARS_HOOK_SCRIPT_ECHO_FOO=$(
  cat <<EOF
[hook]
on-activate = """
  echo "sourcing hook.on-activate";
  echo \$foo;
"""
EOF
)

HOOK_ONLY_ONCE="$(cat << "EOF"
  version = 1

  [hook]
  on-activate = """
    if [ -n "$_already_ran_hook_on_activate" ]; then
      echo "ERROR: hook section sourced twice"
      exit 1
    else
      echo "sourcing hook.on-activate for first time"
    fi
    export _already_ran_hook_on_activate=1
  """
EOF
)"

# ---------------------------------------------------------------------------- #

# bats test_tags=activate,activate:path,activate:path:bash
@test "bash: interactive activate puts package in path" {
  skip_x86_64_darwin_replay
  project_setup
  export _FLOX_USE_CATALOG_MOCK="$GENERATED_DATA/resolve/hello.yaml"
  run "$FLOX_BIN" install -d "$PROJECT_DIR" hello
  assert_success
  assert_output --partial "✔ 'hello' installed to environment"
  FLOX_SHELL="bash" run -0 expect "$TESTS_DIR/activate/interactive-hello.exp" "$PROJECT_DIR"
  assert_output --regexp "bin/hello"
  refute_output "not found"
}

# bats test_tags=activate,activate:path,activate:path:fish
@test "fish: interactive activate puts package in path" {
  skip_x86_64_darwin_replay
  project_setup
  export _FLOX_USE_CATALOG_MOCK="$GENERATED_DATA/resolve/hello.yaml"
  run "$FLOX_BIN" install -d "$PROJECT_DIR" hello
  assert_success
  FLOX_SHELL="fish" run -0 expect "$TESTS_DIR/activate/interactive-hello.exp" "$PROJECT_DIR"
  assert_output --regexp "bin/hello"
  refute_output "not found"
}

# bats test_tags=activate,activate:path,activate:path:tcsh
@test "tcsh: interactive activate puts package in path" {
  skip_x86_64_darwin_replay
  project_setup
  export _FLOX_USE_CATALOG_MOCK="$GENERATED_DATA/resolve/hello.yaml"
  run "$FLOX_BIN" install -d "$PROJECT_DIR" hello
  assert_success
  assert_output --partial "✔ 'hello' installed to environment"
  FLOX_SHELL="tcsh" run -0 expect "$TESTS_DIR/activate/interactive-hello.exp" "$PROJECT_DIR"
  assert_output --regexp "bin/hello"
  refute_output "not found"
}

# bats test_tags=activate,activate:path,activate:path:zsh
@test "zsh: interactive activate puts package in path" {
  skip_x86_64_darwin_replay
  project_setup
  export _FLOX_USE_CATALOG_MOCK="$GENERATED_DATA/resolve/hello.yaml"
  run "$FLOX_BIN" install -d "$PROJECT_DIR" hello
  assert_success
  assert_output --partial "✔ 'hello' installed to environment"

  FLOX_SHELL="zsh" run -0 expect "$TESTS_DIR/activate/interactive-hello.exp" "$PROJECT_DIR"
  assert_output --regexp "bin/hello"
  refute_output "not found"
}

# ---------------------------------------------------------------------------- #

@test "zsh: interactive activate works with VCS plugins" {
  skip_x86_64_darwin_replay
  project_setup

  # TODO: https://github.com/flox/flox/issues/2164
  run find "${HOME}" -type f -exec grep -qs 'Setting PATH' {} \; -delete
  assert_success

  # `vcs_info` and similar plugins check `$commands` which will re-populate
  # the `hash` table if any of the `nohash*` options are not set but setting
  # `nohashlistall` will prevent them from finding VCS commands altogether.
  cat > "${HOME}/.zshrc" <<EOF
autoload -Uz add-zsh-hook vcs_info
add-zsh-hook precmd vcs_info
export PS1="$KNOWN_PROMPT"
EOF

  # Mimic a different `hello` coming from an outside PATH.
  EXTERNAL_PATH="${PROJECT_DIR}/system_bin"
  mkdir "${EXTERNAL_PATH}"
  cat > "${EXTERNAL_PATH}/hello" <<'EOF'
#!/usr/bin/env bash
echo "Hello, from EXTERNAL_PATH"
EOF
  chmod +x "${EXTERNAL_PATH}/hello"

  # Set PATH here, rather than on the command, because `/etc/zshenv` can
  # reintroduce the system path at the front which might already have `hello`.
  cat > "${HOME}/.zshenv" <<EOF
export PATH="${EXTERNAL_PATH}:${PATH}"
EOF

  # Verify that `hello` shadows an existing PATH after being installed to the
  # environment from the same shell session.
  FLOX_SHELL="zsh" NO_COLOR=1 \
    _FLOX_USE_CATALOG_MOCK="$GENERATED_DATA/resolve/hello.yaml" \
    run expect "$TESTS_DIR/activate/activate-command.exp" "$PROJECT_DIR" \
    'hello && ${FLOX_BIN} --quiet install hello && hello'

  assert_success
  # Before install.
  assert_line --partial "Hello, from EXTERNAL_PATH"
  # After install.
  assert_line --partial "Hello, world!"

  # Verify that `vcs_info` can still find `git`.
  git init --initial-branch=main "${PROJECT_DIR}"
  # Use `git` from `flox-cli-tests` rather than creating a package mock.
  GIT_PATH="$(dirname $(which git))"
  FLOX_SHELL="zsh" PATH="${GIT_PATH}:${PATH}" \
    run expect "$TESTS_DIR/activate/activate-command.exp" "$PROJECT_DIR" \
    'echo "vcs_info: ${vcs_info_msg_0_}"'

  assert_success
  assert_line --partial "vcs_info:  (git)-[main]-"
}
# ---------------------------------------------------------------------------- #

# The following battery of tests ensure that the activation script invokes
# the expected hook and profile scripts for the bash and zsh shells, and
# in each of the following four scenarios:
#
# 1. in the interactive case, simulated using `activate.exp`
# 2. in the default command case, invoking the shell primitive `:` (a no-op)
# 3. in the `--noprofile` command case, again invoking the shell primitive `:`
#
# The question of whether to continue support for the --noprofile
# case is still open for discussion, but the tests are included here to ensure
# that the current behavior is consistent and predictable.

# bats test_tags=activate,activate:hook,activate:hook:bash
@test "bash: interactive activate runs profile scripts" {
  project_setup
  # calls init
  sed -i -e "s/^\[profile\]/${HELLO_PROFILE_SCRIPT//$'\n'/\\n}/" "$PROJECT_DIR/.flox/env/manifest.toml"
  sed -i -e "s/^\[hook\]/${VARS_HOOK_SCRIPT//$'\n'/\\n}/" "$PROJECT_DIR/.flox/env/manifest.toml"

  FLOX_SHELL="bash" run -0 expect "$TESTS_DIR/activate/activate.exp" "$PROJECT_DIR"
  assert_success
  assert_output --partial "sourcing hook.on-activate"
  assert_output --partial "sourcing profile.common"
  assert_output --partial "sourcing profile.bash"
  refute_output --partial "sourcing profile.fish"
  refute_output --partial "sourcing profile.tcsh"
  refute_output --partial "sourcing profile.zsh"
}

# bats test_tags=activate,activate:hook,activate:hook:bash
@test "bash: command activate runs profile scripts" {
  project_setup
  sed -i -e "s/^\[profile\]/${HELLO_PROFILE_SCRIPT//$'\n'/\\n}/" "$PROJECT_DIR/.flox/env/manifest.toml"
  sed -i -e "s/^\[hook\]/${VARS_HOOK_SCRIPT//$'\n'/\\n}/" "$PROJECT_DIR/.flox/env/manifest.toml"

  FLOX_SHELL="bash" NO_COLOR=1 run $FLOX_BIN activate --dir "$PROJECT_DIR" -c :
  assert_success
  assert_output --partial "sourcing hook.on-activate"
  assert_output --partial "sourcing profile.common"
  assert_output --partial "sourcing profile.bash"
  refute_output --partial "sourcing profile.fish"
  refute_output --partial "sourcing profile.tcsh"
  refute_output --partial "sourcing profile.zsh"
}

# bats test_tags=activate:standalone
@test "activation script can be run directly" {
  project_setup
  sed -i -e "s/^\[profile\]/${HELLO_PROFILE_SCRIPT//$'\n'/\\n}/" "$PROJECT_DIR/.flox/env/manifest.toml"
  sed -e "s/^\[hook\]/${VARS_HOOK_SCRIPT//$'\n'/\\n}/" "$PROJECT_DIR/.flox/env/manifest.toml" | "$FLOX_BIN" edit -f -

  # Test running the activate script directly in various forms.
  export _FLOX_SHELL_FORCE="bash"
  NO_COLOR=1 run $PROJECT_DIR/.flox/run/$NIX_SYSTEM.$PROJECT_NAME-run/activate --env $PROJECT_DIR/.flox/run/$NIX_SYSTEM.$PROJECT_NAME-run -c :
  assert_success
  assert_output --partial "sourcing hook.on-activate"
  NO_COLOR=1 run $PROJECT_DIR/.flox/run/$NIX_SYSTEM.$PROJECT_NAME-dev/activate --env $PROJECT_DIR/.flox/run/$NIX_SYSTEM.$PROJECT_NAME-dev -c :
  assert_success
  NO_COLOR=1 run $PROJECT_DIR/.flox/run/$NIX_SYSTEM.$PROJECT_NAME-dev/activate --env $PROJECT_DIR/.flox/run/$NIX_SYSTEM.$PROJECT_NAME-dev -c true
  assert_success
  NO_COLOR=1 run $PROJECT_DIR/.flox/run/$NIX_SYSTEM.$PROJECT_NAME-dev/activate --env $PROJECT_DIR/.flox/run/$NIX_SYSTEM.$PROJECT_NAME-dev --command true
  assert_success
  NO_COLOR=1 run $PROJECT_DIR/.flox/run/$NIX_SYSTEM.$PROJECT_NAME-dev/activate --env $PROJECT_DIR/.flox/run/$NIX_SYSTEM.$PROJECT_NAME-dev true
  assert_success
  NO_COLOR=1 run $PROJECT_DIR/.flox/run/$NIX_SYSTEM.$PROJECT_NAME-dev/activate --env $PROJECT_DIR/.flox/run/$NIX_SYSTEM.$PROJECT_NAME-dev -- true
  assert_success
}

# bats test_tags=activate:standalone
@test "activation script can use packages from PATH when run directly" {
  skip_x86_64_darwin_replay
  project_setup
  _FLOX_USE_CATALOG_MOCK="$GENERATED_DATA/resolve/hello.yaml" "$FLOX_BIN" install hello

  # Verify that running the activate script directly can access installed packages.
  NO_COLOR=1 run $PROJECT_DIR/.flox/run/$NIX_SYSTEM.$PROJECT_NAME-dev/activate --env $PROJECT_DIR/.flox/run/$NIX_SYSTEM.$PROJECT_NAME-dev -- hello
  assert_success
  assert_output --partial "Hello, world!"
  NO_COLOR=1 run $PROJECT_DIR/.flox/run/$NIX_SYSTEM.$PROJECT_NAME-dev/activate --env $PROJECT_DIR/.flox/run/$NIX_SYSTEM.$PROJECT_NAME-dev --command hello
  assert_success
  assert_output --partial "Hello, world!"
}

# bats test_tags=activate:standalone
@test "activation works with env -i (empty environment)" {
  skip_x86_64_darwin_replay
  project_setup
  _FLOX_USE_CATALOG_MOCK="$GENERATED_DATA/resolve/hello.yaml" "$FLOX_BIN" install hello

  # Current recommendation for isolating environments:
  # https://github.com/flox/flox/issues/2447
  # Thread the suite's dummy token through `env -i` so the run stays "logged
  # in" and the startup reminder doesn't break the exact output assertion.
  run env -i FLOX_DISABLE_METRICS=true FLOX_FLOXHUB_TOKEN="$FLOX_FLOXHUB_TOKEN" "$FLOX_BIN" activate -d "$PROJECT_DIR" -- hello
  assert_success
  assert_output "Hello, world!"
}

# bats test_tags=activate,activate:hook,activate:hook:fish
@test "fish: interactive activate runs profile scripts" {
  project_setup
  # calls init
  sed -i -e "s/^\[profile\]/${HELLO_PROFILE_SCRIPT//$'\n'/\\n}/" "$PROJECT_DIR/.flox/env/manifest.toml"
  sed -i -e "s/^\[hook\]/${VARS_HOOK_SCRIPT//$'\n'/\\n}/" "$PROJECT_DIR/.flox/env/manifest.toml"

  FLOX_SHELL="fish" run -0 expect "$TESTS_DIR/activate/activate.exp" "$PROJECT_DIR"
  assert_success
  assert_output --partial "sourcing hook.on-activate"
  assert_output --partial "sourcing profile.common"
  refute_output --partial "sourcing profile.bash"
  assert_output --partial "sourcing profile.fish"
  refute_output --partial "sourcing profile.tcsh"
  refute_output --partial "sourcing profile.zsh"
}

# bats test_tags=activate,activate:hook,activate:hook:fish
@test "fish: command activate runs profile scripts" {
  project_setup
  sed -i -e "s/^\[profile\]/${HELLO_PROFILE_SCRIPT//$'\n'/\\n}/" "$PROJECT_DIR/.flox/env/manifest.toml"
  sed -i -e "s/^\[hook\]/${VARS_HOOK_SCRIPT//$'\n'/\\n}/" "$PROJECT_DIR/.flox/env/manifest.toml"

  FLOX_SHELL="fish" NO_COLOR=1 run $FLOX_BIN activate --dir "$PROJECT_DIR" -c :
  assert_success
  assert_output --partial "sourcing hook.on-activate"
  assert_output --partial "sourcing profile.common"
  refute_output --partial "sourcing profile.bash"
  assert_output --partial "sourcing profile.fish"
  refute_output --partial "sourcing profile.tcsh"
  refute_output --partial "sourcing profile.zsh"
}


# bats test_tags=activate,activate:hook,activate:hook:tcsh
@test "tcsh: interactive activate runs profile scripts" {
  project_setup
  # calls init
  sed -i -e "s/^\[profile\]/${HELLO_PROFILE_SCRIPT//$'\n'/\\n}/" "$PROJECT_DIR/.flox/env/manifest.toml"
  sed -i -e "s/^\[hook\]/${VARS_HOOK_SCRIPT//$'\n'/\\n}/" "$PROJECT_DIR/.flox/env/manifest.toml"

  FLOX_SHELL="tcsh" run -0 expect "$TESTS_DIR/activate/activate.exp" "$PROJECT_DIR"
  assert_success
  assert_output --partial "sourcing hook.on-activate"
  assert_output --partial "sourcing profile.common"
  refute_output --partial "sourcing profile.bash"
  refute_output --partial "sourcing profile.fish"
  assert_output --partial "sourcing profile.tcsh"
  refute_output --partial "sourcing profile.zsh"
}

# bats test_tags=activate,activate:hook,activate:hook:tcsh
@test "tcsh: command activate runs profile scripts" {
  project_setup
  sed -i -e "s/^\[profile\]/${HELLO_PROFILE_SCRIPT//$'\n'/\\n}/" "$PROJECT_DIR/.flox/env/manifest.toml"
  sed -i -e "s/^\[hook\]/${VARS_HOOK_SCRIPT//$'\n'/\\n}/" "$PROJECT_DIR/.flox/env/manifest.toml"

  FLOX_SHELL="tcsh" NO_COLOR=1 run $FLOX_BIN activate --dir "$PROJECT_DIR" -c :
  assert_success
  assert_output --partial "sourcing hook.on-activate"
  assert_output --partial "sourcing profile.common"
  refute_output --partial "sourcing profile.bash"
  refute_output --partial "sourcing profile.fish"
  assert_output --partial "sourcing profile.tcsh"
  refute_output --partial "sourcing profile.zsh"
}

# bats test_tags=activate,activate:hook,activate:hook:zsh
@test "zsh: interactive activate runs profile scripts" {
  project_setup
  sed -i -e "s/^\[profile\]/${HELLO_PROFILE_SCRIPT//$'\n'/\\n}/" "$PROJECT_DIR/.flox/env/manifest.toml"
  sed -i -e "s/^\[hook\]/${VARS_HOOK_SCRIPT//$'\n'/\\n}/" "$PROJECT_DIR/.flox/env/manifest.toml"


  # FLOX_SHELL="zsh" run -0 bash -c "echo exit | $FLOX_CLI activate --dir $PROJECT_DIR";
  FLOX_SHELL="zsh" run -0 expect "$TESTS_DIR/activate/activate.exp" "$PROJECT_DIR"
  assert_success
  assert_output --partial "sourcing hook.on-activate"
  assert_output --partial "sourcing profile.common"
  refute_output --partial "sourcing profile.bash"
  refute_output --partial "sourcing profile.fish"
  refute_output --partial "sourcing profile.tcsh"
  assert_output --partial "sourcing profile.zsh"
}

# bats test_tags=activate,activate:hook,activate:hook:zsh
@test "zsh: command activate runs profile scripts" {
  project_setup
  sed -i -e "s/^\[profile\]/${HELLO_PROFILE_SCRIPT//$'\n'/\\n}/" "$PROJECT_DIR/.flox/env/manifest.toml"
  sed -i -e "s/^\[hook\]/${VARS_HOOK_SCRIPT//$'\n'/\\n}/" "$PROJECT_DIR/.flox/env/manifest.toml"

  FLOX_SHELL="zsh" NO_COLOR=1 run $FLOX_BIN activate --dir "$PROJECT_DIR" -c :
  assert_success
  assert_output --partial "sourcing hook.on-activate"
  assert_output --partial "sourcing profile.common"
  refute_output --partial "sourcing profile.bash"
  refute_output --partial "sourcing profile.fish"
  refute_output --partial "sourcing profile.tcsh"
  assert_output --partial "sourcing profile.zsh"
}

# ---------------------------------------------------------------------------- #

# bats test_tags=activate,activate:hook,activate:hook:bash
@test "bash: activate runs hook only once in nested activation" {
  project_setup

  MANIFEST_CONTENTS="$(cat << "EOF"
    version = 1
    [hook]
    on-activate = """
      echo "sourcing hook.on-activate"
    """
EOF
  )"

  echo "$MANIFEST_CONTENTS" | "$FLOX_BIN" edit -f -

  # Don't use run or assert_output because we can't use them for
  # shells other than bash.
  cat <<'EOF' | bash
    eval "$("$FLOX_BIN" activate 2>"$PROJECT_DIR/stderr_1")"
    [[ "$(cat "$PROJECT_DIR/stderr_1")" == *"sourcing hook.on-activate"* ]]
    eval "$("$FLOX_BIN" activate 2>"$PROJECT_DIR/stderr_2")"
    [[ "$(cat "$PROJECT_DIR/stderr_2")" != *"sourcing hook.on-activate"* ]]
EOF
}

# bats test_tags=activate,activate:hook,activate:hook:fish
@test "fish: activate runs hook only once in nested activation" {
  project_setup

  MANIFEST_CONTENTS="$(cat << "EOF"
    version = 1
    [hook]
    on-activate = """
      echo "sourcing hook.on-activate"
    """
EOF
  )"

  echo "$MANIFEST_CONTENTS" | "$FLOX_BIN" edit -f -

  # Don't use run or assert_output because we can't use them for
  # shells other than bash.
  cat <<'EOF' | fish
    eval "$("$FLOX_BIN" activate 2>"$PROJECT_DIR/stderr_1")"
    grep -q "sourcing hook.on-activate" "$PROJECT_DIR/stderr_1"
    eval "$("$FLOX_BIN" activate 2>"$PROJECT_DIR/stderr_2")"
    if grep -q "sourcing hook.on-activate" "$PROJECT_DIR/stderr_2"
      exit 1
    end
EOF
}

# bats test_tags=activate,activate:hook,activate:hook:tcsh
@test "tcsh: activate runs hook only once in nested activation" {
  project_setup

  MANIFEST_CONTENTS="$(cat << "EOF"
    version = 1
    [hook]
    on-activate = """
      echo "sourcing hook.on-activate"
    """
EOF
  )"

  echo "$MANIFEST_CONTENTS" | "$FLOX_BIN" edit -f -

  # Don't use run or assert_output because we can't use them for
  # shells other than bash.
  cat <<'EOF' | tcsh
    eval "`$FLOX_BIN activate`" |& tee "$PROJECT_DIR/stderr_1"
    grep -q "sourcing hook.on-activate" "$PROJECT_DIR/stderr_1"
    "$FLOX_BIN" activate | grep -q "sourcing hook.on-activate"
    if ($? == 0) then
      exit 1
    endif
EOF
}

# bats test_tags=activate,activate:hook,activate:hook:zsh
@test "zsh: activate runs hook only once in nested activations" {
  project_setup

  MANIFEST_CONTENTS="$(cat << "EOF"
    version = 1
    [hook]
    on-activate = """
      echo "sourcing hook.on-activate"
    """
EOF
  )"

  echo "$MANIFEST_CONTENTS" | "$FLOX_BIN" edit -f -

  # Don't use run or assert_output because we can't use them for
  # shells other than bash.
  cat <<'EOF' | zsh
    eval "$("$FLOX_BIN" activate 2>"$PROJECT_DIR/stderr_1")"
    [[ "$(cat "$PROJECT_DIR/stderr_1")" == *"sourcing hook.on-activate"* ]]
    eval "$("$FLOX_BIN" activate 2>"$PROJECT_DIR/stderr_2")"
    [[ "$(cat "$PROJECT_DIR/stderr_2")" != *"sourcing hook.on-activate"* ]]
EOF
}

flox_prompt_environments_shows_layered_correctly() {
  local shell="${1?}"
  local activate1 activate2

  "$FLOX_BIN" init --name first
  "$FLOX_BIN" init -d "${PROJECT_DIR}/second"

  case "$shell" in
    bash | zsh)
      activate1='eval "$("$FLOX_BIN" activate)"'
      activate2='eval "$("$FLOX_BIN" activate -d "$PROJECT_DIR/second")"'
      ;;
    fish)
      activate1='eval ("$FLOX_BIN" activate)'
      activate2='eval ("$FLOX_BIN" activate -d "$PROJECT_DIR/second")'
      ;;
    tcsh)
      activate1="eval \"\`$FLOX_BIN activate\`\""
      activate2="eval \"\`$FLOX_BIN activate -d $PROJECT_DIR/second\`\""
      ;;
    *)
      echo "Unsupported shell: ${shell}"
      exit 1
      ;;
  esac

  cat <<EOF | "$shell"
$activate1
echo "First: \$FLOX_PROMPT_ENVIRONMENTS" > "$PROJECT_DIR/prompt1"
$activate2
echo "Second: \$FLOX_PROMPT_ENVIRONMENTS" > "$PROJECT_DIR/prompt2"
EOF

  run cat "$PROJECT_DIR/prompt1"
  assert_output "First: first"

  run cat "$PROJECT_DIR/prompt2"
  assert_output "Second: second first"
}

# bats test_tags=activate,activate:prompt
@test "FLOX_PROMPT_ENVIRONMENTS shows layered environments correctly (bash)" {
  project_setup_common
  flox_prompt_environments_shows_layered_correctly bash
}

# bats test_tags=activate,activate:prompt
@test "FLOX_PROMPT_ENVIRONMENTS shows layered environments correctly (fish)" {
  project_setup_common
  flox_prompt_environments_shows_layered_correctly fish
}

# bats test_tags=activate,activate:prompt
@test "FLOX_PROMPT_ENVIRONMENTS shows layered environments correctly (zsh)" {
  project_setup_common
  flox_prompt_environments_shows_layered_correctly zsh
}

# bats test_tags=activate,activate:prompt
@test "FLOX_PROMPT_ENVIRONMENTS shows layered environments correctly (tcsh)" {
  project_setup_common
  flox_prompt_environments_shows_layered_correctly tcsh
}

# ---------------------------------------------------------------------------- #

# bats test_tags=activate,activate:hook,activate:hook:bash
@test "bash: activate runs profile only once with repeated in-place activation" {
  project_setup

  MANIFEST_CONTENTS="$(cat << "EOF"
    version = 1
    [profile]
    bash = """
      echo "sourcing profile.bash"
    """
EOF
  )"

  echo "$MANIFEST_CONTENTS" | "$FLOX_BIN" edit -f -

  # Don't use run or assert_output because we can't use them for
  # shells other than bash.
  cat <<'EOF' | bash
    eval "$($FLOX_BIN activate)" > "$PROJECT_DIR/output_1" 2>&1
    if ! grep -q "sourcing profile.bash" "$PROJECT_DIR/output_1"; then
      echo "Profile script was not sourced, which is not expected."
      exit 1
    fi
    eval "$($FLOX_BIN activate)" > "$PROJECT_DIR/output_2" 2>&1
    if grep -q "sourcing profile.bash" "$PROJECT_DIR/output_2"; then
      echo "Profile script was sourced again, which is not expected."
      exit 1
    fi
EOF
}

# bats test_tags=activate,activate:hook,activate:hook:fish
@test "fish: activate runs profile only once with repeated in-place activation" {
  project_setup

  MANIFEST_CONTENTS="$(cat << "EOF"
    version = 1
    [profile]
    fish = """
      echo "sourcing profile.fish"
    """
EOF
  )"

  echo "$MANIFEST_CONTENTS" | "$FLOX_BIN" edit -f -

  # TODO: this gives unhelpful failures
  cat <<'EOF' | fish
    set output "$(eval "$("$FLOX_BIN" activate)")"
    echo "$output" | string match "sourcing profile.fish"
    set output "$(eval "$("$FLOX_BIN" activate)")"
    echo "$output" | not string match "sourcing profile.fish"
EOF
}

# bats test_tags=activate,activate:hook,activate:hook:tcsh
@test "tcsh: activate runs profile only once with repeated in-place activation" {
  project_setup

  MANIFEST_CONTENTS="$(cat << "EOF"
    version = 1
    [profile]
    tcsh = """
      echo "sourcing profile.tcsh"
    """
EOF
  )"

  echo "$MANIFEST_CONTENTS" | "$FLOX_BIN" edit -f -

  # Don't use run or assert_output because we can't use them for
  # shells other than bash.
  cat <<'EOF' | tcsh
    eval "`$FLOX_BIN activate`" >& "$PROJECT_DIR/output_1"
    grep -q "sourcing profile.tcsh" "$PROJECT_DIR/output_1"
    if ($? != 0) then
      echo "Profile script was not sourced, which is not expected."
      exit 1
    endif
    eval "`$FLOX_BIN activate`" >& "$PROJECT_DIR/output_2"
    grep -q "sourcing profile.tcsh" "$PROJECT_DIR/output_2"
    if ($? == 0) then
      echo "Profile script was sourced again, which is not expected."
      exit 1
    endif
EOF
}

# bats test_tags=activate,activate:hook,activate:hook:zsh
@test "zsh: activate runs profile only once with repeated in-place activation" {
  project_setup

  MANIFEST_CONTENTS="$(cat << "EOF"
    version = 1
    [profile]
    zsh = """
      echo "sourcing profile.zsh"
    """
EOF
  )"

  echo "$MANIFEST_CONTENTS" | "$FLOX_BIN" edit -f -

  # TODO: this gives unhelpful failures
  cat <<'EOF' | zsh
    eval "$($FLOX_BIN activate)" > "$PROJECT_DIR/output_1" 2>&1
    if ! grep -q "sourcing profile.zsh" "$PROJECT_DIR/output_1"; then
      echo "Profile script was not sourced, which is not expected."
      exit 1
    fi
    eval "$($FLOX_BIN activate)" > "$PROJECT_DIR/output_2" 2>&1
    if grep -q "sourcing profile.zsh" "$PROJECT_DIR/output_2"; then
      echo "Profile script was sourced again, which is not expected."
      exit 1
    fi
EOF
}

# ---------------------------------------------------------------------------- #

# bats test_tags=activate,activate:once
@test "bash: activate command-mode runs hook and profile scripts only once" {
  project_setup
  "$FLOX_BIN" edit -f "$BATS_TEST_DIRNAME/activate/only-once.toml"

  FLOX_SHELL="bash" NO_COLOR=1 run "$FLOX_BIN" activate -c :
  assert_success
  refute_output --partial "ERROR"
  assert_output --partial "sourcing hook.on-activate for first time"
  assert_output --partial "sourcing profile.bash for first time"
  refute_output --partial "sourcing profile.zsh for first time"
}

# bats test_tags=activate,activate:once
@test "bash: interactive activate runs hook and profile scripts only once" {
  project_setup
  "$FLOX_BIN" edit -f "$BATS_TEST_DIRNAME/activate/only-once.toml"

  FLOX_SHELL="bash" run -0 expect "$TESTS_DIR/activate/activate.exp" "$PROJECT_DIR"
  assert_success
  refute_output --partial "ERROR"
  assert_output --partial "sourcing hook.on-activate for first time"
  assert_output --partial "sourcing profile.bash for first time"
  refute_output --partial "sourcing profile.zsh for first time"
}

# bats test_tags=activate,activate:once
@test "zsh: activate command-mode runs hook and profile scripts only once" {
  project_setup
  "$FLOX_BIN" edit -f "$BATS_TEST_DIRNAME/activate/only-once.toml"

  FLOX_SHELL="zsh" NO_COLOR=1 run "$FLOX_BIN" activate -c :
  assert_success
  refute_output --partial "ERROR"
  assert_output --partial "sourcing hook.on-activate for first time"
  refute_output --partial "sourcing profile.bash for first time"
  assert_output --partial "sourcing profile.zsh for first time"
}

# bats test_tags=activate,activate:once
@test "zsh: interactive activate runs hook and profile scripts only once" {
  project_setup
  "$FLOX_BIN" edit -f "$BATS_TEST_DIRNAME/activate/only-once.toml"

  FLOX_SHELL="zsh" run -0 expect "$TESTS_DIR/activate/activate.exp" "$PROJECT_DIR"
  assert_success
  refute_output --partial "ERROR"
  assert_output --partial "sourcing hook.on-activate for first time"
  refute_output --partial "sourcing profile.bash for first time"
  assert_output --partial "sourcing profile.zsh for first time"
}

# ---------------------------------------------------------------------------- #

# bats test_tags=activate,activate:rc:bash
@test "bash: activate respects ~/.bashrc" {
  project_setup
  echo "alias test_alias='echo testing'" >"$HOME/.bashrc.extra"

  FLOX_SHELL="bash" run -0 expect -d "$TESTS_DIR/activate/activate-command.exp" "$PROJECT_DIR" "type test_alias"
  assert_output --partial "test_alias is aliased to \`echo testing'"
}

# bats test_tags=activate,activate:fish,activate:rc:fish
@test "fish: activate respects ~/.config/fish/config.fish" {
  project_setup
  echo "alias test_alias='echo testing'" >"$HOME/.config/fish/config.fish.extra"

  FLOX_SHELL="fish" run -0 expect -d "$TESTS_DIR/activate/activate-command.exp" "$PROJECT_DIR" "type test_alias"
  # fish's liberal use of color codes forces us to use regex matching here,
  # and I've given up trying to match the single quotes. Here's the output
  # we're trying to match:
  #
  # function test_alias --wraps='echo testing' --description 'alias test_alias=echo testing'
  #
  # TODO: come up with a way to invoke fish with the "No colors" theme.
  assert_output --regexp \
    'function.*test_alias.*--wraps=.*echo testing.*--description.*alias test_alias=echo testing'
}

# bats test_tags=activate,activate:rc:tcsh
@test "tcsh: activate respects ~/.tcshrc" {
  project_setup
  echo 'alias test_alias "echo testing"' >"$HOME/.tcshrc.extra"

  FLOX_SHELL="tcsh" run -0 expect "$TESTS_DIR/activate/activate-command.exp" "$PROJECT_DIR" "alias test_alias"
  assert_line --partial "echo testing"
}

# bats test_tags=activate,activate:rc:zsh
@test "zsh: activate respects ~/.zshrc" {
  project_setup
  echo "alias test_alias='echo testing'" >"$HOME/.zshrc.extra"

  FLOX_SHELL="zsh" run -0 expect "$TESTS_DIR/activate/activate-command.exp" "$PROJECT_DIR" "type test_alias"
  assert_output --partial "test_alias is an alias for echo testing"
}

# bats test_tags=activate,activate:rc:zsh
@test "zsh: interactive activate respects history settings from dotfile" {
  project_setup

  # This should always work, even when Darwin sets a default in `/etc/zshrc`.
  echo 'HISTFILE=${PROJECT_DIR}/.alt_history' >"$HOME/.zshrc.extra"
  echo 'SHELL_SESSION_DIR=${PROJECT_DIR}/.alt_sessions' >>"$HOME/.zshrc.extra"


  FLOX_SHELL="zsh" NO_COLOR=1 \
    run expect "$TESTS_DIR/activate/activate-command.exp" "$PROJECT_DIR" 'echo HISTFILE=$HISTFILE && echo SHELL_SESSION_DIR=$SHELL_SESSION_DIR'
  assert_success
  assert_line --partial "HISTFILE=$PROJECT_DIR/.alt_history"
  assert_line --partial "SHELL_SESSION_DIR=$PROJECT_DIR/.alt_sessions"

  # Additionally it should never be an immutable storepath.
  refute_line --partial "HISTFILE=/nix/store/"
  refute_line --partial "SHELL_SESSION_DIR=/nix/store/"
}

# bats test_tags=activate,activate:rc:zsh
@test "zsh: interactive activate respects history settings from dotfile based on original ZDOTDIR" {
  project_setup

  # Mimic the default `/etc/zshrc` on Darwin prior to Nix being installed. We
  # have to do this in `~/.zshrc` because we can't mock `/etc/zshrc`. However we
  # apply the same `ZDOTDIR` logic to both, ensuring that it's not pointing at
  # our immutable storepath.
  echo 'HISTFILE=${ZDOTDIR:-$HOME}/.alt_history' >"$HOME/.zshrc.extra"
  echo 'SHELL_SESSION_DIR=${ZDOTDIR:-$HOME}/.alt_sessions' >>"$HOME/.zshrc.extra"


  FLOX_SHELL="zsh" NO_COLOR=1 \
    run expect "$TESTS_DIR/activate/activate-command.exp" "$PROJECT_DIR" 'echo HISTFILE=$HISTFILE && echo SHELL_SESSION_DIR=$SHELL_SESSION_DIR'
  assert_success
  assert_line --partial "HISTFILE=$HOME/.alt_history"
  assert_line --partial "SHELL_SESSION_DIR=$HOME/.alt_sessions"

  # Additionally it should never be an immutable storepath.
  refute_line --partial "HISTFILE=/nix/store/"
  refute_line --partial "SHELL_SESSION_DIR=/nix/store/"
}

# bats test_tags=activate,activate:rc:zsh
@test "zsh: interactive activate respects history settings from environment variable where available" {
  project_setup


  FLOX_SHELL="zsh" NO_COLOR=1 \
    HISTFILE="$PROJECT_DIR/.alt_history" \
    SHELL_SESSION_DIR="$PROJECT_DIR/.alt_sessions" \
    run expect "$TESTS_DIR/activate/activate-command.exp" "$PROJECT_DIR" 'echo HISTFILE=$HISTFILE && echo SHELL_SESSION_DIR=$SHELL_SESSION_DIR'
  assert_success

  # If the host configuration honours the environment variables then we do too.
  #
  # The majority of Linux distros don't ship with a default `/etc/zshrc` and will
  # return our custom value. So we expect a custom value when using Flox.
  #
  # Darwin, with or without Nix, ships with a default `/etc/zshrc` that returns
  # something other than our custom value. So we expect that default when using
  # Flox.
  CUSTOM_VALUE="/dev/null"
  HISTFILE_DEFAULT="$(HISTFILE=$CUSTOM_VALUE zsh -ic 'echo $HISTFILE')"
  SHELL_SESSION_DIR_DEFAULT="$(SHELL_SESSION_DIR=$CUSTOM_VALUE zsh -ic 'echo $SHELL_SESSION_DIR')"

  if [[ "$HISTFILE_DEFAULT" == "$CUSTOM_VALUE" ]]; then
    assert_line --partial "HISTFILE=${PROJECT_DIR}/.alt_history"
  else
    assert_line --partial "HISTFILE=${HISTFILE_DEFAULT}"
  fi

  if [[ "$SHELL_SESSION_DIR_DEFAULT=" == "$CUSTOM_VALUE" ]]; then
    assert_line --partial "SHELL_SESSION_DIR=${PROJECT_DIR}/.alt_sessions"
  else
    assert_line --partial "SHELL_SESSION_DIR=${SHELL_SESSION_DEFAULT}"
  fi

  # Additionally it should never be an immutable storepath.
  refute_line --partial "HISTFILE=/nix/store/"
  refute_line --partial "SHELL_SESSION_DIR=/nix/store/"
}

# bats test_tags=activate,activate:rc:zsh
@test "zsh: uses environment specific completion cache" {
  skip_x86_64_darwin_replay
  project_setup

  # First activation should generate the .zcompdump file.
  FLOX_SHELL="zsh" run "$FLOX_BIN" activate -v -c 'stat "$FLOX_ENV_CACHE/.zcompdump"'
  assert_success
  assert_output --partial "No existing compdump file found, regenerating"

  # Repeat activation should not regenerate the .zcompdump file.
  FLOX_SHELL="zsh" run "$FLOX_BIN" activate -v -c 'stat "$FLOX_ENV_CACHE/.zcompdump"'
  assert_success
  refute_output --partial "regenerating"

  # New packages that contain completions should regenerate the .zcompdump file.
  _FLOX_USE_CATALOG_MOCK="$GENERATED_DATA/resolve/fd.yaml" \
    "$FLOX_BIN" install fd
  FLOX_SHELL="zsh" run "$FLOX_BIN" activate -v -c 'stat "$FLOX_ENV_CACHE/.zcompdump"'
  assert_success
  assert_output --partial "Loading dump file skipped, regenerating"
}

# bats test_tags=activate,activate:rc:zsh
@test "zsh: deactivate restores pre-activation completions" {
  skip_x86_64_darwin_replay
  # `deactivate --print-script` needs the marker that hook registration
  # exports, so opt out of the suite-wide `disable_hook = true`.
  enable_prompt_hook
  project_setup
  _FLOX_USE_CATALOG_MOCK="$GENERATED_DATA/resolve/fd.yaml" \
    "$FLOX_BIN" install fd

  # A developer-shell auto-activation can leak `_FLOX_HOOK_*` vars into
  # bats; if they're set, activate.d/zsh treats this as a nested
  # activation and skips the dumpfile snapshot, so deactivate has
  # nothing to restore. CI inherits a clean env; clearing here keeps
  # the test reproducible locally.
  unset _FLOX_HOOK_SAVE_FPATH _FLOX_HOOK_SAVE_COMPINIT_DUMPFILE _FLOX_HOOK_DIFF
  run zsh -c "
    export FLOX_SHELL=\$(command -v zsh)
    autoload -Uz compinit
    compinit
    print -- \"baseline: \${_comps[fd]:-none}\"
    eval \"\$($FLOX_BIN activate -d $PROJECT_DIR)\"
    print -- \"activated: \${_comps[fd]:-none}\"
    eval \"\$($FLOX_BIN deactivate --print-script \"\$_FLOX_INVOCATION_TYPES\")\"
    print -- \"deactivated: \${_comps[fd]:-none}\"
  "
  assert_success
  assert_line "baseline: none"
  assert_line "activated: _fd"
  assert_line "deactivated: none"
}

# bats test_tags=activate,activate:rc:zsh
@test "zsh: deactivate inner activation cleans up completions" {
  skip_x86_64_darwin_replay
  # `deactivate --print-script` needs the marker that hook registration
  # exports, so opt out of the suite-wide `disable_hook = true`.
  enable_prompt_hook
  # PROJECT_DIR (outer env): no packages — fd must NOT be available from
  # the outer env so we can verify the inner deactivation removes it.
  project_setup

  # Inner env: install fd so its completions appear when activated.
  local inner_dir="${BATS_TEST_TMPDIR}/inner-${BATS_TEST_NUMBER}"
  mkdir -p "$inner_dir"
  "$FLOX_BIN" init --dir "$inner_dir"
  _FLOX_USE_CATALOG_MOCK="$GENERATED_DATA/resolve/fd.yaml" \
    "$FLOX_BIN" install --dir "$inner_dir" fd

  # Clear any leaked hook vars (same reasoning as the test above).
  unset _FLOX_HOOK_SAVE_FPATH _FLOX_HOOK_SAVE_COMPINIT_DUMPFILE _FLOX_HOOK_DIFF
  run zsh -c "
    export FLOX_SHELL=\$(command -v zsh)
    autoload -Uz compinit
    compinit
    eval \"\$($FLOX_BIN activate -d $PROJECT_DIR)\"
    eval \"\$($FLOX_BIN activate -d $inner_dir)\"
    print -- \"inner active: \${_comps[fd]:-none}\"
    eval \"\$($FLOX_BIN deactivate --print-script \"\$_FLOX_INVOCATION_TYPES\")\"
    print -- \"inner deactivated: \${_comps[fd]:-none}\"
  "
  assert_success
  assert_line "inner active: _fd"
  assert_line "inner deactivated: none"
}

# ---------------------------------------------------------------------------- #

# bats test_tags=activate,activate:envVar:bash
@test "bash: activate sets env var" {
  project_setup
  sed -i -e "s/^\[vars\]/${VARS//$'\n'/\\n}/" "$PROJECT_DIR/.flox/env/manifest.toml"

  FLOX_SHELL="bash" run -0 expect "$TESTS_DIR/activate/activate-command.exp" "$PROJECT_DIR" 'echo $foo'
  assert_output --partial "baz"

  FLOX_SHELL="bash" NO_COLOR=1 run "$FLOX_BIN" activate --dir "$PROJECT_DIR" -c 'echo "$foo"'
  assert_success
  assert_output --partial "baz"
}

# bats test_tags=activate,activate:envVar:fish
@test "fish: activate sets env var" {
  project_setup
  sed -i -e "s/^\[vars\]/${VARS//$'\n'/\\n}/" "$PROJECT_DIR/.flox/env/manifest.toml"

  FLOX_SHELL="fish" run -0 expect "$TESTS_DIR/activate/activate-command.exp" "$PROJECT_DIR" 'echo $foo'
  assert_output --partial "baz"

  FLOX_SHELL="fish" NO_COLOR=1 run "$FLOX_BIN" activate --dir "$PROJECT_DIR" -c 'echo "$foo"'
  assert_success
  assert_output --partial "baz"
}

# bats test_tags=activate,activate:envVar:tcsh
@test "tcsh: activate sets env var" {
  project_setup
  sed -i -e "s/^\[vars\]/${VARS//$'\n'/\\n}/" "$PROJECT_DIR/.flox/env/manifest.toml"

  FLOX_SHELL="tcsh" run -0 expect "$TESTS_DIR/activate/activate-command.exp" "$PROJECT_DIR" 'echo $foo'
  assert_output --partial "baz"

  FLOX_SHELL="tcsh" NO_COLOR=1 run "$FLOX_BIN" activate --dir "$PROJECT_DIR" -c 'echo "$foo"'
  assert_success
  assert_output --partial "baz"
}

# bats test_tags=activate,activate:envVar:zsh
@test "zsh: activate sets env var" {
  project_setup
  sed -i -e "s/^\[vars\]/${VARS//$'\n'/\\n}/" "$PROJECT_DIR/.flox/env/manifest.toml"


  FLOX_SHELL="zsh" run -0 expect "$TESTS_DIR/activate/activate-command.exp" "$PROJECT_DIR" 'echo $foo'
  assert_output --partial "baz"

  FLOX_SHELL="zsh" NO_COLOR=1 run "$FLOX_BIN" activate --dir "$PROJECT_DIR" -c 'echo "$foo"'
  assert_success
  assert_output --partial "baz"
}

# bats test_tags=activate,activate:envVar:order
@test "bash: vars resolve regardless of definition order" {
  project_setup
  sed -i -e "s/^\[vars\]/${VARS_INTERPOLATED//$'\n'/\\n}/" "$PROJECT_DIR/.flox/env/manifest.toml"

  FLOX_SHELL="bash" NO_COLOR=1 run "$FLOX_BIN" activate --dir "$PROJECT_DIR" -c 'echo "$alpha"'
  assert_success
  assert_output --partial "base-suffix"
}

# bats test_tags=activate,activate:envVar:cycle
@test "vars reference cycle fails with a clear error" {
  project_setup
  sed -i -e "s/^\[vars\]/${VARS_CYCLE//$'\n'/\\n}/" "$PROJECT_DIR/.flox/env/manifest.toml"

  NO_COLOR=1 run "$FLOX_BIN" activate --dir "$PROJECT_DIR" -c true
  assert_failure
  assert_output --partial "reference cycle in the '[vars]' section"
}

# ---------------------------------------------------------------------------- #

# bats test_tags=activate,activate:envVar-before-hook
@test "bash: activate sets env var before hook" {
  project_setup
  sed -i -e "s/^\[vars\]/${VARS//$'\n'/\\n}/" "$PROJECT_DIR/.flox/env/manifest.toml"
  sed -i -e "s/^\[hook\]/${VARS_HOOK_SCRIPT_ECHO_FOO//$'\n'/\\n}/" "$PROJECT_DIR/.flox/env/manifest.toml"


  FLOX_SHELL="bash" NO_COLOR=1 run "$FLOX_BIN" activate --dir "$PROJECT_DIR" -c exit
  assert_success
  assert_output --partial "baz"
}

# bats test_tags=activate,activate:envVar-before-hook
@test "fish: activate sets env var before hook" {
  project_setup
  sed -i -e "s/^\[vars\]/${VARS//$'\n'/\\n}/" "$PROJECT_DIR/.flox/env/manifest.toml"
  sed -i -e "s/^\[hook\]/${VARS_HOOK_SCRIPT_ECHO_FOO//$'\n'/\\n}/" "$PROJECT_DIR/.flox/env/manifest.toml"

  FLOX_SHELL="fish" NO_COLOR=1 run "$FLOX_BIN" activate --dir "$PROJECT_DIR" -c exit
  assert_success
  assert_output --partial "baz"
}


# bats test_tags=activate,activate:envVar-before-hook
@test "tcsh: activate sets env var before hook" {
  project_setup
  sed -i -e "s/^\[vars\]/${VARS//$'\n'/\\n}/" "$PROJECT_DIR/.flox/env/manifest.toml"
  sed -i -e "s/^\[hook\]/${VARS_HOOK_SCRIPT_ECHO_FOO//$'\n'/\\n}/" "$PROJECT_DIR/.flox/env/manifest.toml"

  FLOX_SHELL="tcsh" NO_COLOR=1 run "$FLOX_BIN" activate --dir "$PROJECT_DIR" -c exit
  assert_success
  assert_output --partial "baz"
}


# bats test_tags=activate,activate:envVar-before-hook
@test "zsh: activate sets env var before hook" {
  project_setup
  sed -i -e "s/^\[vars\]/${VARS//$'\n'/\\n}/" "$PROJECT_DIR/.flox/env/manifest.toml"
  sed -i -e "s/^\[hook\]/${VARS_HOOK_SCRIPT_ECHO_FOO//$'\n'/\\n}/" "$PROJECT_DIR/.flox/env/manifest.toml"

  FLOX_SHELL="zsh" NO_COLOR=1 run "$FLOX_BIN" activate --dir "$PROJECT_DIR" -c exit
  assert_success
  assert_output --partial "baz"
}

# ---------------------------------------------------------------------------- #

# bats test_tags=activate,activate:path,activate:path:bash
@test "'flox activate' modifies path (bash)" {
  skip_x86_64_darwin_replay
  project_setup
  original_path="$PATH"
  FLOX_SHELL="bash" run "$FLOX_BIN" activate -c "echo '\$PATH'"
  assert_success
  assert_not_equal "$original_path" "$output"

  # hello is not on the path
  run -1 type hello

  export _FLOX_USE_CATALOG_MOCK="$GENERATED_DATA/resolve/hello.yaml"
  run "$FLOX_BIN" install hello
  assert_success

  FLOX_SHELL="bash" run "$FLOX_BIN" activate -c hello
  assert_success
  assert_output --partial "Hello, world!"
}

# bats test_tags=activate,activate:path,activate:path:fish
@test "'flox activate' modifies path (fish)" {
  skip_x86_64_darwin_replay
  project_setup
  original_path="$PATH"
  FLOX_SHELL="fish" run "$FLOX_BIN" activate -c "echo '\$PATH'"
  assert_success
  assert_not_equal "$original_path" "$output"

  # hello is not on the path
  run -1 type hello

  export _FLOX_USE_CATALOG_MOCK="$GENERATED_DATA/resolve/hello.yaml"
  run "$FLOX_BIN" install hello
  assert_success

  FLOX_SHELL="fish" run "$FLOX_BIN" activate -c hello
  assert_success
  assert_output --partial "Hello, world!"
}

# bats test_tags=activate,activate:path,activate:path:tcsh
@test "'flox activate' modifies path (tcsh)" {
  skip_x86_64_darwin_replay
  project_setup
  original_path="$PATH"
  FLOX_SHELL="tcsh" run "$FLOX_BIN" activate -c "echo '\$PATH'"
  assert_success
  assert_not_equal "$original_path" "$output"

  # hello is not on the path
  run -1 type hello

  export _FLOX_USE_CATALOG_MOCK="$GENERATED_DATA/resolve/hello.yaml"
  run "$FLOX_BIN" install hello
  assert_success

  FLOX_SHELL="tcsh" run "$FLOX_BIN" activate -c hello
  assert_success
  assert_output --partial "Hello, world!"
}

# bats test_tags=activate,activate:path,activate:path:zsh
@test "'flox activate' modifies path (zsh)" {
  skip_x86_64_darwin_replay
  project_setup
  original_path="$PATH"
  FLOX_SHELL="zsh" run "$FLOX_BIN" activate -c "echo '\$PATH'"
  assert_success
  assert_not_equal "$original_path" "$output"

  # hello is not on the path
  run -1 type hello

  export _FLOX_USE_CATALOG_MOCK="$GENERATED_DATA/resolve/hello.yaml"
  run "$FLOX_BIN" install hello
  assert_success

  FLOX_SHELL="zsh" run "$FLOX_BIN" activate -c hello
  assert_success
  assert_output --partial "Hello, world!"
}

# ---------------------------------------------------------------------------- #

# Certificate variables for Nix-built software: the rule is stated once, at
# default_nix_env_vars in flox-core; these cases follow it. The environment
# itself (flox-buildenv) sets none of these; flox is the one place they come
# from. The dev shell exports NIX_SSL_CERT_FILE itself, so each case clears
# both variables first and sets exactly what it is about.
#
# The bundle flox defaults to is compiled into it (NIXPKGS_CACERT_BUNDLE_CRT
# at build time), which the test harness does not know, so the bash case
# accepts any nss-cacert store path and the others compare against the
# concrete one taken from flox's own bash output.
BUNDLE_RE='/nix/store/[a-z0-9]{32}-nss-cacert-[^/;]+/etc/ssl/certs/ca-bundle\.crt'

# Prints the bundle a bash activation with neither variable set points
# NIX_SSL_CERT_FILE at, checked to exist.
flox_default_bundle() {
  local bundle
  bundle="$(FLOX_SHELL=bash env -u NIX_SSL_CERT_FILE -u SSL_CERT_FILE "$FLOX_BIN" activate \
    | sed -n 's/^export NIX_SSL_CERT_FILE=\([^;]*\);$/\1/p' | head -n 1)"
  [ -f "$bundle" ] || return 1
  printf '%s\n' "$bundle"
}

sets_NIX_SSL_CERT_FILE() {
  shell="${1?}"
  shift
  expected_line="${1?}"
  shift
  project_setup
  # Flox detects that the output is not a tty and prints the script to stdout
  FLOX_SHELL="$shell" run env -u NIX_SSL_CERT_FILE -u SSL_CERT_FILE "$FLOX_BIN" activate
  assert_success
  # check that env vars are set for compatibility with nix built software;
  # expected_line carries the shell's own separator ("=" or a space)
  if [ "$shell" = bash ]; then
    assert_line --regexp "^${expected_line}${BUNDLE_RE};$"
  else
    assert_line "${expected_line}$(flox_default_bundle);"
  fi
  refute_line --regexp "^(export|setenv|set -gx) SSL_CERT_FILE"
}

# bats test_tags=activate
@test "bash: sets NIX_SSL_CERT_FILE" {
  sets_NIX_SSL_CERT_FILE "bash" "export NIX_SSL_CERT_FILE="
}

# bats test_tags=activate
@test "zsh: sets NIX_SSL_CERT_FILE" {
  sets_NIX_SSL_CERT_FILE "zsh" "export NIX_SSL_CERT_FILE="
}

# bats test_tags=activate
@test "fish: sets NIX_SSL_CERT_FILE" {
  sets_NIX_SSL_CERT_FILE "fish" "set -gx NIX_SSL_CERT_FILE "
}

# bats test_tags=activate
@test "tcsh: sets NIX_SSL_CERT_FILE" {
  sets_NIX_SSL_CERT_FILE "tcsh" "setenv NIX_SSL_CERT_FILE "
}

# bats test_tags=activate
@test "bash: does not default NIX_SSL_CERT_FILE when SSL_CERT_FILE is set" {
  project_setup
  # flox itself loads its trust roots from SSL_CERT_FILE, so it must be a
  # real bundle, just not the one flox would default to.
  bundle="$(flox_default_bundle)" || fail "could not determine the bundle flox defaults to"
  cp "$bundle" "$BATS_TEST_TMPDIR/user-certs.pem"
  FLOX_SHELL="bash" run env -u NIX_SSL_CERT_FILE SSL_CERT_FILE="$BATS_TEST_TMPDIR/user-certs.pem" "$FLOX_BIN" activate
  assert_success
  refute_line --partial "NIX_SSL_CERT_FILE="
  refute_line --partial "export SSL_CERT_FILE"
}

# bats test_tags=activate
@test "bash: does not touch a user-set NIX_SSL_CERT_FILE" {
  project_setup
  FLOX_SHELL="bash" run env -u SSL_CERT_FILE NIX_SSL_CERT_FILE=/user/nix-certs.pem "$FLOX_BIN" activate
  assert_success
  refute_line --partial "NIX_SSL_CERT_FILE="
  refute_line --partial "export SSL_CERT_FILE"
}

# The own-default clause: a parent flox applied the default, and SSL_CERT_FILE
# has appeared since (on Linux flox's TLS library writes it on first use).
# bats test_tags=activate
@test "bash: keeps its own NIX_SSL_CERT_FILE default when SSL_CERT_FILE appeared since" {
  project_setup
  bundle="$(flox_default_bundle)" || fail "could not determine the bundle flox defaults to"
  cp "$bundle" "$BATS_TEST_TMPDIR/user-certs.pem"
  FLOX_SHELL="bash" run env NIX_SSL_CERT_FILE="$bundle" SSL_CERT_FILE="$BATS_TEST_TMPDIR/user-certs.pem" "$FLOX_BIN" activate
  assert_success
  assert_line "export NIX_SSL_CERT_FILE=$bundle;"
  refute_line --partial "export SSL_CERT_FILE"
}

# The default is applied before Sentry initializes: with metrics on and a DSN
# set, the TLS client Sentry builds writes SSL_CERT_FILE into the flox process
# on Linux, which must not be taken for the user's. The metrics endpoints are
# pointed at an unroutable address as hook.bats does, so nothing real is
# reached even if a flush were attempted.
# bats test_tags=activate
@test "bash: sets NIX_SSL_CERT_FILE with metrics and a Sentry DSN enabled" {
  project_setup
  FLOX_SHELL="bash" run env -u NIX_SSL_CERT_FILE -u SSL_CERT_FILE FLOX_DISABLE_METRICS=false FLOX_SENTRY_DSN=https://public@sentry.invalid/1 _FLOX_METRICS_URL_OVERRIDE=https://192.0.2.1/legacy _FLOX_METRICS_URL_V2_OVERRIDE=https://192.0.2.1/v2 "$FLOX_BIN" activate
  assert_success
  assert_line --regexp "^export NIX_SSL_CERT_FILE=${BUNDLE_RE};$"
}

# What flox spawns does not inherit the certificate paths its TLS library may
# have written into the flox process (SSL_CERT_FILE and SSL_CERT_DIR on
# Linux): they are restored to their startup state, absent here.
# bats test_tags=activate
@test "activated command does not inherit probed SSL_CERT_FILE or SSL_CERT_DIR" {
  project_setup
  run env -u NIX_SSL_CERT_FILE -u SSL_CERT_FILE -u SSL_CERT_DIR "$FLOX_BIN" activate -- sh -c 'echo "file=${SSL_CERT_FILE-unset} dir=${SSL_CERT_DIR-unset}"'
  assert_success
  assert_line "file=unset dir=unset"
}

# ---------------------------------------------------------------------------- #

# bats test_tags=activate,activate:inplace-modifies,activate:inplace-modifies:bash
@test "'flox activate' modifies the current shell (bash)" {
  skip_x86_64_darwin_replay
  project_setup
  # set profile scripts
  sed -i -e "s/^\[profile\]/${HELLO_PROFILE_SCRIPT//$'\n'/\\n}/" "$PROJECT_DIR/.flox/env/manifest.toml"
  # set a hook
  sed -i -e "s/^\[hook\]/${VARS_HOOK_SCRIPT//$'\n'/\\n}/" "$PROJECT_DIR/.flox/env/manifest.toml"
  # set vars
  sed -i -e "s/^\[vars\]/${VARS//$'\n'/\\n}/" "$PROJECT_DIR/.flox/env/manifest.toml"
  export _FLOX_USE_CATALOG_MOCK="$GENERATED_DATA/resolve/hello.yaml"
  "$FLOX_BIN" install hello

  run bash -c 'eval "$($FLOX_BIN activate)"; type hello; echo $foo'
  assert_success
  assert_output - <<EOF
sourcing hook.on-activate
sourcing profile.common
sourcing profile.bash
hello is $(realpath $PROJECT_DIR)/.flox/run/$NIX_SYSTEM.$PROJECT_NAME-dev/bin/hello
baz
EOF
}

# bats test_tags=activate,activate:inplace-modifies,activate:inplace-modifies:fish
@test "'flox activate' modifies the current shell (fish)" {
  skip_x86_64_darwin_replay
  project_setup
  # set profile scripts
  sed -i -e "s/^\[profile\]/${HELLO_PROFILE_SCRIPT//$'\n'/\\n}/" "$PROJECT_DIR/.flox/env/manifest.toml"
  # set a hook
  sed -i -e "s/^\[hook\]/${VARS_HOOK_SCRIPT//$'\n'/\\n}/" "$PROJECT_DIR/.flox/env/manifest.toml"
  # set vars
  sed -i -e "s/^\[vars\]/${VARS//$'\n'/\\n}/" "$PROJECT_DIR/.flox/env/manifest.toml"
  export _FLOX_USE_CATALOG_MOCK="$GENERATED_DATA/resolve/hello.yaml"
  "$FLOX_BIN" install hello

  run fish -c 'eval "$($FLOX_BIN activate)"; type hello; echo $foo'
  assert_success
  assert_output - <<EOF
Sourcing config.fish
Setting PATH from config.fish
sourcing hook.on-activate
sourcing profile.common
sourcing profile.fish
hello is $(realpath $PROJECT_DIR)/.flox/run/$NIX_SYSTEM.$PROJECT_NAME-dev/bin/hello
baz
EOF
}

# bats test_tags=activate,activate:inplace-modifies,activate:inplace-modifies:tcsh
@test "'flox activate' modifies the current shell (tcsh)" {
  skip_x86_64_darwin_replay
  project_setup
  # set profile scripts
  sed -i -e "s/^\[profile\]/${HELLO_PROFILE_SCRIPT//$'\n'/\\n}/" "$PROJECT_DIR/.flox/env/manifest.toml"
  # set a hook
  sed -i -e "s/^\[hook\]/${VARS_HOOK_SCRIPT//$'\n'/\\n}/" "$PROJECT_DIR/.flox/env/manifest.toml"
  # set vars
  sed -i -e "s/^\[vars\]/${VARS//$'\n'/\\n}/" "$PROJECT_DIR/.flox/env/manifest.toml"
  export _FLOX_USE_CATALOG_MOCK="$GENERATED_DATA/resolve/hello.yaml"
  "$FLOX_BIN" install hello

  run tcsh -c 'eval "`$FLOX_BIN activate`"; echo hello is `which hello`; echo $foo'
  assert_success
  assert_output - <<EOF
Sourcing .tcshrc
Setting PATH from .tcshrc
sourcing hook.on-activate
sourcing profile.common
sourcing profile.tcsh
hello is $(realpath $PROJECT_DIR)/.flox/run/$NIX_SYSTEM.$PROJECT_NAME-dev/bin/hello
baz
EOF
}

# bats test_tags=activate,activate:inplace-modifies,activate:inplace-modifies:zsh
@test "'flox activate' modifies the current shell (zsh)" {
  skip_x86_64_darwin_replay
  project_setup
  # set profile scripts
  sed -i -e "s/^\[profile\]/${HELLO_PROFILE_SCRIPT//$'\n'/\\n}/" "$PROJECT_DIR/.flox/env/manifest.toml"
  # set a hook
  sed -i -e "s/^\[hook\]/${VARS_HOOK_SCRIPT//$'\n'/\\n}/" "$PROJECT_DIR/.flox/env/manifest.toml"
  # set vars
  sed -i -e "s/^\[vars\]/${VARS//$'\n'/\\n}/" "$PROJECT_DIR/.flox/env/manifest.toml"
  export _FLOX_USE_CATALOG_MOCK="$GENERATED_DATA/resolve/hello.yaml"
  "$FLOX_BIN" install hello

  run zsh -c 'eval "$("$FLOX_BIN" activate)"; type hello; echo $foo'
  assert_success
  assert_output - <<EOF
Sourcing .zshenv
Setting PATH from .zshenv
sourcing hook.on-activate
sourcing profile.common
sourcing profile.zsh
hello is $(realpath $PROJECT_DIR)/.flox/run/$NIX_SYSTEM.$PROJECT_NAME-dev/bin/hello
baz
EOF
}

# ---------------------------------------------------------------------------- #


# bats test_tags=activate,activate:profile:heredocs
@test "indented heredocs in the manifest are outdented (bash)" {
  project_setup

  cp -r "$GENERATED_DATA"/envs/heredocs/* .flox/env/

  FLOX_SHELL="bash" NO_COLOR=1 \
  run "$FLOX_BIN" activate -c true

  assert_success
  assert_line "running on-activate"
  assert_line "running profile-bash"
}

# bats test_tags=activate,activate:profile:heredocs
@test "indented heredocs in the manifest are outdented (zsh)" {
  project_setup

  cp -r "$GENERATED_DATA"/envs/heredocs/* .flox/env/

  FLOX_SHELL="zsh" NO_COLOR=1 \
  run "$FLOX_BIN" activate -c true
  assert_success

  assert_line "running on-activate"
  assert_line "running profile-zsh"
}

# fish does not support heredocs

# bats test_tags=activate,activate:profile:heredocs
@test "indented heredocs in the manifest are outdented (tcsh)" {
  project_setup

  cp -r "$GENERATED_DATA"/envs/heredocs/* .flox/env/

  FLOX_SHELL="tcsh" NO_COLOR=1 \
  run "$FLOX_BIN" activate -c true

  assert_success
  assert_line "running on-activate"
  assert_line "running profile-tcsh"
}

# ---------------------------------------------------------------------------- #

# The following tests check that repeat in-place activations, such as from RC
# files, modify PATH to:
#
# 1. put FLOX_ENV/bin first
# 2. not put it there more than once
#
# This guards against:
#
# 1. RC files unconditionally modifying PATH (e.g. nix-darwin)
# 2. `path_helper` on macOS putting our environment last

# bats test_tags=activate,activate:inplace-reactivate,activate:inplace-reactivate:bash
@test "bash: 'flox activate' patches PATH correctly when already activated" {
  project_setup
  _bash="$(command -v bash)"
  FLOX_SHELL="bash" run -- \
    "$FLOX_BIN" activate -c \
    "$_bash -c \"source <($FLOX_BIN activate); $_bash $TESTS_DIR/activate/verify_PATH.bash\""
  assert_success
}

# bats test_tags=activate,activate:inplace-reactivate,activate:inplace-reactivate:fish
@test "fish: 'flox activate' patches PATH correctly when already activated" {
  project_setup
  _bash="$(command -v bash)"
  _fish="$(command -v fish)"
  FLOX_SHELL="fish" run -- \
    "$FLOX_BIN" activate -c \
    "$_fish -c \"$FLOX_BIN activate | source; $_bash $TESTS_DIR/activate/verify_PATH.bash\""
  assert_success
}

# bats test_tags=activate,activate:inplace-reactivate,activate:inplace-reactivate:tcsh
@test "tcsh: 'flox activate' patches PATH correctly when already activated" {
  project_setup
  _bash="$(command -v bash)"
  _tcsh="$(command -v tcsh)"
  FLOX_SHELL="tcsh" run -- \
    "$FLOX_BIN" activate -c \
    "$_tcsh -c \"$FLOX_BIN activate | source /dev/stdin; $_bash $TESTS_DIR/activate/verify_PATH.bash\""
  assert_success
}

# bats test_tags=activate,activate:inplace-reactivate,activate:inplace-reactivate:zsh
@test "zsh: 'flox activate' patches PATH correctly when already activated" {
  project_setup
  _bash="$(command -v bash)"
  _zsh="$(command -v zsh)"
  FLOX_SHELL="zsh" run -- \
    "$FLOX_BIN" activate -c \
    "$_zsh -c \"source =($FLOX_BIN activate); $_bash $TESTS_DIR/activate/verify_PATH.bash\""
  assert_success
}

# ---------------------------------------------------------------------------- #

# bats test_tags=activate,activate:python-detects-installed-python
@test "'flox activate' sets python vars if python is installed" {
  skip_x86_64_darwin_replay
  project_setup
  # unset python vars if any
  unset PYTHONPATH
  unset PIP_CONFIG_FILE

  # install python and pip
  export _FLOX_USE_CATALOG_MOCK="$GENERATED_DATA/resolve/python311Packages.pip.yaml"
  "$FLOX_BIN" install python311Packages.pip

  run -- "$FLOX_BIN" activate -c 'echo PYTHONPATH is "$PYTHONPATH"'
  assert_success
  assert_line "PYTHONPATH is $(realpath $PROJECT_DIR)/.flox/run/$NIX_SYSTEM.$PROJECT_NAME-dev/lib/python3.11/site-packages"

  run -- "$FLOX_BIN" activate -c 'if [ "$PIP_CONFIG_FILE" = "$FLOX_ENV_CACHE/pip.ini" ]; then echo "PIP_CONFIG_FILE is in FLOX_ENV_CACHE"; fi'
  assert_success
  assert_line "PIP_CONFIG_FILE is in FLOX_ENV_CACHE"
}

# ---------------------------------------------------------------------------- #

# bats test_tags=activate,activate:python-retains-existing-python-vars
@test "'flox activate' retains existing python vars if python is not installed" {
  project_setup
  # set python vars
  export PYTHONPATH="/some/other/pythonpath"
  export PIP_CONFIG_FILE="/some/other/pip.ini"

  run -- "$FLOX_BIN" activate -c 'echo PYTHONPATH is "$PYTHONPATH"'
  assert_success
  assert_line "PYTHONPATH is /some/other/pythonpath"

  run -- "$FLOX_BIN" activate -c 'echo PIP_CONFIG_FILE is "$PIP_CONFIG_FILE"'
  assert_success
  assert_line "PIP_CONFIG_FILE is /some/other/pip.ini"
}

# ---------------------------------------------------------------------------- #

# bats test_tags=activate:flox-uses-default-env
@test "'flox *' uses local environment over 'default' environment" {
  skip_x86_64_darwin_replay
  project_setup # TODO: we need PROJECT_DIR, but not flox init
  "$FLOX_BIN" delete -f
  mkdir default
  pushd default >/dev/null || return
  "$FLOX_BIN" init
  export _FLOX_USE_CATALOG_MOCK="$GENERATED_DATA/resolve/vim.yaml"
  "$FLOX_BIN" install vim
  popd >/dev/null || return

  "$FLOX_BIN" init
  export _FLOX_USE_CATALOG_MOCK="$GENERATED_DATA/resolve/emacs.yaml"
  "$FLOX_BIN" install emacs

  # sanity check that flox list lists the local environment
  run -- "$FLOX_BIN" list -n
  assert_success
  assert_line "emacs"

  # Run flox list within the default environment.
  # Flox should choose the local environment over the default environment.
  run -- "$FLOX_BIN" activate --dir default -c "$FLOX_BIN list -n"
  assert_success
  assert_line "emacs"
}

# ---------------------------------------------------------------------------- #

# bats test_tags=activate:scripts:on-activate
@test "'hook.on-activate' runs" {
  project_setup
  "$FLOX_BIN" edit -f "$BATS_TEST_DIRNAME/activate/on-activate.toml"
  # Run a command that causes the activation scripts to run without putting us
  # in the interactive shell
  run "$FLOX_BIN" activate -c 'echo "hello"'
  # The on-activate script creates a directory whose name is the value of the
  # "$foo" environment variable.
  [ -d "$PROJECT_DIR/bar" ]
}

# ---------------------------------------------------------------------------- #

# bats test_tags=activate:scripts:on-activate,activate:scripts:on-activate:bash
@test "'hook.on-activate' modifies environment variables (bash)" {
  project_setup
  "$FLOX_BIN" edit -f "$BATS_TEST_DIRNAME/activate/on-activate.toml"
  # Run a command that causes the activation scripts to run without entering
  # an interactive shell
  # What this is testing:
  # - The [vars] section sets foo=bar
  # - The on-activate script exports foo=baz
  # - We echo $foo from within userShell and see "baz" as expected
  FLOX_SHELL="bash" run --separate-stderr "$FLOX_BIN" activate -c 'echo "$foo"'
  assert_equal "${#lines[@]}" 1 # 1 result
  assert_equal "${lines[0]}" "baz"
}

# bats test_tags=activate:scripts:on-activate,activate:scripts:on-activate:fish
@test "'hook.on-activate' modifies environment variables (fish)" {
  project_setup
  "$FLOX_BIN" edit -f "$BATS_TEST_DIRNAME/activate/on-activate.toml"
  # Run a command that causes the activation scripts to run without entering
  # an interactive shell
  # What this is testing:
  # - The [vars] section sets foo=bar
  # - The on-activate script exports foo=baz
  # - We echo $foo from within userShell and see "baz" as expected
  SHELL="$(which fish)" run --separate-stderr "$FLOX_BIN" activate -c 'echo "$foo"'
  assert_equal "${#lines[@]}" 1 # 1 result
  assert_equal "${lines[0]}" "baz"
}

# bats test_tags=activate:scripts:on-activate,activate:scripts:on-activate:tcsh
@test "'hook.on-activate' modifies environment variables (tcsh)" {
  project_setup
  "$FLOX_BIN" edit -f "$BATS_TEST_DIRNAME/activate/on-activate.toml"
  # Run a command that causes the activation scripts to run without entering
  # an interactive shell
  # What this is testing:
  # - The [vars] section sets foo=bar
  # - The on-activate script exports foo=baz
  # - We echo $foo from within userShell and see "baz" as expected
  SHELL="$(which tcsh)" run --separate-stderr "$FLOX_BIN" activate -c 'echo "$foo"'
  assert_equal "${#lines[@]}" 1 # 1 result
  assert_equal "${lines[0]}" "baz"
}

# bats test_tags=activate:scripts:on-activate,activate:scripts:on-activate:zsh
@test "'hook.on-activate' modifies environment variables (zsh)" {
  project_setup
  "$FLOX_BIN" edit -f "$BATS_TEST_DIRNAME/activate/on-activate.toml"
  # Run a command that causes the activation scripts to run without entering
  # an interactive shell
  # What this is testing:
  # - The [vars] section sets foo=bar
  # - The on-activate script exports foo=baz
  # - We echo $foo from within userShell and see "baz" as expected
  FLOX_SHELL="zsh" run --separate-stderr "$FLOX_BIN" activate -c 'echo "$foo"'
  assert_equal "${#lines[@]}" 1 # 1 result
  assert_equal "${lines[0]}" "baz"
}

# ---------------------------------------------------------------------------- #

# bats test_tags=activate:scripts:on-activate,activate:scripts:on-activate:bash
@test "'hook.on-activate' resets environment variables for first nested activation (bash)" {
  project_setup
  "$FLOX_BIN" edit -f "$BATS_TEST_DIRNAME/activate/on-activate.toml"

  cat <<'EOF' | bash
    eval "$("$FLOX_BIN" activate)"
    if [[ "$foo" != "baz" ]]; then
      echo "foo=$foo when it should be foo=baz"
      exit 1
    fi
    unset foo
    eval "$("$FLOX_BIN" activate)"
    if [[ "$foo" != "baz" ]]; then
      echo "foo=$foo when it should be foo=baz"
      exit 1
    fi
EOF
}

# bats test_tags=activate:scripts:on-activate,activate:scripts:on-activate:fish
@test "'hook.on-activate' resets environment variables for first nested activation (fish)" {
  project_setup
  "$FLOX_BIN" edit -f "$BATS_TEST_DIRNAME/activate/on-activate.toml"

  cat <<'EOF' | fish
    eval "$("$FLOX_BIN" activate)"
    echo "$foo" | string match "baz"
    set -e foo
    eval "$("$FLOX_BIN" activate)"
    echo "$foo" | string match "baz"
EOF
}

# bats test_tags=activate:scripts:on-activate,activate:scripts:on-activate:tcsh
@test "'hook.on-activate' resets environment variables for first nested activation (tcsh)" {
  project_setup
  "$FLOX_BIN" edit -f "$BATS_TEST_DIRNAME/activate/on-activate.toml"

  cat <<'EOF' | tcsh -v
    eval "`$FLOX_BIN activate`"
    if ( "$foo" != "baz" ) then
      echo "foo=$foo when it should be foo=baz"
      exit 1
    endif
    unsetenv foo
    eval "`$FLOX_BIN activate`"
    if ( "$foo" != "baz" ) then
      echo "foo=$foo when it should be foo=baz"
      exit 1
    endif
EOF
}

# bats test_tags=activate:scripts:on-activate,activate:scripts:on-activate:zsh
@test "'hook.on-activate' resets environment variables for first nested activation (zsh)" {
  project_setup
  "$FLOX_BIN" edit -f "$BATS_TEST_DIRNAME/activate/on-activate.toml"

  cat <<'EOF' | zsh
    eval "$("$FLOX_BIN" activate)"
    if [[ "$foo" != "baz" ]]; then
      echo "foo=$foo when it should be foo=baz"
      exit 1
    fi
    unset foo
    eval "$("$FLOX_BIN" activate)"
    if [[ "$foo" != "baz" ]]; then
      echo "foo=$foo when it should be foo=baz"
      exit 1
    fi
EOF
}

# ---------------------------------------------------------------------------- #

# bats test_tags=activate:scripts:on-activate,activate:scripts:on-activate:bash
@test "'hook.on-activate' unsets environment variables for first nested activation (bash)" {
  project_setup

  MANIFEST_CONTENTS="$(cat << "EOF"
    version = 1
    [hook]
    on-activate = """
      unset foo
    """
EOF
  )"

  echo "$MANIFEST_CONTENTS" | "$FLOX_BIN" edit -f -

  cat <<'EOF' | bash
    export foo=baz
    eval "$(FLOX_SHELL="bash" "$FLOX_BIN" activate)"
    if [[ ! -z "${foo:-}" ]]; then
      echo "foo=$foo when it should be unset"
      exit 1
    fi
    export foo=baz
    eval "$(FLOX_SHELL="bash" "$FLOX_BIN" activate)"
    if [[ ! -z "${foo:-}" ]]; then
      echo "foo=$foo when it should be unset"
      exit 1
    fi
EOF
}

# bats test_tags=activate:scripts:on-activate,activate:scripts:on-activate:fish
@test "'hook.on-activate' unsets environment variables for first nested activation (fish)" {
  project_setup

  MANIFEST_CONTENTS="$(cat << "EOF"
    version = 1
    [hook]
    on-activate = """
      unset foo
    """
EOF
  )"

  echo "$MANIFEST_CONTENTS" | "$FLOX_BIN" edit -f -

  cat <<'EOF' | fish
    set -gx foo baz
    eval "$("$FLOX_BIN" activate)"
    if set -q foo
      echo "foo=$foo when it should be unset"
      exit 1
    end
    set -gx foo baz
    eval "$("$FLOX_BIN" activate)"
    if set -q foo
      echo "foo=$foo when it should be unset"
      exit 1
    end
EOF
}

# bats test_tags=activate:scripts:on-activate,activate:scripts:on-activate:tcsh
@test "'hook.on-activate' unsets environment variables for first nested activation (tcsh)" {
  project_setup

  MANIFEST_CONTENTS="$(cat << "EOF"
    version = 1
    [hook]
    on-activate = """
      unset foo
    """
EOF
  )"

  echo "$MANIFEST_CONTENTS" | "$FLOX_BIN" edit -f -

  cat <<'EOF' | tcsh
    setenv foo baz
    eval "`$FLOX_BIN activate`"
    if ( $?foo ) then
      echo "foo=$foo when it should be unset"
      exit 1
    endif
    setenv foo baz
    eval "`$FLOX_BIN activate`"
    if ( $?foo ) then
      echo "foo=$foo when it should be unset"
      exit 1
    endif
EOF
}

# bats test_tags=activate:scripts:on-activate,activate:scripts:on-activate:zsh
@test "'hook.on-activate' unsets environment variables for first nested activation (zsh)" {
  project_setup

  MANIFEST_CONTENTS="$(cat << "EOF"
    version = 1
    [hook]
    on-activate = """
      unset foo
    """
EOF
  )"

  echo "$MANIFEST_CONTENTS" | "$FLOX_BIN" edit -f -

  cat <<'EOF' | zsh
    export foo=baz
    eval "$("$FLOX_BIN" activate)"
    if [[ ! -z "${foo:-}" ]]; then
      echo "foo=$foo when it should be unset"
      exit 1
    fi
    export foo=baz
    eval "$("$FLOX_BIN" activate)"
    if [[ ! -z "${foo:-}" ]]; then
      echo "foo=$foo when it should be unset"
      exit 1
    fi
EOF
}

# ---------------------------------------------------------------------------- #

# bats test_tags=activate:scripts:on-activate,activate:scripts:on-activate:bash
@test "bash: 'hook.on-activate' is sourced before 'profile.common'" {
  project_setup
  "$FLOX_BIN" edit -f "$BATS_TEST_DIRNAME/activate/profile-order.toml"
  run bash -c 'eval "$("$FLOX_BIN" activate)"'
  # 'hook.on-activate' sets a var containing "hookie",
  # 'profile.common' creates a directory named after the contents of that
  # variable, suffixed by '-common'
  [ -d "hookie-common" ]
}

# bats test_tags=activate:scripts:on-activate,activate:scripts:on-activate:fish
@test "fish: 'hook.on-activate' is sourced before 'profile.common'" {
  project_setup
  "$FLOX_BIN" edit -f "$BATS_TEST_DIRNAME/activate/profile-order.toml"
  run fish -c 'eval "$("$FLOX_BIN" activate)"'
  # 'hook.on-activate' sets a var containing "hookie",
  # 'profile.common' creates a directory named after the contents of that
  # variable, suffixed by '-common'
  [ -d "hookie-common" ]
}

# bats test_tags=activate:scripts:on-activate,activate:scripts:on-activate:tcsh
@test "tcsh: 'hook.on-activate' is sourced before 'profile.common'" {
  project_setup
  "$FLOX_BIN" edit -f "$BATS_TEST_DIRNAME/activate/profile-order.toml"
  run tcsh -c 'eval "`$FLOX_BIN activate`"'
  # 'hook.on-activate' sets a var containing "hookie",
  # 'profile.common' creates a directory named after the contents of that
  # variable, suffixed by '-common'
  [ -d "hookie-common" ]
}

# bats test_tags=activate:scripts:on-activate,activate:scripts:on-activate:zsh
@test "zsh: 'hook.on-activate' is sourced before 'profile.common'" {
  project_setup
  "$FLOX_BIN" edit -f "$BATS_TEST_DIRNAME/activate/profile-order.toml"
  run zsh -c 'eval "$("$FLOX_BIN" activate)"'
  # 'hook.on-activate' sets a var containing "hookie",
  # 'profile.common' creates a directory named after the contents of that
  # variable, suffixed by '-common'
  [ -d "hookie-common" ]
}

# ---------------------------------------------------------------------------- #

# bats test_tags=activate:scripts:on-activate,activate:scripts:on-activate:bash
@test "bash: 'profile.common' is sourced before 'profile.bash'" {
  project_setup
  "$FLOX_BIN" edit -f "$BATS_TEST_DIRNAME/activate/profile-order.toml"
  # N.B. we need the eval here because `bash -c` will otherwise
  # exec() flox and defeat the parent process detection.
  run bash -c 'eval "$("$FLOX_BIN" activate)"'
  # 'profile.common' sets a var containing "common",
  # 'profile.bash' creates a directory named after the contents of that
  # variable, suffixed by '-bash'
  [ -d "common-bash" ]
}

# bats test_tags=activate:scripts:on-activate,activate:scripts:on-activate:fish
@test "fish: 'profile.common' is sourced before 'profile.fish'" {
  project_setup
  "$FLOX_BIN" edit -f "$BATS_TEST_DIRNAME/activate/profile-order.toml"
  # N.B. we need the eval here because `fish -c` will otherwise
  # exec() flox and defeat the parent process detection.
  run fish -c 'eval "$("$FLOX_BIN" activate)"'
  # 'profile.common' sets a var containing "common",
  # 'profile.fish' creates a directory named after the contents of that
  # variable, suffixed by '-fish'
  [ -d "common-fish" ]
}

# bats test_tags=activate:scripts:on-activate,activate:scripts:on-activate:tcsh
@test "tcsh: 'profile.common' is sourced before 'profile.tcsh'" {
  project_setup
  "$FLOX_BIN" edit -f "$BATS_TEST_DIRNAME/activate/profile-order.toml"
  # N.B. we need the eval here because `tcsh -c` will otherwise
  # exec() flox and defeat the parent process detection.
  run tcsh -c 'eval "`$FLOX_BIN activate`"'
  # 'profile.common' sets a var containing "common",
  # 'profile.tcsh' creates a directory named after the contents of that
  # variable, suffixed by '-tcsh'
  [ -d "common-tcsh" ]
}

# bats test_tags=activate:scripts:on-activate,activate:scripts:on-activate:zsh
@test "zsh: 'profile.common' is sourced before 'profile.zsh'" {
  project_setup
  "$FLOX_BIN" edit -f "$BATS_TEST_DIRNAME/activate/profile-order.toml"
  # N.B. we need the eval here because `zsh -c` will otherwise
  # exec() flox and defeat the parent process detection.
  run zsh -c 'eval "$("$FLOX_BIN" activate)"'
  # 'profile.common' sets a var containing "common",
  # 'profile.zsh' creates a directory named after the contents of that variable,
  # suffixed by '-zsh'
  [ -d "common-zsh" ]
}

# ---------------------------------------------------------------------------- #

# bats test_tags=activate,activate:paths_spaces,activate:paths_spaces:bash
@test "bash: tolerates env paths containing spaces" {
  project_setup # TODO: we need PROJECT_DIR, but not flox init
  bad_dir="contains space/project"
  mkdir -p "$PWD/$bad_dir"
  cd "$PWD/$bad_dir"
  "$FLOX_BIN" init
  run bash -c 'eval "$("$FLOX_BIN" activate)"'
  assert_success
  refute_output --partial "no such file or directory"
}

# bats test_tags=activate,activate:paths_spaces,activate:paths_spaces:fish
@test "fish: tolerates env paths containing spaces" {
  project_setup # TODO: we need PROJECT_DIR, but not flox init
  bad_dir="contains space/project"
  mkdir -p "$PWD/$bad_dir"
  cd "$PWD/$bad_dir"
  "$FLOX_BIN" init
  run fish -c 'eval "$("$FLOX_BIN" activate)"'
  assert_success
  refute_output --partial "no such file or directory"
}

# bats test_tags=activate,activate:paths_spaces,activate:paths_spaces:tcsh
@test "tcsh: tolerates env paths containing spaces" {
  project_setup # TODO: we need PROJECT_DIR, but not flox init
  bad_dir="contains space/project"
  mkdir -p "$PWD/$bad_dir"
  cd "$PWD/$bad_dir"
  "$FLOX_BIN" init
  run tcsh -c 'eval "`$FLOX_BIN activate`"'
  assert_success
  refute_output --partial "no such file or directory"
}

# bats test_tags=activate,activate:paths_spaces,activate:paths_spaces:zsh
@test "zsh: tolerates env paths containing spaces" {
  project_setup # TODO: we need PROJECT_DIR, but not flox init
  bad_dir="contains space/project"
  mkdir -p "$PWD/$bad_dir"
  cd "$PWD/$bad_dir"
  "$FLOX_BIN" init
  run zsh -c 'eval "$("$FLOX_BIN" activate)"'
  assert_success
  refute_output --partial "no such file or directory"
}

# bats test_tags=activate,activate:paths_spaces,activate:paths_spaces:bash
@test "bash: tolerates PATH already containing spaces" {
  project_setup
  bad_dir="$PWD/contains space/project"
  export bad_dir="$PWD/CONTAINS SPACE/project"
  mkdir -p "$bad_dir"
  activation_cmd="$(cat <<'EOF'
    export PATH="$bad_dir:$PATH"
    eval "$("$FLOX_BIN" activate)"
EOF
)"
  run bash -c "$activation_cmd"
  assert_success
  refute_output --partial "unexpected argument 'SPACE"
}

# bats test_tags=activate,activate:paths_spaces,activate:paths_spaces:fish
@test "fish: tolerates PATH already containing spaces" {
  project_setup
  export bad_dir="$PWD/CONTAINS SPACE/project"
  mkdir -p "$bad_dir"
  activation_cmd="$(cat <<'EOF'
    fish_add_path "$bad_dir"
    "$FLOX_BIN" activate | source
EOF
)"
  run fish -c "$activation_cmd"
  assert_success
  refute_output --partial "unexpected argument 'SPACE"
}

# bats test_tags=activate,activate:paths_spaces,activate:paths_spaces:tcsh
@test "tcsh: tolerates PATH already containing spaces" {
  project_setup
  export bad_dir="$PWD/contains space/project"
  mkdir -p "$bad_dir"
  activation_cmd="$(cat <<'EOF'
    setenv PATH "${bad_dir}:${PATH}"
    eval "`"$FLOX_BIN" activate`"
EOF
)"
  run tcsh -c "$activation_cmd"
  assert_success
  refute_output --partial "unexpected argument 'SPACE"
}

# bats test_tags=activate,activate:paths_spaces,activate:paths_spaces:zsh
@test "zsh: tolerates PATH already containing spaces" {
  project_setup
  bad_dir="$PWD/contains space/project"
  export bad_dir="$PWD/CONTAINS SPACE/project"
  mkdir -p "$bad_dir"
  activation_cmd="$(cat <<'EOF'
    export PATH="$bad_dir:$PATH"
    eval "$("$FLOX_BIN" activate)"
EOF
)"
  run zsh -c "$activation_cmd"
  assert_success
  refute_output --partial "unexpected argument 'SPACE"
}

# ---------------------------------------------------------------------------- #

function setup_cwd_with_braces() {
  bad_dir="$PWD/contains ( braces )"
  mkdir -p "$bad_dir"
  pushd "$bad_dir"
  "$FLOX_BIN" init
}

# bats test_tags=activate,activate:cwd_braces,activate:cwd_braces:bash
@test "bash: tolerates cwd containing braces" {
  project_setup
  setup_cwd_with_braces
  activation_cmd="$(cat <<'EOF'
    eval "$("$FLOX_BIN" activate)"
EOF
)"
  run bash -c "$activation_cmd"
  assert_success
}

# bats test_tags=activate,activate:cwd_braces,activate:cwd_braces:fish
@test "fish: tolerates cwd containing braces" {
  project_setup
  setup_cwd_with_braces
  activation_cmd="$(cat <<'EOF'
    "$FLOX_BIN" activate | source
EOF
)"
  run fish -c "$activation_cmd"
  # always succeeds, parsing error does not result in non-0 exit
  assert_success
  refute_line "fish: Unknown command: braces"
}

# bats test_tags=activate,activate:cwd_braces,activate:cwd_braces:tcsh
@test "tcsh: tolerates cwd containing braces" {
  project_setup
  setup_cwd_with_braces
  activation_cmd="$(cat <<'EOF'
    eval "`$FLOX_BIN activate`"
EOF
)"
  run tcsh -c "$activation_cmd"
  assert_success
}


# bats test_tags=activate,activate:cwd_braces,activate:cwd_braces:zsh
@test "zsh: tolerates cwd containing braces" {
  project_setup
  setup_cwd_with_braces
  activation_cmd="$(cat <<'EOF'
    eval "$("$FLOX_BIN" activate)"
EOF
)"
  run zsh -c "$activation_cmd"
  assert_success
}

# ---------------------------------------------------------------------------- #

# bats test_tags=activate,activate:infinite_source,activate:infinite_source:bash
@test "bash: test for infinite source loop" {
  project_setup
  # The bash -ic invocation sources .bashrc, and then the activate sources it a
  # second time and disables further sourcing.
  cat >"$HOME/.bashrc.extra" <<EOF
if [ -z "\$ALREADY_SOURCED" ]; then
  export ALREADY_SOURCED=1
elif [ "\$ALREADY_SOURCED" == 1 ]; then
  export ALREADY_SOURCED=2
else
  exit 2
fi

eval "\$("$FLOX_BIN" activate -d "$PWD")"
EOF
  bash -ic true
}

# bats test_tags=activate,activate:infinite_source,activate:infinite_source:fish
@test "fish: test for infinite source loop" {
  project_setup
  cat >"$HOME/.config/fish/config.fish.extra" <<EOF
if set -q ALREADY_SOURCED
  exit 2
end
set -gx ALREADY_SOURCED 1

eval "\$("$FLOX_BIN" activate -d "$PWD")"
EOF
  fish -ic true
}

# bats test_tags=activate,activate:infinite_source,activate:infinite_source:tcsh
@test "tcsh: test for infinite source loop" {
  project_setup
  cat >"$HOME/.tcshrc.extra" <<EOF
if ( \$?ALREADY_SOURCED ) then
  exit 2
endif
setenv ALREADY_SOURCED 1

eval "\`$FLOX_BIN activate -d $PWD\`"
EOF
  tcsh -ic true
}

# bats test_tags=activate,activate:infinite_source,activate:infinite_source:zsh
@test "zsh: test for infinite source loop" {
  project_setup
  cat >"$HOME/.zshrc.extra" <<EOF
if [ -n "\$ALREADY_SOURCED" ]; then
  exit 2
else
  export ALREADY_SOURCED=1
fi

eval "\$("$FLOX_BIN" activate -d "$PWD")"
EOF
  zsh -ic true
}

# ---------------------------------------------------------------------------- #

# bats test_tags=activate,activate:custom_zdotdir,activate:custom_zdotdir:bash
@test "bash: preserve custom ZDOTDIR" {
  project_setup
  FLOX_SHELL=bash ZDOTDIR=/custom/zdotdir run "$FLOX_BIN" activate -c "echo \$ZDOTDIR"
  assert_success
  assert_line "/custom/zdotdir"
}

# bats test_tags=activate,activate:custom_zdotdir,activate:custom_zdotdir:fish
@test "fish: preserve custom ZDOTDIR" {
  project_setup
  FLOX_SHELL=fish ZDOTDIR=/custom/zdotdir run "$FLOX_BIN" activate -c "echo \$ZDOTDIR"
  assert_success
  assert_line "/custom/zdotdir"
}

# bats test_tags=activate,activate:custom_zdotdir,activate:custom_zdotdir:tcsh
@test "tcsh: preserve custom ZDOTDIR" {
  project_setup
  FLOX_SHELL=tcsh ZDOTDIR=/custom/zdotdir run "$FLOX_BIN" activate -c "echo \$ZDOTDIR"
  assert_success
  assert_line "/custom/zdotdir"
}

# bats test_tags=activate,activate:custom_zdotdir,activate:custom_zdotdir:zsh
@test "zsh: preserve custom ZDOTDIR" {
  project_setup
  FLOX_SHELL=zsh ZDOTDIR=/custom/zdotdir run "$FLOX_BIN" activate -c "echo \$ZDOTDIR"
  assert_success
  assert_line "/custom/zdotdir"
}

# ---------------------------------------------------------------------------- #

# bats test_tags=activate,activate:zdotdir,activate:zdotdir:zshenv
@test "zsh: in-place activation with non-interactive non-login shell" {
  project_setup
  "$FLOX_BIN" edit -f "$BATS_TEST_DIRNAME/activate/only-once.toml"

  run zsh -c 'eval "$("$FLOX_BIN" activate)"'
  assert_success
  assert_output - <<EOF
Sourcing .zshenv
Setting PATH from .zshenv
sourcing hook.on-activate for first time
sourcing profile.common for first time
sourcing profile.zsh for first time
EOF
  refute_output --partial "zprofile"
  refute_output --partial "zshrc"
  refute_output --partial "zlogin"
  refute_output --partial "zlogout"
}

# bats test_tags=activate,activate:zdotdir,activate:zdotdir:zshrc
@test "zsh: in-place activation with interactive non-login shell" {
  project_setup
  "$FLOX_BIN" edit -f "$BATS_TEST_DIRNAME/activate/only-once.toml"

  run zsh --interactive -c 'eval "$("$FLOX_BIN" activate)"'
  assert_success
  assert_output - <<EOF
Sourcing .zshenv
Setting PATH from .zshenv
Sourcing .zshrc
Setting PATH from .zshrc
sourcing hook.on-activate for first time
sourcing profile.common for first time
sourcing profile.zsh for first time
EOF
  refute_output --partial "zprofile"
  refute_output --partial "zlogin"
  refute_output --partial "zlogout"
}

# bats test_tags=activate,activate:zdotdir,activate:zdotdir:zlogin
@test "zsh: in-place activation with interactive login shell" {
  project_setup
  "$FLOX_BIN" edit -f "$BATS_TEST_DIRNAME/activate/only-once.toml"

  run zsh --interactive --login -c 'eval "$("$FLOX_BIN" activate)"'
  assert_success
  assert_output - <<EOF
Sourcing .zshenv
Setting PATH from .zshenv
Sourcing .zprofile
Setting PATH from .zprofile
Sourcing .zshrc
Setting PATH from .zshrc
Sourcing .zlogin
Setting PATH from .zlogin
sourcing hook.on-activate for first time
sourcing profile.common for first time
sourcing profile.zsh for first time
Sourcing .zlogout
Setting PATH from .zlogout
EOF
}

# ---------------------------------------------------------------------------- #

# bats test_tags=activate,activate:zdotdir,activate:zdotdir:zshenv
@test "zsh: in-place activation from .zshenv" {
  project_setup
  "$FLOX_BIN" edit -f "$BATS_TEST_DIRNAME/activate/only-once.toml"

  echo 'eval "$("$FLOX_BIN" activate)"' >> "$HOME/.zshenv"

  run zsh --interactive --login -c 'true'
  assert_success
  assert_output - <<EOF
Sourcing .zshenv
Setting PATH from .zshenv
sourcing hook.on-activate for first time
sourcing profile.common for first time
sourcing profile.zsh for first time
Sourcing .zprofile
Setting PATH from .zprofile
Sourcing .zshrc
Setting PATH from .zshrc
Sourcing .zlogin
Setting PATH from .zlogin
Sourcing .zlogout
Setting PATH from .zlogout
EOF
}

# bats test_tags=activate,activate:zdotdir,activate:zdotdir:zshrc
@test "zsh: activation after in-place activation from .zshrc" {
  project_setup
  "$FLOX_BIN" edit -f "$BATS_TEST_DIRNAME/activate/only-once.toml"

  # Undo `BADPATH` changes from `user_dotfiles_setup` so that we get binaries
  # from the `flox-cli-tests` devShell.
  run rm "$HOME"/.z*
  assert_success

  echo 'eval "$("$FLOX_BIN" activate)"' > "$HOME/.zshrc"

  "$FLOX_BIN" init -d nested
  MANIFEST_CONTENTS="$(cat << "EOF"
    version = 1
    [profile]
    common = """
      echo "nested profile.common"
    """
    zsh = """
      echo "nested profile.zsh"
    """
    [hook]
    on-activate = """
      echo "nested hook.on-activate"
    """
EOF
  )"

  echo "$MANIFEST_CONTENTS" | "$FLOX_BIN" edit -d nested -f -

  # Unset the flags from `only-once` profile scripts because we expect them to
  # be run once by the outer `zsh` command, then again by the inner `nested`
  # profile scripts, and then no further.
  # Also need to strip carriage-returns from the `expect` output in order for
  # BATS to do multi-line assertions on the output.
  FLOX_SHELL=zsh NO_COLOR=1 run zsh --interactive --login -c \
    "unset _already_ran_profile_common _already_ran_profile_zsh && expect $TESTS_DIR/activate/activate.exp nested | tr -d '\r'"
  assert_success
  # Outer in-place activation.
  assert_output --partial - <<EOF
sourcing hook.on-activate for first time
sourcing profile.common for first time
sourcing profile.zsh for first time
EOF
  # Inner interactive activation.
  assert_output --partial - <<EOF
nested hook.on-activate
✔ You are now using the environment 'nested'
To stop using this environment, run 'flox deactivate'

sourcing profile.common for first time
sourcing profile.zsh for first time
nested profile.common
nested profile.zsh
EOF
}

# bats test_tags=activate,activate:zdotdir,activate:zdotdir:zlogin
@test "zsh: in-place activation from .zlogin" {
  project_setup
  "$FLOX_BIN" edit -f "$BATS_TEST_DIRNAME/activate/only-once.toml"

  echo 'eval "$("$FLOX_BIN" activate)"' >> "$HOME/.zlogin"

  run zsh --interactive --login -c 'true'
  assert_success
  assert_output - <<EOF
Sourcing .zshenv
Setting PATH from .zshenv
Sourcing .zprofile
Setting PATH from .zprofile
Sourcing .zshrc
Setting PATH from .zshrc
Sourcing .zlogin
Setting PATH from .zlogin
sourcing hook.on-activate for first time
sourcing profile.common for first time
sourcing profile.zsh for first time
Sourcing .zlogout
Setting PATH from .zlogout
EOF
}

# bats test_tags=activate,activate:zdotdir,activate:zdotdir:zprofile
@test "zsh: in-place activation from .zprofile" {
  project_setup
  "$FLOX_BIN" edit -f "$BATS_TEST_DIRNAME/activate/only-once.toml"

  echo 'eval "$("$FLOX_BIN" activate)"' >> "$HOME/.zprofile"

  run zsh -i -l -c 'true'
  assert_success
  assert_output - <<EOF
Sourcing .zshenv
Setting PATH from .zshenv
Sourcing .zprofile
Setting PATH from .zprofile
sourcing hook.on-activate for first time
sourcing profile.common for first time
sourcing profile.zsh for first time
Sourcing .zshrc
Setting PATH from .zshrc
Sourcing .zlogin
Setting PATH from .zlogin
Sourcing .zlogout
Setting PATH from .zlogout
EOF
}

# ---------------------------------------------------------------------------- #

# bats test_tags=activate,activate:do_not_leak_FLOX_SHELL
@test "command: activation does not leak FLOX_SHELL variable" {
  project_setup
  FLOX_SHELL="bash" run $FLOX_BIN activate --dir "$PROJECT_DIR" -c env
  assert_success
  refute_output --partial "FLOX_SHELL="
  refute_output --partial "_flox_shell="
}

# bats test_tags=activate,activate:do_not_leak_FLOX_SHELL
@test "in-place: activation does not leak FLOX_SHELL variable" {
  project_setup
  run bash -c 'eval "$(FLOX_SHELL=bash $FLOX_BIN activate --dir $PROJECT_DIR)"; env'
  assert_success
  refute_output --partial "FLOX_SHELL="
  refute_output --partial "_flox_shell="
}

# ---------------------------------------------------------------------------- #

# bats test_tags=activate,activate:validate_hook_and_dotfile_sourcing
@test "bash: confirm hooks and dotfiles sourced correctly" {
  project_setup
  sed -i -e "s/^\[profile\]/${HELLO_PROFILE_SCRIPT//$'\n'/\\n}/" "$PROJECT_DIR/.flox/env/manifest.toml"
  sed -i -e "s/^\[hook\]/${VARS_HOOK_SCRIPT//$'\n'/\\n}/" "$PROJECT_DIR/.flox/env/manifest.toml"

  # Prevent `/etc/bashrc_Apple_Terminal` from altering output with:
  #   Saving session...completed.
  #   Deleting expired sessions...none found.
  if [[ "$NIX_SYSTEM" == *"-darwin" ]]; then
    touch "${HOME}/.bash_sessions_disable"
  fi

  # This test doesn't just confirm that the right things are sourced,
  # but that they are sourced in the correct order and exactly once.

  echo "Testing bash"
  run bash -l -c 'eval "$("$FLOX_BIN" activate)"'
  assert_success
  assert_equal "${#lines[@]}" 5
  assert_equal "${lines[0]}" "Sourcing .profile"
  assert_equal "${lines[1]}" "Setting PATH from .profile"
  assert_equal "${lines[2]}" "sourcing hook.on-activate"
  assert_equal "${lines[3]}" "sourcing profile.common"
  assert_equal "${lines[4]}" "sourcing profile.bash"
}

# bats test_tags=activate,activate:validate_hook_and_dotfile_sourcing
@test "fish: confirm hooks and dotfiles sourced correctly" {
  project_setup
  sed -i -e "s/^\[profile\]/${HELLO_PROFILE_SCRIPT//$'\n'/\\n}/" "$PROJECT_DIR/.flox/env/manifest.toml"
  sed -i -e "s/^\[hook\]/${VARS_HOOK_SCRIPT//$'\n'/\\n}/" "$PROJECT_DIR/.flox/env/manifest.toml"

  # This test doesn't just confirm that the right things are sourced,
  # but that they are sourced in the correct order and exactly once.

  run fish -c 'eval "$("$FLOX_BIN" activate)"'
  assert_success
  assert_equal "${#lines[@]}" 5
  assert_equal "${lines[0]}" "Sourcing config.fish"
  assert_equal "${lines[1]}" "Setting PATH from config.fish"
  assert_equal "${lines[2]}" "sourcing hook.on-activate"
  assert_equal "${lines[3]}" "sourcing profile.common"
  assert_equal "${lines[4]}" "sourcing profile.fish"
}

# bats test_tags=activate,activate:validate_hook_and_dotfile_sourcing
@test "tcsh: confirm hooks and dotfiles sourced correctly" {
  project_setup
  sed -i -e "s/^\[profile\]/${HELLO_PROFILE_SCRIPT//$'\n'/\\n}/" "$PROJECT_DIR/.flox/env/manifest.toml"
  sed -i -e "s/^\[hook\]/${VARS_HOOK_SCRIPT//$'\n'/\\n}/" "$PROJECT_DIR/.flox/env/manifest.toml"

  # This test doesn't just confirm that the right things are sourced,
  # but that they are sourced in the correct order and exactly once.

  run tcsh -c 'eval "`$FLOX_BIN activate`"'
  assert_success
  assert_equal "${#lines[@]}" 5
  assert_equal "${lines[0]}" "Sourcing .tcshrc"
  assert_equal "${lines[1]}" "Setting PATH from .tcshrc"
  assert_equal "${lines[2]}" "sourcing hook.on-activate"
  assert_equal "${lines[3]}" "sourcing profile.common"
  assert_equal "${lines[4]}" "sourcing profile.tcsh"
}

# bats test_tags=activate,activate:validate_hook_and_dotfile_sourcing
@test "zsh: confirm hooks and dotfiles sourced correctly" {
  project_setup
  sed -i -e "s/^\[profile\]/${HELLO_PROFILE_SCRIPT//$'\n'/\\n}/" "$PROJECT_DIR/.flox/env/manifest.toml"
  sed -i -e "s/^\[hook\]/${VARS_HOOK_SCRIPT//$'\n'/\\n}/" "$PROJECT_DIR/.flox/env/manifest.toml"

  # This test doesn't just confirm that the right things are sourced,
  # but that they are sourced in the correct order and exactly once.

  run zsh -i -l -c 'eval "$("$FLOX_BIN" activate)"'
  assert_success
  assert_equal "${#lines[@]}" 13
  assert_equal "${lines[0]}" "Sourcing .zshenv"
  assert_equal "${lines[1]}" "Setting PATH from .zshenv"
  assert_equal "${lines[2]}" "Sourcing .zprofile"
  assert_equal "${lines[3]}" "Setting PATH from .zprofile"
  assert_equal "${lines[4]}" "Sourcing .zshrc"
  assert_equal "${lines[5]}" "Setting PATH from .zshrc"
  assert_equal "${lines[6]}" "Sourcing .zlogin"
  assert_equal "${lines[7]}" "Setting PATH from .zlogin"
  assert_equal "${lines[8]}" "sourcing hook.on-activate"
  assert_equal "${lines[9]}" "sourcing profile.common"
  assert_equal "${lines[10]}" "sourcing profile.zsh"
  assert_equal "${lines[11]}" "Sourcing .zlogout"
  assert_equal "${lines[12]}" "Setting PATH from .zlogout"
}

# ---------------------------------------------------------------------------- #

# test function run for each shell to confirm _flox_activate_tracelevel set in
# nested activation
confirm_tracelevel() {
  shell="${1?}"
  # dotfile that performs an in-place activation, see longer description below
  extra_config_path="${2?}"
  extra_config_content="${3?}"

  # The shell-specific flox init scripts finish by unsetting the
  # _flox_activate_tracelevel environment variable, and this can
  # cause problems for an "outer" interactive activation when there
  # is an "inner" in-place activation happening by way of a "dotfile".

  # Set up this test by creating dotfiles which perform an in-place
  # activation, and then run an interactive activation of a second
  # environment to confirm that _flox_activate_tracelevel is set
  # for the outer activation.

  # Each of the shell-specific dotfiles has also been updated to emit a
  # warning if sourced without _flox_activate_tracelevel set in the
  # environment, so we also assert that this warning is not present
  # in any of the activation output.

  # Start by adding logic to create a semaphore file
  echo "$extra_config_content" > "$extra_config_path"

  # Activate the test environment, which will launch an interactive shell that
  # sources the relevant dotfile.

  FLOX_SHELL="$shell" run -0 expect "$TESTS_DIR/activate/activate.exp" "$PROJECT_DIR"
  refute_output --partial "_flox_activate_tracelevel not defined"
  run rm "$PROJECT_DIR/_flox_activate_tracelevel.in_test"
  assert_success
  run rm "$PROJECT_DIR/_flox_activate_tracelevel.not_defined"
  assert_failure
}

# bats test_tags=activate,activate:nested_flox_activate_tracelevel
@test "bash: confirm _flox_activate_tracelevel set in nested activation" {
  project_setup

  bashrc_content="$(cat <<EOF
touch "$PROJECT_DIR/_flox_activate_tracelevel.in_test"
test -n "\$_flox_activate_tracelevel" || touch "$PROJECT_DIR/_flox_activate_tracelevel.not_defined"
eval "\$($FLOX_BIN activate --dir $PROJECT_DIR)"
EOF
  )"

  confirm_tracelevel bash "$HOME/.bashrc.extra" "$bashrc_content"
}

# bats test_tags=activate,activate:nested_flox_activate_tracelevel
@test "fish: confirm _flox_activate_tracelevel set in nested activation" {
  project_setup

  config_fish_content="$(cat <<EOF
touch "$PROJECT_DIR/_flox_activate_tracelevel.in_test"
test -n "\$_flox_activate_tracelevel" || touch "$PROJECT_DIR/_flox_activate_tracelevel.not_defined"
eval "\$($FLOX_BIN activate --dir $PROJECT_DIR)"
EOF
  )"

  confirm_tracelevel fish "$HOME/.config/fish/config.fish.extra" "$config_fish_content"
}

# bats test_tags=activate,activate:nested_flox_activate_tracelevel
@test "tcsh: confirm _flox_activate_tracelevel set in nested activation" {
  project_setup

  tcshrc_content="$(cat <<EOF
touch "$PROJECT_DIR/_flox_activate_tracelevel.in_test"
test -n "\$_flox_activate_tracelevel" || touch "$PROJECT_DIR/_flox_activate_tracelevel.not_defined"
eval "\`$FLOX_BIN activate --dir $PROJECT_DIR\`"
EOF
  )"

  confirm_tracelevel tcsh "$HOME/.tcshrc.extra" "$tcshrc_content"
}

# bats test_tags=activate,activate:nested_flox_activate_tracelevel
@test "zsh: confirm _flox_activate_tracelevel set in nested activation" {
  project_setup

  zshrc_content="$(cat <<EOF
touch "$PROJECT_DIR/_flox_activate_tracelevel.in_test"
test -n "\$_flox_activate_tracelevel" || touch "$PROJECT_DIR/_flox_activate_tracelevel.not_defined"
eval "\$($FLOX_BIN activate --dir $PROJECT_DIR)"
EOF
  )"

  confirm_tracelevel zsh "$HOME/.zshrc.extra" "$zshrc_content"
}

# ---------------------------------------------------------------------------- #

@test "profile: RUST_SRC_PATH set when rustPlatform.rustLibSrc installed" {
  skip_x86_64_darwin_replay
  project_setup

  _FLOX_USE_CATALOG_MOCK="$GENERATED_DATA/resolve/rust-lib-src.yaml" \
    "$FLOX_BIN" install rustPlatform.rustLibSrc

  SCRIPT="$(cat <<'EOF'
    if ! [ -e "$FLOX_ENV/etc/profile.d/0501_rust.sh" ]; then
      echo "profile script did not exist" >&3
      exit 1
    fi
    if ! [ "$RUST_SRC_PATH" == "$FLOX_ENV" ]; then
      echo "variable was not set" >&3
      exit 1
    fi
EOF
  )"
  FLOX_SHELL=bash run "$FLOX_BIN" activate -c "$SCRIPT"
  assert_success
}

@test "profile: JUPYTER_PATH not modified when Jupyter is not installed" {
  project_setup

  # Shouldn't be set by default.
  run --separate-stderr "$FLOX_BIN" activate -c \
    "bash -c 'echo \"JUPYTER_PATH is: \$JUPYTER_PATH\"'"
  assert_success
  assert_output "JUPYTER_PATH is: "

  # Should respect existing variable from outside activation.
  JUPYTER_PATH="/fakepath" run --separate-stderr "$FLOX_BIN" activate -c \
    "bash -c 'echo \"JUPYTER_PATH is: \$JUPYTER_PATH\"'"
  assert_success
  assert_output "JUPYTER_PATH is: /fakepath"
}

@test "profile: JUPYTER_PATH is modified when Jupyter is installed" {
  skip_x86_64_darwin_replay
  # We don't need an environment, but we do need wait_for_activations to have a
  # PROJECT_DIR to look for
  project_setup_common

  PACKAGES_OUTER="jupyter python313Packages.jupyterlab-widgets"
  PACKAGES_INNER="jupyter python313Packages.jupyterlab-git"

  EXPECTED_NOTEBOOK="@jupyter-notebook/lab-extension"
  EXPECTED_WIDGETS="@jupyter-widgets/jupyterlab-manager"
  EXPECTED_GIT="@jupyterlab/git"

  # Test outer project by itself.
  "$FLOX_BIN" init --dir=outer
  _FLOX_USE_CATALOG_MOCK="$GENERATED_DATA/resolve/jupyterlabs_widgets.yaml" \
    run "$FLOX_BIN" install --dir=outer $PACKAGES_OUTER
  assert_success

  run "$FLOX_BIN" activate --dir=outer -c \
    "jupyter labextension list"
  assert_success
  assert_line --partial "$EXPECTED_NOTEBOOK" # from outer
  assert_line --partial "$EXPECTED_WIDGETS"  # from outer
  refute_line --partial "$EXPECTED_GIT"      # not from inner

  # Test outer and inner project combined.
  "$FLOX_BIN" init --dir=inner
  _FLOX_USE_CATALOG_MOCK="$GENERATED_DATA/resolve/jupyterlabs_git.yaml" \
    run "$FLOX_BIN" install --dir=inner $PACKAGES_INNER
  assert_success

  run "$FLOX_BIN" activate --dir=outer -c \
    "$FLOX_BIN activate --dir=inner -c \"jupyter labextension list\""
  assert_success
  assert_line --partial "$EXPECTED_NOTEBOOK" # from either
  assert_line --partial "$EXPECTED_WIDGETS"  # from outer
  assert_line --partial "$EXPECTED_GIT"      # from inner
}

@test "profile: CMAKE_PREFIX_PATH not modified when cmake is not installed" {
  project_setup

  # Shouldn't be set by default.
  run --separate-stderr "$FLOX_BIN" activate -c \
    "bash -c 'echo \"CMAKE_PREFIX_PATH is: \$CMAKE_PREFIX_PATH\"'"
  assert_success
  assert_output "CMAKE_PREFIX_PATH is: "

  # Should respect existing variable from outside activation.
  CMAKE_PREFIX_PATH="/fakepath" run --separate-stderr "$FLOX_BIN" activate -c \
    "bash -c 'echo \"CMAKE_PREFIX_PATH is: \$CMAKE_PREFIX_PATH\"'"
  assert_success
  assert_output "CMAKE_PREFIX_PATH is: /fakepath"
}

@test "profile: CMAKE_PREFIX_PATH is modified when cmake is installed" {
  skip_x86_64_darwin_replay
  # We don't need an environment, but we do need wait_for_activations to have a
  # PROJECT_DIR to look for
  project_setup_common

  "$FLOX_BIN" init
  _FLOX_USE_CATALOG_MOCK="$GENERATED_DATA/resolve/cmake-gnumake.yaml" \
    run "$FLOX_BIN" install cmake gnumake
  assert_success

  SCRIPT="$(cat <<'EOF'
    if [ "$CMAKE_PREFIX_PATH" != "$FLOX_ENV" ]; then
      echo "CMAKE_PREFIX_PATH was not set as expected" >&3
      exit 1
    fi
EOF
  )"
  FLOX_SHELL=bash run "$FLOX_BIN" activate -c "$SCRIPT"
  assert_success
}

# Packages installed to an environment may provide their own etc/profile.d
# scripts, which are linked into the rendered environment and must be sourced
# from $FLOX_ENV on activation, not just the scripts provided by the
# interpreter package.
@test "profile: package-provided profile.d scripts are sourced from FLOX_ENV" {
  project_setup

  # Fabricate a package that provides an etc/profile.d script and install it
  # to the environment as a store path.
  mkdir -p "$BATS_TEST_TMPDIR/pkg/etc/profile.d"
  cat > "$BATS_TEST_TMPDIR/pkg/etc/profile.d/0900_from-package.sh" <<'EOF'
export _FLOX_PROFILE_D_TEST_VAR="from-package-profile.d"
EOF
  pkg_store_path="$(nix --extra-experimental-features nix-command \
    store add --name profile-d-test-pkg "$BATS_TEST_TMPDIR/pkg")"
  run "$FLOX_BIN" install "$pkg_store_path"
  assert_success

  SCRIPT="$(cat <<'EOF'
    if ! [ -e "$FLOX_ENV/etc/profile.d/0900_from-package.sh" ]; then
      echo "package profile.d script was not linked into the environment" >&3
      exit 1
    fi
    if [ "$_FLOX_PROFILE_D_TEST_VAR" != "from-package-profile.d" ]; then
      echo "package profile.d script was not sourced" >&3
      exit 1
    fi
EOF
  )"
  FLOX_SHELL=bash run "$FLOX_BIN" activate -c "$SCRIPT"
  assert_success

  # Run mode sources only the interpreter's run-mode paths script from
  # $FLOX_ENV; package-provided scripts are linked into the run environment
  # but deliberately not sourced.
  RUN_SCRIPT="$(cat <<'EOF'
    if ! [ -e "$FLOX_ENV/etc/profile.d/0900_from-package.sh" ]; then
      echo "package profile.d script was not linked into the run environment" >&3
      exit 1
    fi
    case "$XDG_DATA_DIRS" in
      *"$FLOX_ENV/share"*) : ;;
      *)
        echo "run-mode paths script was not sourced" >&3
        exit 1
        ;;
    esac
    if [ -n "${_FLOX_PROFILE_D_TEST_VAR:-}" ]; then
      echo "package profile.d script was unexpectedly sourced in run mode" >&3
      exit 1
    fi
EOF
  )"
  FLOX_SHELL=bash run "$FLOX_BIN" activate -m run -c "$RUN_SCRIPT"
  assert_success
}

# The following tests exercise the [plugins] manifest section end to end
# with a minimal plugin package built on the fly: a package whose profile.d
# script reads its own [plugins.test-plugin] table via the flox_plugin_data
# activation helper and exports it verbatim.

# Build and install a minimal test-plugin package into the current project.
setup_test_plugin() {
  mkdir -p "$BATS_TEST_TMPDIR/test-plugin/etc/profile.d"
  cat > "$BATS_TEST_TMPDIR/test-plugin/etc/profile.d/0900_test-plugin.sh" <<'EOF'
# shellcheck shell=bash
_test_plugin_data="$(flox_plugin_data test-plugin)"
export TEST_PLUGIN_DATA="$_test_plugin_data"
EOF
  pkg_store_path="$(nix --extra-experimental-features nix-command \
    store add --name test-plugin "$BATS_TEST_TMPDIR/test-plugin")"
  run "$FLOX_BIN" install "$pkg_store_path"
  assert_success
}

# bats test_tags=activate,activate:plugins
@test "plugins: profile.d script reads its [plugins] data via flox_plugin_data" {
  project_setup
  setup_test_plugin

  {
    cat "$PROJECT_DIR/.flox/env/manifest.toml"
    echo
    echo '[plugins.test-plugin]'
    echo 'MY_VALUE = "hello-plugins"'
  } | "$FLOX_BIN" edit -f -

  run "$FLOX_BIN" activate -c \
    "bash -c 'echo TEST_PLUGIN_DATA is: \${TEST_PLUGIN_DATA:-unset}'"
  assert_success
  assert_output --partial 'TEST_PLUGIN_DATA is: {"MY_VALUE":"hello-plugins"}'
}

# bats test_tags=activate,activate:plugins
@test "plugins: plugin scripts can read variables from [vars]" {
  project_setup

  mkdir -p "$BATS_TEST_TMPDIR/vars-plugin/etc/profile.d"
  cat > "$BATS_TEST_TMPDIR/vars-plugin/etc/profile.d/0900_vars-plugin.sh" <<'EOF'
# shellcheck shell=bash
export TEST_PLUGIN_SEES_VAR="${MY_VAR:-unset}"
EOF
  pkg_store_path="$(nix --extra-experimental-features nix-command \
    store add --name vars-plugin "$BATS_TEST_TMPDIR/vars-plugin")"

  # The init template already declares a [vars] table, so write a complete
  # manifest rather than appending a duplicate one.
  "$FLOX_BIN" edit -f - <<< "$(with_latest_schema "$(cat <<EOF
[install]
vars-plugin.store-path = "$pkg_store_path"

[vars]
MY_VAR = "from-vars"
EOF
  )")"

  run "$FLOX_BIN" activate -c \
    "bash -c 'echo TEST_PLUGIN_SEES_VAR is: \${TEST_PLUGIN_SEES_VAR:-unset}'"
  assert_success
  assert_output --partial 'TEST_PLUGIN_SEES_VAR is: from-vars'
}

# bats test_tags=activate,activate:plugins
@test "plugins: variables exported by plugin scripts win over same-named [vars]" {
  project_setup

  mkdir -p "$BATS_TEST_TMPDIR/clobber-plugin/etc/profile.d"
  cat > "$BATS_TEST_TMPDIR/clobber-plugin/etc/profile.d/0900_clobber-plugin.sh" <<'EOF'
# shellcheck shell=bash
export TEST_PLUGIN_SEES_VAR="${MY_VAR:-unset}"
export MY_VAR="plugin-value"
EOF
  pkg_store_path="$(nix --extra-experimental-features nix-command \
    store add --name clobber-plugin "$BATS_TEST_TMPDIR/clobber-plugin")"

  # The init template already declares a [vars] table, so write a complete
  # manifest rather than appending a duplicate one.
  "$FLOX_BIN" edit -f - <<< "$(with_latest_schema "$(cat <<EOF
[install]
clobber-plugin.store-path = "$pkg_store_path"

[vars]
MY_VAR = "user-value"
EOF
  )")"

  run "$FLOX_BIN" activate -c \
    "bash -c 'echo plugin saw: \${TEST_PLUGIN_SEES_VAR:-unset}, final: \${MY_VAR:-unset}'"
  assert_success
  assert_output --partial 'plugin saw: user-value, final: plugin-value'
}

# bats test_tags=activate,activate:plugins
@test "plugins: a failing plugin script blocks activation" {
  project_setup
  setup_test_plugin

  # No [plugins.test-plugin] table in the manifest: flox_plugin_data errors,
  # and the failure of the plugin's profile.d script fails the activation.
  run "$FLOX_BIN" activate -c \
    "bash -c 'echo TEST_PLUGIN_DATA is: \${TEST_PLUGIN_DATA:-unset}'"
  assert_failure
  assert_output --partial "no [plugins.test-plugin] data"
}

# bats test_tags=activate,activate:plugins
@test "plugins: vars exported by plugin scripts are visible in hook.on-activate" {
  project_setup
  setup_test_plugin

  # The init template already declares a [hook] table, so write a complete
  # manifest rather than appending a duplicate one.
  "$FLOX_BIN" edit -f - <<< "$(with_latest_schema "$(cat <<EOF
[install]
test-plugin.store-path = "$pkg_store_path"

[plugins.test-plugin]
MY_VALUE = "hello-plugins"

[hook]
on-activate = "echo hook sees: \$TEST_PLUGIN_DATA"
EOF
  )")"

  run "$FLOX_BIN" activate -c "true"
  assert_success
  assert_output --partial 'hook sees: {"MY_VALUE":"hello-plugins"}'
}

# bats test_tags=activate,activate:plugins
@test "plugins: flox_plugin_data works in build mode" {
  skip_x86_64_darwin_replay
  project_setup
  setup_test_plugin

  # `hello` gives the environment a resolved package set to build against.
  # The build below is manifest-only — the project has no Nix expressions —
  # so nothing here queries the catalog for base catalog information.
  _FLOX_USE_CATALOG_MOCK="$GENERATED_DATA/resolve/hello.yaml" \
    "$FLOX_BIN" edit -f - <<< "$(with_latest_schema "$(cat <<EOF

[install]
hello.pkg-path = "hello"
test-plugin.store-path = "$pkg_store_path"

[plugins.test-plugin]
MY_VALUE = "hello-plugins"

[build.echo-plugin-data]
command = '''
  mkdir -p \$out
  echo "\$TEST_PLUGIN_DATA" > \$out/data
'''
EOF
  )")"

  run "$FLOX_BIN" build echo-plugin-data
  assert_success
  run cat "result-echo-plugin-data/data"
  assert_success
  assert_output '{"MY_VALUE":"hello-plugins"}'
}

@test "activate works with fish 3.2.2" {
  skip_x86_64_darwin_replay
  if [ "$NIX_SYSTEM" == aarch64-linux ]; then
    # running fish at all on aarch64-linux throws:
    # terminate called after throwing an instance of 'std::bad_alloc'
    #   what():  std::bad_alloc
    skip "fish 3.2.2 is broken on aarch64-linux"
  fi
  project_setup
  _FLOX_USE_CATALOG_MOCK="$GENERATED_DATA/resolve/fish_3_2_2.yaml" \
    "$FLOX_BIN" install fish@3.2.2

  FLOX_SHELL="./.flox/run/$NIX_SYSTEM.$PROJECT_NAME-dev/bin/fish" run "$FLOX_BIN" activate -c "echo \$FISH_VERSION"
  assert_success
  # fish doesn't have the equivalent of set -e, so refute "Error"
  refute_output --partial Error
  assert_output --partial "3.2.2"
}

@test "in-place activate works with bash 3" {
  skip_x86_64_darwin_replay
  if ! /bin/bash --version | grep -q "GNU bash, version 3"; then
    skip "No bash 3 at /bin/bash"
  fi
  project_setup
  MANIFEST_CONTENTS="$(cat << "EOF"
    version = 1

    [install]
    hello.pkg-path = "hello"

    [profile]
    common = """
      echo "profile.common"
    """
    bash = """
      echo "profile.bash"
    """
    [hook]
    on-activate = """
      echo "hook.on-activate"
    """
EOF
  )"

  echo "$MANIFEST_CONTENTS" | _FLOX_USE_CATALOG_MOCK="$GENERATED_DATA/resolve/hello.yaml" \
    "$FLOX_BIN" edit -f -

  hello_path="$(realpath $PROJECT_DIR)/.flox/run/$NIX_SYSTEM.$PROJECT_NAME-dev/bin/hello"
  run /bin/bash -c "eval \"\$(\"$FLOX_BIN\" activate)\" && which hello"
  assert_success
  assert_output - <<EOF
hook.on-activate
profile.common
profile.bash
$hello_path
EOF
}

@test "no unset variables in bash" {
  project_setup
  run bash <(cat <<'EOF'
  set -u
  eval "$($FLOX_BIN activate)"
EOF
)
  refute_output --partial "_flox"
  refute_output --partial "_FLOX"
}

@test "no unset variables in zsh" {
  project_setup
  run zsh <(cat <<'EOF'
  set -u
  eval "$($FLOX_BIN activate)"
EOF
)
  refute_output --partial "_flox"
  refute_output --partial "_FLOX"
}

@test "nested interactive activate fails" {
  project_setup
  run bash <(cat <<'EOF'
    _expect="$(command -v expect)"
    eval "$("$FLOX_BIN" activate)"

    $_expect "$TESTS_DIR/activate/activate.exp" "$PROJECT_DIR"
EOF
)
  assert_failure
  assert_output --partial "Environment '$PROJECT_NAME' is already active"
}

# ---------------------------------------------------------------------------- #
# Test that attach does not run hooks a second time after they've already been
# run by the initial activation
# Run test for each of 3 activation modes
# Don't test for every shell since hooks are run in our activation scripts
# before starting the user's shell
# ---------------------------------------------------------------------------- #

attach_runs_hooks_once() {
  mode="${1?}"

  echo "$HOOK_ONLY_ONCE" | "$FLOX_BIN" edit -f -

  mkfifo activate_started_fifo
  # Will get cat'ed in teardown
  TEARDOWN_FIFO="$PROJECT_DIR/teardown_activate"
  mkfifo "$TEARDOWN_FIFO"

  FLOX_SHELL=bash "$FLOX_BIN" activate -c "echo > activate_started_fifo && echo > \"$TEARDOWN_FIFO\"" 2> output 3>&- &

  cat activate_started_fifo
  run cat output
  assert_output --partial "sourcing hook.on-activate for first time"
  assert_output --partial "hook.on-activate"

  case "$mode" in
    interactive)
      run expect "$TESTS_DIR/activate/attach.exp" "$PROJECT_DIR" true
      ;;
    command)
      run "$FLOX_BIN" activate -c true
      ;;
    in-place)
      run bash -c 'eval "$("$FLOX_BIN" activate)"'
      ;;
  esac
  assert_success

  refute_output --partial "sourcing hook.on-activate for first time"
}

# bats test_tags=activate,activate:attach
@test "interactive: attach runs hook once" {
  project_setup
  attach_runs_hooks_once interactive
}

# bats test_tags=activate,activate:attach
@test "command-mode: attach runs hook once" {
  project_setup
  attach_runs_hooks_once command
}

# bats test_tags=activate,activate:attach
@test "in-place: attach runs hook once" {
  project_setup
  attach_runs_hooks_once in-place
}

# ---------------------------------------------------------------------------- #

# ---------------------------------------------------------------------------- #
# Test that attach runs profile scripts even though they have already been run
# by the initial activation
# Run test for 4 shells in each of 3 modes
# ---------------------------------------------------------------------------- #

attach_runs_profile_twice() {
  shell="${1?}"
  mode="${2?}"

  "$FLOX_BIN" edit -f "$TESTS_DIR/activate/attach_runs_profile_twice.toml"

  mkfifo activate_started_fifo
  # Will get cat'ed in teardown
  TEARDOWN_FIFO="$PROJECT_DIR/teardown_activate"
  mkfifo "$TEARDOWN_FIFO"

  # Our tcsh quoting appears to be broken so don't quote $TEARDOWN_FIFO
  FLOX_SHELL="$shell" "$FLOX_BIN" activate -c "bash -c \"echo > activate_started_fifo && echo > $TEARDOWN_FIFO\"" >> output 2>&1 3>&- &

  cat activate_started_fifo
  run cat output
  assert_output --partial "sourcing profile.common"
  assert_output --partial "sourcing profile.$shell"

  case "$mode" in
    interactive)
      FLOX_SHELL="$shell" run expect "$TESTS_DIR/activate/attach.exp" "$PROJECT_DIR" true
      ;;
    command)
      FLOX_SHELL="$shell" run "$FLOX_BIN" activate -c true
      ;;
    in-place)
      if [ "$shell" == "tcsh" ]; then
        run "$shell" -c 'eval "`"$FLOX_BIN" activate`"'
      else
        run "$shell" -c 'eval "$("$FLOX_BIN" activate)"'
      fi
      ;;
  esac

  assert_success
  assert_output --partial "sourcing profile.common"
  assert_output --partial "sourcing profile.$shell"
}

# bats test_tags=activate,activate:attach
@test "bash: interactive: attach runs profile twice" {
  project_setup
  attach_runs_profile_twice bash interactive
}

# bats test_tags=activate,activate:attach
@test "bash: command-mode: attach runs profile twice" {
  project_setup
  attach_runs_profile_twice bash command
}

# bats test_tags=activate,activate:attach
@test "bash: in-place: attach runs profile twice" {
  project_setup
  attach_runs_profile_twice bash in-place
}

# bats test_tags=activate,activate:attach
@test "fish: interactive: attach runs profile twice" {
  project_setup
  attach_runs_profile_twice fish interactive
}

# bats test_tags=activate,activate:attach
@test "fish: command-mode: attach runs profile twice" {
  project_setup
  attach_runs_profile_twice fish command
}

# bats test_tags=activate,activate:attach
@test "fish: in-place: attach runs profile twice" {
  project_setup
  attach_runs_profile_twice fish in-place
}

# bats test_tags=activate,activate:attach
@test "tcsh: interactive: attach runs profile twice" {
  project_setup
  attach_runs_profile_twice tcsh interactive
}

# bats test_tags=activate,activate:attach
@test "tcsh: command-mode: attach runs profile twice" {
  project_setup
  attach_runs_profile_twice tcsh command
}

# bats test_tags=activate,activate:attach
@test "tcsh: in-place: attach runs profile twice" {
  project_setup
  attach_runs_profile_twice tcsh in-place
}

# bats test_tags=activate,activate:attach
@test "zsh: interactive: attach runs profile twice" {
  project_setup
  attach_runs_profile_twice zsh interactive
}

# bats test_tags=activate,activate:attach
@test "zsh: command-mode: attach runs profile twice" {
  project_setup
  attach_runs_profile_twice zsh command
}

# bats test_tags=activate,activate:attach
@test "zsh: in-place: attach runs profile twice" {
  project_setup
  attach_runs_profile_twice zsh in-place
}

# ---------------------------------------------------------------------------- #

# ---------------------------------------------------------------------------- #
# Test that attach sets vars exported in hooks
# Run test for 4 shells in each of 3 modes
# ---------------------------------------------------------------------------- #

attach_sets_hook_vars() {
  shell="${1?}"
  mode="${2?}"

  MANIFEST_CONTENTS="$(cat << "EOF"
    version = 1

    [hook]
    on-activate = """
      export HOOK_ON_ACTIVATE="hook.on-activate var"
    """
EOF
  )"
  echo "$MANIFEST_CONTENTS" | "$FLOX_BIN" edit -f -

  mkfifo activate_started_fifo
  # Will get cat'ed in teardown
  TEARDOWN_FIFO="$PROJECT_DIR/teardown_activate"
  mkfifo "$TEARDOWN_FIFO"

  # Our tcsh quoting appears to be broken so don't quote $TEARDOWN_FIFO
  FLOX_SHELL="$shell" "$FLOX_BIN" activate -c "bash -c \"echo > activate_started_fifo && echo > $TEARDOWN_FIFO\"" >> output 2>&1 3>&- &

  cat activate_started_fifo

  case "$mode" in
    interactive)
      FLOX_SHELL="$shell" run expect "$TESTS_DIR/activate/attach.exp" "$PROJECT_DIR" "echo \$HOOK_ON_ACTIVATE"
      ;;
    command)
      FLOX_SHELL="$shell" run "$FLOX_BIN" activate -c "echo \$HOOK_ON_ACTIVATE"
      ;;
    in-place)
      if [ "$shell" == "tcsh" ]; then
        run "$shell" -c 'eval "`"$FLOX_BIN" activate`" && echo "$HOOK_ON_ACTIVATE"'
      else
        run "$shell" -c 'eval "$("$FLOX_BIN" activate)" && echo "$HOOK_ON_ACTIVATE"'
      fi
      ;;
  esac

  assert_success
  assert_output --partial "hook.on-activate var"
}

# bats test_tags=activate,activate:attach
@test "bash: interactive: attach sets vars from hook" {
  project_setup
  attach_sets_hook_vars bash interactive
}

# bats test_tags=activate,activate:attach
@test "bash: command-mode: attach sets vars from hook" {
  project_setup
  attach_sets_hook_vars bash command
}

# bats test_tags=activate,activate:attach
@test "bash: in-place: attach sets vars from hook" {
  project_setup
  attach_sets_hook_vars bash in-place
}

# bats test_tags=activate,activate:attach
@test "fish: interactive: attach sets vars from hook" {
  project_setup
  attach_sets_hook_vars fish interactive
}

# bats test_tags=activate,activate:attach
@test "fish: command-mode: attach sets vars from hook" {
  project_setup
  attach_sets_hook_vars fish command
}

# bats test_tags=activate,activate:attach
@test "fish: in-place: attach sets vars from hook" {
  project_setup
  attach_sets_hook_vars fish in-place
}

# bats test_tags=activate,activate:attach
@test "tcsh: interactive: attach sets vars from hook" {
  project_setup
  attach_sets_hook_vars tcsh interactive
}

# bats test_tags=activate,activate:attach
@test "tcsh: command-mode: attach sets vars from hook" {
  project_setup
  attach_sets_hook_vars tcsh command
}

# bats test_tags=activate,activate:attach
@test "tcsh: in-place: attach sets vars from hook" {
  project_setup
  attach_sets_hook_vars tcsh in-place
}

# bats test_tags=activate,activate:attach
@test "zsh: interactive: attach sets vars from hook" {
  project_setup
  attach_sets_hook_vars zsh interactive
}

# bats test_tags=activate,activate:attach
@test "zsh: command-mode: attach sets vars from hook" {
  project_setup
  attach_sets_hook_vars zsh command
}

# bats test_tags=activate,activate:attach
@test "zsh: in-place: attach sets vars from hook" {
  project_setup
  attach_sets_hook_vars zsh in-place
}

# ---------------------------------------------------------------------------- #

# ---------------------------------------------------------------------------- #
# Test that attach sets vars set in profile scripts
# Run test for 4 shells in each of 3 modes
# ---------------------------------------------------------------------------- #

attach_sets_profile_vars() {
  shell="${1?}"
  mode="${2?}"
  MANIFEST_CONTENTS="${3?}"

  echo "$MANIFEST_CONTENTS" | "$FLOX_BIN" edit -f -

  mkfifo activate_started_fifo
  # Will get cat'ed in teardown
  TEARDOWN_FIFO="$PROJECT_DIR/teardown_activate"
  mkfifo "$TEARDOWN_FIFO"

  # Our tcsh quoting appears to be broken so don't quote $TEARDOWN_FIFO
  FLOX_SHELL="$shell" "$FLOX_BIN" activate -c "bash -c \"echo > activate_started_fifo && echo > $TEARDOWN_FIFO\"" 3>&- &

  cat activate_started_fifo

  case "$mode" in
    interactive)
      # using assert_line with expect is racey so just direct the output we need to a file
      FLOX_SHELL="$shell" expect "$TESTS_DIR/activate/attach.exp" "$PROJECT_DIR" "echo \$PROFILE_COMMON > output && echo \$PROFILE_$shell >> output"
      run cat output
      ;;
    command)
      FLOX_SHELL="$shell" run "$FLOX_BIN" activate -c "echo \$PROFILE_COMMON && echo \$PROFILE_$shell"
      ;;
    in-place)
      if [ "$shell" == "tcsh" ]; then
        # Single quote what we don't want expanded
        # Double quote $shell
        run "$shell" -c 'eval "`"$FLOX_BIN" activate`" && echo $PROFILE_COMMON && echo $PROFILE_'"$shell"
      else
        # Single quote what we don't want expanded
        # Double quote $shell
        run "$shell" -c 'eval "$("$FLOX_BIN" activate)" && echo $PROFILE_COMMON && echo $PROFILE_'"$shell"
      fi
      ;;
  esac

  assert_success
  # use assert_line rather than --partial since fish will print errors like
  # Unsupported use of '='. In fish, please use 'set PROFILE_COMMON "profile.common var"'.
  assert_line "profile.common var"
  assert_line "profile.$shell var"
}

BASH_ATTACH_SETS_PROFILE_VARS_MANIFEST_CONTENTS="$(cat << "EOF"
  version = 1

  [profile]
  common = """
    PROFILE_COMMON="profile.common var"
  """
  bash = """
    PROFILE_bash="profile.bash var"
  """
EOF
)"

# bats test_tags=activate,activate:attach
@test "bash: interactive: attach sets vars from profile" {
  project_setup
  attach_sets_profile_vars bash interactive "$BASH_ATTACH_SETS_PROFILE_VARS_MANIFEST_CONTENTS"
}

# bats test_tags=activate,activate:attach
@test "bash: command-mode: attach sets vars from profile" {
  project_setup
  attach_sets_profile_vars bash command "$BASH_ATTACH_SETS_PROFILE_VARS_MANIFEST_CONTENTS"
}

# bats test_tags=activate,activate:attach
@test "bash: in-place: attach sets vars from profile" {
  project_setup
  attach_sets_profile_vars bash in-place "$BASH_ATTACH_SETS_PROFILE_VARS_MANIFEST_CONTENTS"
}

FISH_ATTACH_SETS_PROFILE_VARS_MANIFEST_CONTENTS="$(cat << "EOF"
  version = 1

  [profile]
  common = """
    set -g PROFILE_COMMON "profile.common var"
  """
  fish = """
    set -g PROFILE_fish "profile.fish var"
  """
EOF
)"

# bats test_tags=activate,activate:attach
@test "fish: interactive: attach sets vars from profile" {
  project_setup
  attach_sets_profile_vars fish interactive "$FISH_ATTACH_SETS_PROFILE_VARS_MANIFEST_CONTENTS"
}

# bats test_tags=activate,activate:attach
@test "fish: command-mode: attach sets vars from profile" {
  project_setup
  attach_sets_profile_vars fish command "$FISH_ATTACH_SETS_PROFILE_VARS_MANIFEST_CONTENTS"
}

# bats test_tags=activate,activate:attach
@test "fish: in-place: attach sets vars from profile" {
  project_setup
  attach_sets_profile_vars fish in-place "$FISH_ATTACH_SETS_PROFILE_VARS_MANIFEST_CONTENTS"
}

TCSH_ATTACH_SETS_PROFILE_VARS_MANIFEST_CONTENTS="$(cat << "EOF"
  version = 1

  [profile]
  common = """
    set PROFILE_COMMON="profile.common var"
  """
  tcsh = """
    set PROFILE_tcsh="profile.tcsh var"
  """
EOF
)"

# bats test_tags=activate,activate:attach
@test "tcsh: interactive: attach sets vars from profile" {
  project_setup
  attach_sets_profile_vars tcsh interactive "$TCSH_ATTACH_SETS_PROFILE_VARS_MANIFEST_CONTENTS"
}

# bats test_tags=activate,activate:attach
@test "tcsh: command-mode: attach sets vars from profile" {
  project_setup
  attach_sets_profile_vars tcsh command "$TCSH_ATTACH_SETS_PROFILE_VARS_MANIFEST_CONTENTS"
}

# bats test_tags=activate,activate:attach
@test "tcsh: in-place: attach sets vars from profile" {
  project_setup
  attach_sets_profile_vars tcsh in-place "$TCSH_ATTACH_SETS_PROFILE_VARS_MANIFEST_CONTENTS"
}

ZSH_ATTACH_SETS_PROFILE_VARS_MANIFEST_CONTENTS="$(cat << "EOF"
  version = 1

  [profile]
  common = """
    PROFILE_COMMON="profile.common var"
  """
  zsh = """
    PROFILE_zsh="profile.zsh var"
  """
EOF
)"

# bats test_tags=activate,activate:attach
@test "zsh: interactive: attach sets vars from profile" {
  project_setup
  attach_sets_profile_vars zsh interactive "$ZSH_ATTACH_SETS_PROFILE_VARS_MANIFEST_CONTENTS"
}

# bats test_tags=activate,activate:attach
@test "zsh: command-mode: attach sets vars from profile" {
  project_setup
  attach_sets_profile_vars zsh command "$ZSH_ATTACH_SETS_PROFILE_VARS_MANIFEST_CONTENTS"
}

# bats test_tags=activate,activate:attach
@test "zsh: in-place: attach sets vars from profile" {
  project_setup
  attach_sets_profile_vars zsh in-place "$ZSH_ATTACH_SETS_PROFILE_VARS_MANIFEST_CONTENTS"
}

# ---------------------------------------------------------------------------- #

# ---------------------------------------------------------------------------- #
# Test that attach sets vars set in profile scripts
# Run test for 4 shells in each of 3 modes
# ---------------------------------------------------------------------------- #

activation_gets_cleaned_up() {
  mode="${1?}"

  MANIFEST_CONTENTS="$(cat << "EOF"
    version = 1

    [hook]
    on-activate = """
      export FOO="$injected"
    """
EOF
  )"

  echo "$MANIFEST_CONTENTS" | "$FLOX_BIN" edit -f -

  mkfifo activate_started_fifo
  # Will get cat'ed in teardown
  TEARDOWN_FIFO="$PROJECT_DIR/teardown_activate"
  mkfifo "$TEARDOWN_FIFO"

  # Start a first_activation which sets FOO=first_activation
  case "$mode" in
    command)
      FLOX_SHELL=bash injected="first_activation" "$FLOX_BIN" activate -c "echo \$FOO > output && echo > activate_started_fifo && echo > $TEARDOWN_FIFO" 3>&- &
      ;;
    in-place)
      TEARDOWN_FIFO="$TEARDOWN_FIFO" injected="first_activation" bash -c 'eval "$("$FLOX_BIN" activate)" && echo $FOO > output && echo > activate_started_fifo && echo > "$TEARDOWN_FIFO"' 3>&- &
      ;;
  esac

  cat activate_started_fifo

  run cat output
  assert_success
  assert_output "first_activation"

  # Run a second activation which should attach to the first,
  # so FOO should still be first_activation
  injected="second_activation" run --separate-stderr "$FLOX_BIN" activate -c "echo \$FOO"
  assert_success
  assert_output "first_activation"

  # Teardown the first activation and wait for the executive to clean it up
  cat "$TEARDOWN_FIFO"
  unset TEARDOWN_FIFO # otherwise teardown will hang
  wait_for_activations "$PROJECT_DIR"

  # Verify that a third activation starts rather than attaching
  injected="third_activation" run  "$FLOX_BIN" activate -c "echo \$FOO"
  assert_success
  assert_output --partial "third_activation"
}

# bats test_tags=activate,activate:attach
@test "command-mode: activation gets cleaned up and subsequent activation starts" {
  project_setup
  activation_gets_cleaned_up command
}

# bats test_tags=activate,activate:attach
@test "in-place: activation gets cleaned up and subsequent activation starts" {
  project_setup
  activation_gets_cleaned_up in-place
}

# ---------------------------------------------------------------------------- #

@test "in-place: repeat activations work after modifying environment" {
  skip_x86_64_darwin_replay
  project_setup

  # TODO: https://github.com/flox/flox/issues/2164
  # Clutters the `assert_output`.
  run find "${HOME}" -type f -exec grep -qs 'Setting PATH' {} \; -delete
  assert_success

  # Modify the environment from an in-place activation and then perform another
  # in-place activation, which will generate a new store path and activation ID,
  # to simulate RC file nesting for sub-shells or a terminal multiplexer.
  run bash -c '
    eval "$(${FLOX_BIN} activate -d ${PROJECT_DIR})"
    _FLOX_USE_CATALOG_MOCK="$GENERATED_DATA/resolve/hello.yaml" \
      "$FLOX_BIN" install hello
    eval "$(${FLOX_BIN} activate -d ${PROJECT_DIR})"
  '
  # There should be no errors from the in-place activations.
  assert_output --partial "✔ 'hello' installed to environment '${PROJECT_NAME}'"
  assert_success

  # Additional activations of the modified environment should still work.
  run "$FLOX_BIN" activate -d "${PROJECT_DIR}" -c hello
  assert_success
  assert_output "Hello, world!"
}

# ---------------------------------------------------------------------------- #

# bats test_tags=activate,activate:attach
# NB: There is a corresponding test in `services.bats`.
@test "activate: handles differences in state.json version" {
  project_setup

  # TODO: Workaround for https://github.com/flox/flox/issues/2164
  rm "${HOME}/.bashrc"

  # Prevent backtraces from `flox-activations` leaking into output.
  unset RUST_BACKTRACE

  export -f jq_edit
  SCRIPT="$(cat <<'EOF'
      echo "Started outer activation.."
      echo "$$" > activation_pid

      ACTIVATIONS_DIR=$("$FLOX_BIN" activation-state -d "$PROJECT_DIR")
      STATE_PATH="${ACTIVATIONS_DIR}/state.json"

      # Stop the executive before making changes to state.json which will
      # cause it to exit with an error on the next polling loop.
      EXECUTIVE_PID=$(jq --exit-status --raw-output '.executive_pid' "$STATE_PATH")
      kill -9 "$EXECUTIVE_PID"

      # Fake an older version.
      jq_edit "$STATE_PATH" '.version = 0'

      # This should fail because the outer activation is still attached and running.
      echo "Attempting inner activation.."
      "$FLOX_BIN" activate -- true
EOF
  )"
  FLOX_SHELL=bash run "$FLOX_BIN" activate -c "$SCRIPT"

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
}

# bats test_tags=activate,activate:attach
@test "activate: handles differences in mode" {
  project_setup

  # TODO: Workaround for https://github.com/flox/flox/issues/2164
  rm "${HOME}/.bashrc"

  # Prevent backtraces from `flox-activations` leaking into output.
  unset RUST_BACKTRACE

  SCRIPT="$(cat <<'EOF'
      echo "Started outer activation.."
      echo "$$" > activation_pid

      echo "Attempting inner activation.."
      "$FLOX_BIN" activate -m dev -- true
EOF
  )"
  FLOX_SHELL=bash run "$FLOX_BIN" activate -m run -c "$SCRIPT"

  # Capture from the previous activation.
  ACTIVATION_PID=$(cat activation_pid)

  assert_failure
  assert_output "Started outer activation..
Attempting inner activation..
✘ ERROR: Environment can't be activated in 'dev' mode while there are existing activations in 'run' mode

Exit all activations of the environment and try again.
PIDs of the running activations: ${ACTIVATION_PID}"
}

# ---------------------------------------------------------------------------- #

# Sub-commands like `flox-activations` depend on this.
@test "activate: sets FLOX_DISABLE_METRICS from config" {
  project_setup

  # Set in isolated config.
  "$FLOX_BIN" config --set disable_metrics true
  # Unset from test suite.
  unset FLOX_DISABLE_METRICS

  run --separate-stderr "$FLOX_BIN" activate -c "printenv FLOX_DISABLE_METRICS"
  assert_output "true"
}

# ---------------------------------------------------------------------------- #


# bats test_tags=activate,activate:path
@test "INFOPATH keeps the default search path" {
  project_setup

  # Both info(1) and emacs treat a trailing separator in INFOPATH as "append
  # the default (compiled-in) search path here". Asserting on that marker
  # tests the exact mechanism that keeps system manuals (e.g. the built-in
  # emacs manual) discoverable; neither tool is available in the sandbox to
  # assert on directly.

  # An unset INFOPATH must gain a trailing colon.
  run env -u INFOPATH "$FLOX_BIN" activate -c "sh -c 'echo \$INFOPATH'"
  assert_success
  assert_output --regexp "/share/info:$"

  # An empty INFOPATH behaves the same as unset.
  INFOPATH= run "$FLOX_BIN" activate -c "sh -c 'echo \$INFOPATH'"
  assert_success
  assert_output --regexp "/share/info:$"

  # An INFOPATH that already ends with the marker is preserved without
  # gaining an extra empty entry.
  INFOPATH=/home/bob/info: run "$FLOX_BIN" activate -c "sh -c 'echo \$INFOPATH'"
  assert_success
  assert_output --regexp "/share/info:/home/bob/info:$"
  refute_output --regexp "::"

  # An INFOPATH without the marker deliberately excludes the default search
  # path; that choice is preserved rather than forcing the marker back in.
  INFOPATH=/some/info run "$FLOX_BIN" activate -c "sh -c 'echo \$INFOPATH'"
  assert_success
  assert_output --regexp "/share/info:/some/info$"
}

# bats test_tags=activate,activate:attach
@test "attach doesn't break MANPATH" {
  skip_x86_64_darwin_replay
  project_setup

  # Ensure that an empty MANPATH is replaced with something with a trailing
  # colon so that the default list is honoured as a fallback.
  MANPATH= run "$FLOX_BIN" activate -c "sh -c 'echo \$MANPATH'"
  assert_success
  assert_output --regexp ".*:$"

  "$FLOX_BIN" init -d vim
  _FLOX_USE_CATALOG_MOCK="$GENERATED_DATA/resolve/vim.yaml" "$FLOX_BIN" install -d vim vim

  "$FLOX_BIN" init -d emacs
  _FLOX_USE_CATALOG_MOCK="$GENERATED_DATA/resolve/emacs.yaml" "$FLOX_BIN" install -d emacs emacs

  mkfifo activate_started_fifo
  # Will get cat'ed in teardown
  TEARDOWN_FIFO="$PROJECT_DIR/teardown_activate"
  mkfifo "$TEARDOWN_FIFO"

  # TODO: install `man` package to test environment, but in meantime
  # just capture the full path to man before activating.
  _man="$(command -v man)"

  case "$NIX_SYSTEM" in
    *-linux)
      VIM_MAN="$(realpath "$PROJECT_DIR/vim/.flox/run/$NIX_SYSTEM.vim-dev/share/man/man1/vim.1.gz")"
      EMACS_MAN="$(realpath "$PROJECT_DIR/emacs/.flox/run/$NIX_SYSTEM.emacs-dev/share/man/man1/emacs.1.gz")"

      # Neither environment starts out in MANPATH
      run $_man --path
      assert_success
      refute_output --regexp ".*$PROJECT_DIR/vim/.flox/run/$NIX_SYSTEM.vim-dev/share/man.*"
      refute_output --regexp ".*$PROJECT_DIR/emacs/.flox/run/$NIX_SYSTEM.emacs-dev/share/man.*"

      # vim gets added to MANPATH
      _man=$_man FLOX_SHELL=bash "$FLOX_BIN" activate -d vim -c "$_man --path vim > output; echo > activate_started_fifo && echo > \"$TEARDOWN_FIFO\"" 3>&- &
      cat activate_started_fifo
      run cat output
      assert_success
      assert_output "$VIM_MAN"

      # emacs gets added to MANPATH, and then a nested attach also adds vim
      _man=$_man "$FLOX_BIN" activate -d emacs -c \
        '$_man --path emacs > output_emacs_1 && "$FLOX_BIN" activate -d vim -c "$_man --path vim > output_vim && $_man --path emacs > output_emacs_2"'
      run cat output_emacs_1
      assert_output "$EMACS_MAN"
      run cat output_vim
      assert_output "$VIM_MAN"
      run cat output_emacs_2
      assert_output  "$EMACS_MAN"
      ;;
    *-darwin)
      # Use /usr/bin/manpath to ensure we're checking macOS behavior
      # Neither environment starts out in MANPATH
      run /usr/bin/manpath
      assert_success
      refute_output --regexp ".*$PROJECT_DIR/vim/.flox/run/$NIX_SYSTEM.vim-dev/share/man.*"
      refute_output --regexp ".*$PROJECT_DIR/emacs/.flox/run/$NIX_SYSTEM.emacs-dev/share/man.*"

      # vim gets added to MANPATH
      FLOX_SHELL=bash "$FLOX_BIN" activate -d vim -c "/usr/bin/manpath > output && echo > activate_started_fifo && echo > \"$TEARDOWN_FIFO\"" 3>&- &
      cat activate_started_fifo
      run cat output
      assert_success
      assert_output --regexp ".*$PROJECT_DIR/vim/.flox/run/$NIX_SYSTEM.vim-dev/share/man.*"
      refute_output --regexp ".*$PROJECT_DIR/emacs/.flox/run/$NIX_SYSTEM.emacs-dev/share/man.*"

      # emacs gets added to MANPATH, and then a nested attach also adds vim
      FLOX_SHELL=bash "$FLOX_BIN" activate -d emacs -c \
        "/usr/bin/manpath > output_1 && \"$FLOX_BIN\" activate -d vim -c '/usr/bin/manpath > output_2'"
      run cat output_1
      refute_output --regexp ".*$PROJECT_DIR/vim/.flox/run/$NIX_SYSTEM.vim-dev/share/man.*"
      assert_output --regexp ".*$PROJECT_DIR/emacs/.flox/run/$NIX_SYSTEM.emacs-dev/share/man.*"
      run cat output_2
      assert_output --regexp ".*$PROJECT_DIR/vim/.flox/run/$NIX_SYSTEM.vim-dev/share/man.*"
      assert_output --regexp ".*$PROJECT_DIR/emacs/.flox/run/$NIX_SYSTEM.emacs-dev/share/man.*"
      ;;
    *)
      echo "unsupported system: $NIX_SYSTEM"
      return 1
      ;;
  esac
}

# bats test_tags=activate,activate:attach
@test "attach doesn't break PATH" {
  skip_x86_64_darwin_replay
  # We don't need an environment, but we do need wait_for_activations to have a
  # PROJECT_DIR to look for
  project_setup_common

  "$FLOX_BIN" init -d vim
  _FLOX_USE_CATALOG_MOCK="$GENERATED_DATA/resolve/vim.yaml" "$FLOX_BIN" install -d vim vim

  "$FLOX_BIN" init -d emacs
  _FLOX_USE_CATALOG_MOCK="$GENERATED_DATA/resolve/emacs.yaml" "$FLOX_BIN" install -d emacs emacs

  mkfifo activate_started_fifo
  # Will get cat'ed in teardown
  TEARDOWN_FIFO="$PROJECT_DIR/teardown_activate"
  mkfifo "$TEARDOWN_FIFO"

  run command -v vim
  refute_output "$(realpath "$PROJECT_DIR")/vim/.flox/run/$NIX_SYSTEM.vim-dev/bin/vim"

  run command -v emacs
  refute_output "$(realpath "$PROJECT_DIR")/emacs/.flox/run/$NIX_SYSTEM.emacs-dev/bin/emacs"

  FLOX_SHELL=bash "$FLOX_BIN" activate -d vim -c "command -v vim > output; echo > activate_started_fifo && echo > \"$TEARDOWN_FIFO\"" 3>&- &
  cat activate_started_fifo

  run cat output
  assert_success
  assert_output "$(realpath "$PROJECT_DIR")/vim/.flox/run/$NIX_SYSTEM.vim-dev/bin/vim"

  "$FLOX_BIN" activate -d emacs -c \
    'command -v emacs > output_emacs_1; "$FLOX_BIN" activate -d vim -c "command -v vim > output_vim && command -v emacs > output_emacs_2 || true"'
  run cat output_emacs_1
  assert_success
  assert_output "$(realpath "$PROJECT_DIR")/emacs/.flox/run/$NIX_SYSTEM.emacs-dev/bin/emacs"
  run cat output_vim
  assert_success
  assert_output "$(realpath "$PROJECT_DIR")/vim/.flox/run/$NIX_SYSTEM.vim-dev/bin/vim"
  run cat output_emacs_2
  assert_success
  assert_output "$(realpath "$PROJECT_DIR")/emacs/.flox/run/$NIX_SYSTEM.emacs-dev/bin/emacs"
}

# An environment first activated under one stack of other environments and
# then attached under a different stack must not replay the first stack's
# PATH-like values: the attach context keeps its own entries and does not
# gain entries from the start context.
#
# This is the customer-reported layering bug: with shells #1 and #2 in the
# same directory, shell #1 activates first+shared and holds them open;
# shell #2 activates second+shared, and shared's attach replays absolute
# values recorded under first's stack — clobbering second's entries and
# leaking first's. CPATH probes the pure profile.d path (matching the
# original bare-environment reproducer); PATH additionally covers
# hook.on-activate additions; XDG_DATA_DIRS covers a profile.d var not
# recomputed by fix-paths at attach.
# bats test_tags=activate,activate:attach
@test "attach under a different stack doesn't leak the start context" {
  # We don't need an environment, but we do need wait_for_activations to have a
  # PROJECT_DIR to look for
  project_setup_common

  MANIFEST_CONTENTS="$(cat << "EOF"
    version = 1

    [hook]
    on-activate = """
      export PATH="$FLOX_ENV_PROJECT/tools:$PATH"
    """
EOF
  )"

  for env in shared first second; do
    "$FLOX_BIN" init -d "$env"
    mkdir -p "$env/tools"
    echo "$MANIFEST_CONTENTS" | "$FLOX_BIN" edit -d "$env" -f -
  done

  mkfifo activate_started_fifo
  # Will get cat'ed in teardown
  TEARDOWN_FIFO="$PROJECT_DIR/teardown_activate"
  mkfifo "$TEARDOWN_FIFO"

  # Start `shared` inside an activation of `first` and hold it open so a
  # later activation of `shared` attaches to this start.
  FLOX_SHELL=bash "$FLOX_BIN" activate -d first -c \
    "\"$FLOX_BIN\" activate -d shared -c 'echo > activate_started_fifo && echo > \"$TEARDOWN_FIFO\"'" 3>&- &
  cat activate_started_fifo

  # Attach `shared` inside an activation of `second`, probing the attach in
  # both command mode (rc script runs) and exec mode (no rc script).
  FLOX_SHELL=bash "$FLOX_BIN" activate -d second -c \
    '"$FLOX_BIN" activate -d shared -c "echo \$PATH > path_cmd; echo \$XDG_DATA_DIRS > xdg_cmd; echo \$CPATH > cpath_cmd"; "$FLOX_BIN" activate -d shared -- sh -c "echo \$PATH > path_exec; echo \$XDG_DATA_DIRS > xdg_exec; echo \$CPATH > cpath_exec"'

  REAL_PROJECT_DIR="$(realpath "$PROJECT_DIR")"
  for probe in path_cmd path_exec; do
    run cat "$probe"
    assert_success
    # The hook dirs of the attached env and the attach context survive.
    assert_output --regexp ".*$REAL_PROJECT_DIR/shared/tools.*"
    assert_output --regexp ".*$REAL_PROJECT_DIR/second/tools.*"
    # Both stacked envs' bin dirs are on PATH.
    assert_output --regexp ".*$REAL_PROJECT_DIR/shared/.flox/run/$NIX_SYSTEM.shared-dev/bin.*"
    assert_output --regexp ".*$REAL_PROJECT_DIR/second/.flox/run/$NIX_SYSTEM.second-dev/bin.*"
    # Nothing from the start context leaks in.
    refute_output --partial "$REAL_PROJECT_DIR/first/"
    refute_output --partial "$PROJECT_DIR/first/"
  done

  for probe in xdg_cmd xdg_exec; do
    run cat "$probe"
    assert_success
    assert_output --regexp ".*$REAL_PROJECT_DIR/shared/.flox/run/$NIX_SYSTEM.shared-dev/share.*"
    assert_output --regexp ".*$REAL_PROJECT_DIR/second/.flox/run/$NIX_SYSTEM.second-dev/share.*"
    refute_output --partial "$REAL_PROJECT_DIR/first/"
    refute_output --partial "$PROJECT_DIR/first/"
  done

  # The customer reproducer's exact probe:
  #   echo $CPATH | grep shell-2-dev/include || echo FAIL
  #   echo $CPATH | grep shell-1-dev/include && echo FAIL
  for probe in cpath_cmd cpath_exec; do
    run cat "$probe"
    assert_success
    assert_output --regexp ".*$REAL_PROJECT_DIR/shared/.flox/run/$NIX_SYSTEM.shared-dev/include.*"
    assert_output --regexp ".*$REAL_PROJECT_DIR/second/.flox/run/$NIX_SYSTEM.second-dev/include.*"
    refute_output --partial "$REAL_PROJECT_DIR/first/"
    refute_output --partial "$PROJECT_DIR/first/"
  done
}

# An assignment performed by the activation is intent, even when the start
# context coincidentally already held the assigned value: a manifest var
# `FOO = "defined"` started from a shell that happened to have
# FOO=defined must still define FOO for a shell that attaches without it.
# bats test_tags=activate,activate:attach
@test "attach applies vars that were same-value assignments at start" {
  # We don't need an environment, but we do need wait_for_activations to have a
  # PROJECT_DIR to look for
  project_setup_common

  "$FLOX_BIN" init -d proj
  MANIFEST_CONTENTS="$(cat << "EOF"
    version = 1

    [vars]
    FOO = "defined"
EOF
  )"
  echo "$MANIFEST_CONTENTS" | "$FLOX_BIN" edit -d proj -f -

  mkfifo activate_started_fifo
  # Will get cat'ed in teardown
  TEARDOWN_FIFO="$PROJECT_DIR/teardown_activate"
  mkfifo "$TEARDOWN_FIFO"

  # Shell #1: FOO is already exported with the very value the manifest
  # sets, so the activation's assignment is a same-value one. Hold the
  # start open so shell #2 attaches to it.
  export FOO=defined
  FLOX_SHELL=bash "$FLOX_BIN" activate -d proj -c \
    "echo > activate_started_fifo && echo > \"$TEARDOWN_FIFO\"" 3>&- &
  unset FOO
  cat activate_started_fifo

  # Shell #2: no FOO. Attaching must still define it. The command also
  # counts the starts registered while both activations are live: exactly
  # one start proves shell #2 attached to shell #1's start — a second
  # start would make any FOO outcome prove nothing.
  env -u FOO FLOX_SHELL=bash "$FLOX_BIN" activate -d proj -c \
    'echo "FOO=$FOO" > output; find "$("$FLOX_BIN" activation-state -d proj)" -name envtrace.log | wc -l > start_count'
  run cat start_count
  assert_success
  assert_output --regexp "^ *1\$"
  run cat output
  assert_success
  assert_output "FOO=defined"

  # Shell #3: FOO holds a *different* value. The [vars] application runs
  # under declared reset intent (BASH_ENVTRACE_RESET), so its records are
  # `reset` and the manifest value overwrites the shell's own.
  FOO=something-else FLOX_SHELL=bash "$FLOX_BIN" activate -d proj -c \
    'echo "FOO=$FOO" > output_different'
  run cat output_different
  assert_success
  assert_output "FOO=defined"
}

# The complement of the test above: a same-value assignment made by user
# hook code carries no declared intent and records `set-if-absent`. An
# attaching shell without the variable receives it; one holding a
# different value keeps its own.
# bats test_tags=activate,activate:attach
@test "attach defers to the shell's value for undeclared same-value hook assignments" {
  # We don't need an environment, but we do need wait_for_activations to have a
  # PROJECT_DIR to look for
  project_setup_common

  "$FLOX_BIN" init -d proj
  MANIFEST_CONTENTS="$(cat << "EOF"
    version = 1

    [hook]
    on-activate = """
      export HOOKVAR=hookval
    """
EOF
  )"
  echo "$MANIFEST_CONTENTS" | "$FLOX_BIN" edit -d proj -f -

  mkfifo activate_started_fifo
  # Will get cat'ed in teardown
  TEARDOWN_FIFO="$PROJECT_DIR/teardown_activate"
  mkfifo "$TEARDOWN_FIFO"

  # Shell #1: HOOKVAR already exported with the very value the hook
  # assigns, so the assignment is a same-value one without declared
  # intent. Hold the start open so later activations attach to it.
  export HOOKVAR=hookval
  FLOX_SHELL=bash "$FLOX_BIN" activate -d proj -c \
    "echo > activate_started_fifo && echo > \"$TEARDOWN_FIFO\"" 3>&- &
  unset HOOKVAR
  cat activate_started_fifo

  # Shell #2: no HOOKVAR — receives the hook's value.
  env -u HOOKVAR FLOX_SHELL=bash "$FLOX_BIN" activate -d proj -c \
    'echo "HOOKVAR=$HOOKVAR" > output_absent; find "$("$FLOX_BIN" activation-state -d proj)" -name envtrace.log | wc -l > start_count'
  run cat start_count
  assert_success
  assert_output --regexp "^ *1\$"
  run cat output_absent
  assert_success
  assert_output "HOOKVAR=hookval"

  # Shell #3: HOOKVAR holds a different value — the shell's own value
  # wins over the undeclared same-value assignment.
  HOOKVAR=mine FLOX_SHELL=bash "$FLOX_BIN" activate -d proj -c \
    'echo "HOOKVAR=$HOOKVAR" > output_mine'
  run cat output_mine
  assert_success
  assert_output "HOOKVAR=mine"
}

# A hook that grows a single value by plain text must not have that growth
# spliced onto an attaching shell's own value. The real-world case is
# TMPDIR=/tmp/ becoming /tmp/nix-shell.abc through `nix print-dev-env`: a
# nested activation's shell already holds the grown value, so splicing the
# growth again would point TMPDIR at /tmp/nix-shell.abcnix-shell.abc, which
# does not exist. A list element is spliced, but never a second time.
# bats test_tags=activate,activate:attach
@test "attach does not re-apply textual growth of a non-list value" {
  # We don't need an environment, but we do need wait_for_activations to have a
  # PROJECT_DIR to look for
  project_setup_common

  "$FLOX_BIN" init -d proj
  MANIFEST_CONTENTS="$(cat << "EOF"
    version = 1

    [hook]
    on-activate = """
      export GROWN="${GROWN}nix-shell.abc"
      export LISTED="$LISTED:/added"
    """
EOF
  )"
  echo "$MANIFEST_CONTENTS" | "$FLOX_BIN" edit -d proj -f -

  # Shell #1 starts the activation from the base values. Shell #2 activates
  # from inside it, so it attaches while its own GROWN and LISTED already
  # carry the hook's growth.
  GROWN=/base/ LISTED=/base FLOX_SHELL=bash "$FLOX_BIN" activate -d proj -c \
    "FLOX_SHELL=bash \"$FLOX_BIN\" activate -d proj -c 'echo \"GROWN=\$GROWN\"; echo \"LISTED=\$LISTED\"' > output"
  run cat output
  assert_success
  assert_line "GROWN=/base/nix-shell.abc"
  assert_line "LISTED=/base:/added"
}

# Export-attribute changes made through `declare -x`, `declare +x`, and
# function-local `local -x` funnel through different code paths in bash
# than the `export` builtin. An attaching shell must see their net
# effect: a variable exported via `declare -x` arrives with its value, a
# variable un-exported via `declare +x` does not leak, and a
# function-local export vanishes with its scope.
# bats test_tags=activate,activate:attach
@test "attach reflects export-attribute changes made via declare and local" {
  # We don't need an environment, but we do need wait_for_activations to have a
  # PROJECT_DIR to look for
  project_setup_common

  "$FLOX_BIN" init -d proj
  MANIFEST_CONTENTS="$(cat << "EOF"
    version = 1

    [hook]
    on-activate = """
      GAP_A=from-hook
      declare -x GAP_A

      export GAP_B=leaky
      declare +x GAP_B

      setup() {
        local -x GAP_C=scratch
        true   # GAP_C is genuinely exported to children spawned here
      }
      setup
    """
EOF
  )"
  echo "$MANIFEST_CONTENTS" | "$FLOX_BIN" edit -d proj -f -

  mkfifo activate_started_fifo
  # Will get cat'ed in teardown
  TEARDOWN_FIFO="$PROJECT_DIR/teardown_activate"
  mkfifo "$TEARDOWN_FIFO"

  # Shell #1 starts the activation and holds it open.
  FLOX_SHELL=bash "$FLOX_BIN" activate -d proj -c \
    "echo > activate_started_fifo && echo > \"$TEARDOWN_FIFO\"" 3>&- &
  cat activate_started_fifo

  # Shell #2 attaches; the start-count guard proves it attached rather
  # than starting anew.
  env -u GAP_A -u GAP_B -u GAP_C FLOX_SHELL=bash "$FLOX_BIN" activate -d proj -c \
    'echo "GAP_A=${GAP_A:-}" > out_a; echo "GAP_B=${GAP_B:-}" > out_b; echo "GAP_C=${GAP_C:-}" > out_c; find "$("$FLOX_BIN" activation-state -d proj)" -name envtrace.log | wc -l > start_count'
  run cat start_count
  assert_success
  assert_output --regexp "^ *1\$"
  run cat out_a
  assert_success
  assert_output "GAP_A=from-hook"
  run cat out_b
  assert_success
  assert_output "GAP_B="
  run cat out_c
  assert_success
  assert_output "GAP_C="
}

# ---------------------------------------------------------------------------- #

@test "bash: repeat activation in .bashrc doesn't break aliases" {
  # We don't need an environment, but we do need wait_for_activations to have a
  # PROJECT_DIR to look for
  project_setup_common

  "$FLOX_BIN" init -d default
  MANIFEST_CONTENTS_DEFAULT="$(cat << "EOF"
    version = 1

    [profile]
    bash = """
      echo "sourcing default profile"
      alias default_alias="echo Hello default!"
    """
EOF
  )"
  echo "$MANIFEST_CONTENTS_DEFAULT" | "$FLOX_BIN" edit -d default -f -

  "$FLOX_BIN" init -d project
  MANIFEST_CONTENTS_PROJECT="$(cat << "EOF"
    version = 1

    [profile]
    bash = """
      echo "sourcing project profile"
      alias project_alias="echo Hello project!"
    """
EOF
  )"
  echo "$MANIFEST_CONTENTS_PROJECT" | "$FLOX_BIN" edit -d project -f -

  echo "eval \"\$(\"$FLOX_BIN\" activate -d '$PROJECT_DIR/default')\"" >"$HOME/.bashrc.extra"
  # It would be better use bash -i to source .bashrc,
  # but that causes the tests to background because bash -i tries to open
  # /dev/tty.
  # Instead `eval "$(flox activate -d default)"` manually to simulate sourcing .bashrc
  run bash <(cat <<'EOF'
    set -euo pipefail
    _expect="$(command -v expect)"
    eval "$("$FLOX_BIN" activate -d default)"
    echo "$_FLOX_ACTIVE_ENVIRONMENTS"
    # We can't double check the alias has been loaded because bash isn't
    # interactive and discards it
    FLOX_SHELL="bash" $_expect "$TESTS_DIR/activate/activate-command.exp" "$PROJECT_DIR/project" "type project_alias && type default_alias"
EOF
)
  assert_success
  assert_output --partial "project_alias is aliased to \`echo Hello project!'"
  assert_output --partial "default_alias is aliased to \`echo Hello default!'"
}

@test "bash: repeat activation in .bashrc creates correct PATH ordering" {
  # We don't need an environment, but we do need wait_for_activations to have a
  # PROJECT_DIR to look for
  project_setup_common

  "$FLOX_BIN" init -d default
  MANIFEST_CONTENTS_DEFAULT="$(cat << "EOF"
    version = 1
EOF
  )"
  echo "$MANIFEST_CONTENTS_DEFAULT" | "$FLOX_BIN" edit -d default -f -

  "$FLOX_BIN" init -d project
  MANIFEST_CONTENTS_PROJECT="$(cat << "EOF"
    version = 1
EOF
  )"
  echo "$MANIFEST_CONTENTS_PROJECT" | "$FLOX_BIN" edit -d project -f -

  echo "eval \"\$(\"$FLOX_BIN\" activate -d '$PROJECT_DIR/default')\"" >"$HOME/.bashrc.extra"
  # It would be better use bash -i to source .bashrc,
  # but that causes the tests to background because bash -i tries to open
  # /dev/tty.
  # Instead `eval "$(flox activate -d default)"` manually to simulate sourcing
  # .bashrc
  run bash <(cat <<'EOF'
    set -euo pipefail
    _expect="$(command -v expect)"
    eval "$("$FLOX_BIN" activate -d default)"
    if ! [[ "$PATH" =~ $PROJECT_DIR/default/.flox/run/.*.default-dev/bin ]]; then # to double check we activated the default environment
      echo "default not in PATH: $PATH"
      exit 1
    fi
    FLOX_SHELL="bash" $_expect "$TESTS_DIR/activate/activate-command.exp" "$PROJECT_DIR/project" 'echo "$PATH"'
EOF
)
  assert_success
  assert_output --regexp "project/.flox/run/.*.project-dev/bin.*default/.flox/run/.*.default-dev/bin"
}

@test "tcsh: repeat activation in .tcshrc doesn't break aliases" {
  # We don't need an environment, but we do need wait_for_activations to have a
  # PROJECT_DIR to look for
  project_setup_common

  "$FLOX_BIN" init -d default
  MANIFEST_CONTENTS_DEFAULT="$(cat << "EOF"
    version = 1

    [profile]
    tcsh = """
      alias default_alias echo "Hello default!";
    """
EOF
  )"
  echo "$MANIFEST_CONTENTS_DEFAULT" | "$FLOX_BIN" edit -d default -f -

  "$FLOX_BIN" init -d project
  MANIFEST_CONTENTS_PROJECT="$(cat << "EOF"
    version = 1

    [profile]
    tcsh = """
      alias project_alias echo "Hello project!";
    """
EOF
  )"
  echo "$MANIFEST_CONTENTS_PROJECT" | "$FLOX_BIN" edit -d project -f -

  echo "eval \"\`'$FLOX_BIN' activate -d '$PROJECT_DIR/default'\`\"" >> "$HOME/.tcshrc.extra"

  # It would be better use tcsh -i to source .tcshrc,
  # but that causes the tests to background because tcsh -i tries to open
  # /dev/tty.
  # Instead `flox activate -d default` manually to simulate sourcing
  # .tcshrc

  export TCSH="$(which tcsh)"
  export EXPECT="$(which expect)"
  run tcsh <(cat <<'EOF'
    set alias_exists="`alias default_alias`"
    if ("$alias_exists" == "") then
      echo "default_alias not found"
      exit 1
    else
    endif
    setenv FLOX_SHELL "$TCSH"
    setenv NO_COLOR 1
    "$EXPECT" "$TESTS_DIR/activate/activate-command.exp" "$PROJECT_DIR/project" "which project_alias && which default_alias"
EOF
)
  assert_success
  assert_output --partial "project_alias: 	 aliased to echo Hello project!"
  assert_output --partial "default_alias: 	 aliased to echo Hello default!"
}

@test "tcsh: repeat activation in .tcshrc creates correct PATH ordering" {
  # We don't need an environment, but we do need wait_for_activations to have a
  # PROJECT_DIR to look for
  project_setup_common

  "$FLOX_BIN" init -d default
  MANIFEST_CONTENTS_DEFAULT="$(cat << "EOF"
    version = 1
EOF
  )"
  echo "$MANIFEST_CONTENTS_DEFAULT" | "$FLOX_BIN" edit -d default -f -

  "$FLOX_BIN" init -d project
  MANIFEST_CONTENTS_PROJECT="$(cat << "EOF"
    version = 1
EOF
  )"
  echo "$MANIFEST_CONTENTS_PROJECT" | "$FLOX_BIN" edit -d project -f -

  # It would be better use bash -i to source .bashrc,
  # but that causes the tests to background because bash -i tries to open
  # /dev/tty.
  # Instead `eval "$(flox activate -d default)"` manually to simulate sourcing
  # .bashrc

  echo "eval \"\`$FLOX_BIN activate -d '$PROJECT_DIR/default'\`\"" > "$HOME/.tcshrc.extra"


  export TCSH="$(which tcsh)"
  export EXPECT="$(which expect)"
  run tcsh  <(cat <<'EOF'
    setenv FLOX_SHELL "$TCSH"
    setenv NO_COLOR 1
    "$EXPECT" "$TESTS_DIR/activate/activate-command.exp" "$PROJECT_DIR/project" 'echo "$PATH"'
EOF
)
  assert_success
  assert_output --regexp "$PROJECT_DIR/project/.flox/run/.*.project-dev/bin.*$PROJECT_DIR/default/.flox/run/.*.default-dev/bin"
}

@test "fish: repeat activation in config.fish doesn't break aliases" {
  # We don't need an environment, but we do need wait_for_activations to have a
  # PROJECT_DIR to look for
  project_setup_common

  "$FLOX_BIN" init -d default
  MANIFEST_CONTENTS_DEFAULT="$(cat << "EOF"
    version = 1

    [profile]
    fish = """
      alias default_alias="echo Hello default!"
    """
EOF
  )"
  echo "$MANIFEST_CONTENTS_DEFAULT" | "$FLOX_BIN" edit -d default -f -

  "$FLOX_BIN" init -d project
  MANIFEST_CONTENTS_PROJECT="$(cat << "EOF"
    version = 1

    [profile]
    fish = """
      alias project_alias="echo Hello project!"
    """
EOF
  )"
  echo "$MANIFEST_CONTENTS_PROJECT" | "$FLOX_BIN" edit -d project -f -

  echo "eval \"\$(\"$FLOX_BIN\" activate -d '$PROJECT_DIR/default')\"" > "$HOME/.config/fish/config.fish.extra"
  # config.fish rewrites PATH from flox-cli-tests
  FISH="$(which fish)"
  EXPECT="$(which expect)"
  run fish <(cat <<EOF
    if ! type default_alias 2&> /dev/null;
      echo "default_alias not found"
      exit 1
    end
    FLOX_SHELL="$FISH" "$EXPECT" "$TESTS_DIR/activate/activate-command.exp" "$PROJECT_DIR/project" "type project_alias && type default_alias"
EOF
)
  assert_success
  assert_output --partial "project_alias is a function"
  assert_output --partial "default_alias is a function with definition"
}

@test "fish: repeat activation in config.fish creates correct PATH ordering" {
  # We don't need an environment, but we do need wait_for_activations to have a
  # PROJECT_DIR to look for
  project_setup_common

  "$FLOX_BIN" init -d default
  MANIFEST_CONTENTS_DEFAULT="$(cat << "EOF"
    version = 1
EOF
  )"
  echo "$MANIFEST_CONTENTS_DEFAULT" | "$FLOX_BIN" edit -d default -f -

  "$FLOX_BIN" init -d project
  MANIFEST_CONTENTS_PROJECT="$(cat << "EOF"
    version = 1
EOF
  )"
  echo "$MANIFEST_CONTENTS_PROJECT" | "$FLOX_BIN" edit -d project -f -

  echo "eval \"\$(\"$FLOX_BIN\" activate -d '$PROJECT_DIR/default')\"" > "$HOME/.config/fish/config.fish.extra"
  # config.fish rewrites PATH from flox-cli-tests
  FISH="$(which fish)"
  EXPECT="$(which expect)"
  run fish <(cat <<EOF
    if not string match -r -- '$PROJECT_DIR/default/.flox/run/.*\.default\-dev/bin' "\$PATH"
      echo "default not in PATH: \$PATH"
      exit 1
    end
    FLOX_SHELL="$FISH" "$EXPECT" "$TESTS_DIR/activate/activate-command.exp" "$PROJECT_DIR/project" 'echo "\$PATH"'
EOF
)
  assert_success
  assert_output --regexp "$PROJECT_DIR/project/.flox/run/.*.project-dev/bin.*$PROJECT_DIR/default/.flox/run/.*.default-dev/bin"
}

zsh_repeat_activation_aliases() {
  init_files=("$@")

  "$FLOX_BIN" init -d default
  MANIFEST_CONTENTS_DEFAULT="$(cat << "EOF"
    version = 1

    [profile]
    zsh = """
      alias default_alias="echo Hello default!"
    """
EOF
  )"
  echo "$MANIFEST_CONTENTS_DEFAULT" | "$FLOX_BIN" edit -d default -f -

  "$FLOX_BIN" init -d project
  MANIFEST_CONTENTS_PROJECT="$(cat << "EOF"
    version = 1

    [profile]
    zsh = """
      alias project_alias="echo Hello project!"
    """
EOF
  )"
  echo "$MANIFEST_CONTENTS_PROJECT" | "$FLOX_BIN" edit -d project -f -

  for init_file in "${init_files[@]}"; do
    echo "eval \"\$(\"$FLOX_BIN\" activate -d '$PROJECT_DIR/default')\"" >> "$HOME/.$init_file.extra"
  done
  ZSH="$(which zsh)"
  EXPECT="$(which expect)"
  run zsh -i <(cat <<EOF
    set -euo pipefail
    if ! type default_alias > /dev/null; then
      echo "default_alias not found"
      exit 1
    fi
    FLOX_SHELL="$ZSH" "$EXPECT" "$TESTS_DIR/activate/activate-command.exp" "$PROJECT_DIR/project" "type project_alias && type default_alias"
EOF
)
  assert_success
  assert_output --partial "project_alias is an alias for echo Hello project!"
  assert_output --partial "default_alias is an alias for echo Hello default!"
}

@test "zsh: repeat activation in .zshrc doesn't break aliases" {
  # We don't need an environment, but we do need wait_for_activations to have a
  # PROJECT_DIR to look for
  project_setup_common

  zsh_repeat_activation_aliases zshrc
}

@test "zsh: repeat activation in .zshenv doesn't break aliases" {
  # We don't need an environment, but we do need wait_for_activations to have a
  # PROJECT_DIR to look for
  project_setup_common

  zsh_repeat_activation_aliases zshenv
}

@test "zsh: repeat activation in .zshenv and .zshrc doesn't break aliases" {
  # We don't need an environment, but we do need wait_for_activations to have a
  # PROJECT_DIR to look for
  project_setup_common

  zsh_repeat_activation_aliases zshenv zshrc
}

zsh_repeat_activation_PATH() {
  init_files=("$@")

  "$FLOX_BIN" init -d default
  MANIFEST_CONTENTS_DEFAULT="$(cat << "EOF"
    version = 1
EOF
  )"
  echo "$MANIFEST_CONTENTS_DEFAULT" | "$FLOX_BIN" edit -d default -f -

  "$FLOX_BIN" init -d project
  MANIFEST_CONTENTS_PROJECT="$(cat << "EOF"
    version = 1
EOF
  )"
  echo "$MANIFEST_CONTENTS_PROJECT" | "$FLOX_BIN" edit -d project -f -

  for init_file in "${init_files[@]}"; do
    echo "eval \"\$(\"$FLOX_BIN\" activate -d '$PROJECT_DIR/default')\"" >> "$HOME/$init_file"
  done
  ZSH="$(which zsh)"
  EXPECT="$(which expect)"
  run zsh -i <(cat <<EOF
    set -euo pipefail
    if ! [[ "\$PATH" =~ $PROJECT_DIR/default/.flox/run/.*.default-dev/bin ]]; then # to double check we activated the default environment
      echo "default not in PATH: \$PATH"
      exit 1
    fi
    FLOX_SHELL="$ZSH" "$EXPECT" "$TESTS_DIR/activate/activate-command.exp" "$PROJECT_DIR/project" 'echo "\$PATH"'
EOF
)
  assert_success
  assert_output --regexp "$PROJECT_DIR/project/.flox/run/.*.project-dev/bin.*$PROJECT_DIR/default/.flox/run/.*.default-dev/bin"
}

@test "zsh: repeat activation in .zshrc creates correct PATH ordering" {
  # We don't need an environment, but we do need wait_for_activations to have a
  # PROJECT_DIR to look for
  project_setup_common

  zsh_repeat_activation_PATH .zshrc.extra
}

@test "zsh: repeat activation in .zshenv creates correct PATH ordering" {
  # We don't need an environment, but we do need wait_for_activations to have a
  # PROJECT_DIR to look for
  project_setup_common

  # For this test, we don't want .zshrc setting BADPATH since it runs after
  # .zshenv
  rm "$HOME/.zshrc"

  zsh_repeat_activation_PATH .zshenv.extra
}

@test "zsh: repeat activation in .zshenv and .zshrc creates correct PATH ordering" {
  # We don't need an environment, but we do need wait_for_activations to have a
  # PROJECT_DIR to look for
  project_setup_common

  # For this test, we don't want .zshrc setting BADPATH since it runs after
  # .zshenv, and the activation in .zshrc is profile only so it wouldn't fix
  # PATH
  rm "$HOME/.zshrc"

  zsh_repeat_activation_PATH .zshenv.extra .zshrc
}

# This test ensures forwards-compatible changes to state in:
#
# 1. the structure of `activations.json`
# 2. arguments and environment variables used in activation scripts
attach_previous_release() {

  shell="${1?}"
  mode="${2?}"

  # Set to "true" in the PR that bumps activations.json schema version (e.g.
  # Version<3> -> Version<4>), so the previous-release tests assert the
  # incompatible-version error instead of a successful attach.
  #
  # Flip back to "false" as soon as the release process pushes the vX.Y.Z tag.
  # FLOX_LATEST_VERSION is ./VERSION, so from the moment that tag resolves these
  # tests build *this* release as the "previous" one; both sides then write the
  # same schema and attach succeeds. Until the tag is pushed they skip as
  # "likely a release commit", so a green release PR is not evidence that this
  # is set correctly.
  #
  # The tag for this release is pushed, so FLOX_LATEST_VERSION writes Version<4>
  # like this build and attach succeeds.
  incrementing_version_this_release="false"

  # Set to "true" whenever the buildenv format changes and FLOX_LATEST_VERSION
  # still points to a release that uses the old format.  Flip back to "false"
  # on the same tag-push trigger as incrementing_version_this_release above,
  # once FLOX_LATEST_VERSION is a release that already uses the new format
  # (so both sides use the same GC root symlink paths and attachment succeeds).
  buildenv_format_changed_this_release="false"
  if [ "$buildenv_format_changed_this_release" = "true" ]; then
    skip "buildenv output format changed in this release; cross-version attach requires matching GC root symlink paths (set buildenv_format_changed_this_release=false once FLOX_LATEST_VERSION uses the new format)"
  fi

  echo "$HOOK_ONLY_ONCE" | "$FLOX_BIN" edit -f -

  shell_path="$(which "$shell")"
  export _FLOX_SHELL_FORCE="$shell_path"

  case "$shell" in
    bash)
      rc_file=".bashrc";;
    fish)
      rc_file="config.fish";;
    tcsh)
      rc_file=".tcshrc";;
    zsh)
      rc_file=".zshenv";;
    *)
      echo "Unsupported shell: $shell"
      exit 1
      ;;
  esac

  output_from_rc_files="Sourcing ${rc_file}
Setting PATH from ${rc_file}"

  mkfifo activate_started_fifo
  # Will get cat'ed in teardown
  TEARDOWN_FIFO="$PROJECT_DIR/teardown_activate"
  mkfifo "$TEARDOWN_FIFO"

  # Pre-fetch, separately from the activation timeout below.
  # Skip the test if we're running a release
  # Right after the tag is pushed, the release may not be in the binary cache
  # yet, and building it from source can outlast the CI job. Fail fast with a
  # clear message instead; a rerun passes once the release is cached.
  prefetch_status=0
  OUTPUT=$(timeout 300 nix build \
    --extra-experimental-features 'nix-command flakes' \
    "github:flox/flox/v${FLOX_LATEST_VERSION}" 2>&1) || prefetch_status=$?
  if [ "$prefetch_status" -ne 0 ]; then
    if [[ "$OUTPUT" == *"No commit found for SHA: v${FLOX_LATEST_VERSION}"* ]]; then
      skip "skipping compatibility check for what is likely a release commit"
    elif [ "$prefetch_status" -eq 124 ]; then
      echo "v${FLOX_LATEST_VERSION} did not build within 300s; it is likely not in the binary cache yet. Rerun once it is."
      exit 1
    else
      echo "$OUTPUT"
      exit 1
    fi
  fi


  # Start an activation with the previously released version.
  # Our tcsh quoting appears to be broken so don't quote $TEARDOWN_FIFO
  # Use setsid so that wait_for_background_activation can kill the process group
  # TODO: Remove unsetting of mocks when `$FLOX_LATEST_VERSION` is using YAML
  #       instead of JSON mock files.
  env -u _FLOX_USE_CATALOG_MOCK -u FLOX_INTERPRETER -u FLOX_ACTIVATIONS_BIN \
    setsid ./result/bin/flox activate -c \
    "echo > activate_started_fifo && echo > $TEARDOWN_FIFO" > output 2>&1 3>&- &
  timeout 15s tail -f output 3>&- &

  # Longer timeout to allow for `nix run` locking.
  background_pid="$!"
  if ! wait_for_background_activation "$background_pid" 15s; then
    # If the previous release failed to build the environment (e.g. because the
    # buildenv output format changed), skip rather than fail.
    if grep -q "Failed to build environment" output 2>/dev/null; then
      skip "Previous release cannot build environment with current buildenv format"
    fi
    exit 1
  fi
  run cat output
  # This the only place we use `--partial` because we only want to know that the
  # initial activation started.
  assert_output --partial - << EOF
sourcing hook.on-activate for first time
${output_from_rc_files}
EOF

  # All modes unset RUST_BACKTRACE so we don't get the backtrace
  error_text="$(cat << EOF
✘ ERROR: This environment has already been activated with an incompatible version of 'flox'.

Exit all activations of the environment and try again.
EOF
)"

  # Attach to the activation with the current version. All assertions are on
  # complete output (no partial) so that we can detect errors.
  case "$mode" in
    interactive)
      if [ "$incrementing_version_this_release" == true ]; then
        expected_message="$(cat << EOF
spawn ${FLOX_BIN} activate --dir ${PROJECT_DIR}
${error_text}
EOF
)"
        unset RUST_BACKTRACE
      else
        expected_message="$(cat << EOF
spawn ${FLOX_BIN} activate --dir ${PROJECT_DIR}
✔ Attached to existing activation of environment '${PROJECT_NAME}'
To stop using this environment, run 'flox deactivate'

${output_from_rc_files}
flox [${PROJECT_NAME}] myprompt> true && exit
exit
EOF
)"
      fi
      run expect "$TESTS_DIR/activate/attach.exp" "$PROJECT_DIR" true
      if [ "$incrementing_version_this_release" == true ]; then
        assert_failure
      else
        assert_success
      fi

      # This is only output on failure and helps debugging non-printable characters.
      echo "=== BEGIN DEBUG OUTPUT ==="
      cat -ev expect.log
      echo "=== END   DEBUG OUTPUT ==="

      if [ "$incrementing_version_this_release" == true ]; then
        run bash -c "sed 's/PIDs of the running activations:.*//' expect.log | tr -d '\r'"
      else
        run tr -d '\r' < expect.log
      fi

      assert_output "$expected_message"
      ;;
    command)
      if [ "$incrementing_version_this_release" == true ]; then
        unset RUST_BACKTRACE
        run env -u RUST_BACKTRACE "$FLOX_BIN" activate -c true
        assert_failure
        # Remove the PIDs line that appears after the error message
        filtered_output="$(echo "$output" | sed '/PIDs of the running activations:/d')"
        run echo "$filtered_output"
        assert_output "$error_text"
      else
        run "$FLOX_BIN" activate -c true
        assert_success
        assert_output "$output_from_rc_files"
      fi
      ;;
    in-place)
      if [ "$shell" == "tcsh" ]; then
        eval_command='eval "`$FLOX_BIN activate`" && true'
      elif [ "$shell" == "fish" ]; then
        eval_command='set to_eval ("$FLOX_BIN" activate) && eval "$to_eval" && true'
      else
        # Use to_eval to propagate return code for POSIX-like shells
        eval_command='to_eval="$("$FLOX_BIN" activate)" && eval "$to_eval" && true'
      fi
      if [ "$incrementing_version_this_release" == true ]; then
        run env -u RUST_BACKTRACE "$shell_path" -c "$eval_command"
        assert_failure
        filtered_output="$(echo "$output" | sed '/PIDs of the running activations:/d')"
        run echo "$filtered_output"
        # Bash doesn't run RC files with -c
        if [ "$shell" == "bash" ]; then
          assert_output "$error_text"
        else
          assert_output --partial - << EOF
${output_from_rc_files}
${error_text}
EOF
        fi
      else
        run "$shell_path" -c "$eval_command"
        assert_success
        # Bash doesn't run RC files with -c
        if [ "$shell" != "bash" ]; then
          assert_output "$output_from_rc_files"
        fi
      fi
      ;;
    *)
      echo "Unsupported mode: $mode"
      exit 1
      ;;
  esac
}

# bats test_tags=activate,activate:attach,activate:attach:previous-release
@test "interactive: bash attaches to an activation from the previous release" {
  project_setup
  attach_previous_release bash interactive
}

# bats test_tags=activate,activate:attach,activate:attach:previous-release
@test "interactive: tcsh attaches to an activation from the previous release" {
  project_setup
  attach_previous_release tcsh interactive
}

# We don't test the following because preventing control characters in the
# output from expect is too hard.
#
# attach_previous_release fish interactive
# attach_previous_release zsh interactive

# bats test_tags=activate,activate:attach,activate:attach:previous-release
@test "command-mode: bash attaches to an activation from the previous release" {
  project_setup
  attach_previous_release bash command
}

# bats test_tags=activate,activate:attach,activate:attach:previous-release
@test "command-mode: fish attaches to an activation from the previous release" {
  project_setup
  attach_previous_release fish command
}

# bats test_tags=activate,activate:attach,activate:attach:previous-release
@test "command-mode: tcsh attaches to an activation from the previous release" {
  project_setup
  attach_previous_release tcsh command
}

# bats test_tags=activate,activate:attach,activate:attach:previous-release
@test "command-mode: zsh attaches to an activation from the previous release" {
  project_setup
  attach_previous_release zsh command
}

# bats test_tags=activate,activate:attach,activate:attach:previous-release
@test "in-place: bash attaches to an activation from the previous release" {
  project_setup
  attach_previous_release bash in-place
}

# bats test_tags=activate,activate:attach,activate:attach:previous-release
@test "in-place: fish attaches to an activation from the previous release" {
  project_setup
  attach_previous_release fish in-place
}

# bats test_tags=activate,activate:attach,activate:attach:previous-release
@test "in-place: tcsh attaches to an activation from the previous release" {
  project_setup
  attach_previous_release tcsh in-place
}

# bats test_tags=activate,activate:attach,activate:attach:previous-release
@test "in-place: zsh attaches to an activation from the previous release" {
  project_setup
  attach_previous_release zsh in-place
}

# ---------------------------------------------------------------------------- #

# Set up nested environments used for testing nested activations below.
nested_environment_setup() {
  project_setup
  OUTER_MANIFEST_CONTENTS="$(cat << "EOF"
    version = 1
    [profile]
    common = """
      echo "$_FLOX_SHELL_FORCE"": common hook running from outer"
    """
    bash = """
      echo "bash: sourcing outer profile"
      alias outer="echo bash: the outer alias is defined"
      alias current="echo bash: the current alias is outer"
    """
    fish = """
      echo "fish: sourcing outer profile"
      alias outer="echo fish: the outer alias is defined"
      alias current="echo fish: the current alias is outer"
    """
    tcsh = """
      echo "tcsh: sourcing outer profile"
      alias outer 'echo tcsh: the outer alias is defined'
      alias current 'echo tcsh: the current alias is outer'
    """
    zsh = """
      echo "zsh: sourcing outer profile"
      alias outer="echo zsh: the outer alias is defined"
      alias current="echo zsh: the current alias is outer"
    """
EOF
  )"
  "$FLOX_BIN" init -d outer
  echo "$OUTER_MANIFEST_CONTENTS" | "$FLOX_BIN" edit -d outer -f -

  INNER_MANIFEST_CONTENTS="$(cat << "EOF"
    version = 1
    [profile]
    common = """
      echo "$_FLOX_SHELL_FORCE"": common hook running from inner"
    """
    bash = """
      echo "bash: sourcing inner profile"
      alias inner="echo bash: the inner alias is defined"
      alias current="echo bash: the current alias is inner"
    """
    fish = """
      echo "fish: sourcing inner profile"
      alias inner="echo fish: the inner alias is defined"
      alias current="echo fish: the current alias is inner"
    """
    tcsh = """
      echo "tcsh: sourcing inner profile"
      alias inner 'echo tcsh: the inner alias is defined'
      alias current 'echo tcsh: the current alias is inner'
    """
    zsh = """
      echo "zsh: sourcing inner profile"
      alias inner="echo zsh: the inner alias is defined"
      alias current="echo zsh: the current alias is inner"
    """
EOF
  )"
  "$FLOX_BIN" init -d inner
  echo "$INNER_MANIFEST_CONTENTS" | "$FLOX_BIN" edit -d inner -f -
}

# bats test_tags=activate,activate:profile,activate:profile:interactive,activate:profile:interactive:bash
@test "profile scripts run for all environments in nested bash interactive activation" {
  nested_environment_setup
  # Use _FLOX_SHELL_FORCE in preference to FLOX_SHELL because the activate
  # script explicitly undefines FLOX_SHELL in the activated environment.
  _FLOX_SHELL_FORCE="$(command -v bash)" NO_COLOR=1 run -0 \
    expect "$TESTS_DIR/activate/nested-activate.exp" \
    "$PROJECT_DIR/outer" "yes" "$FLOX_BIN activate --dir $PROJECT_DIR/inner"
  assert_success
  assert_output --partial "bash: common hook running from outer"
  assert_output --partial "bash: sourcing outer profile"
  assert_output --partial "bash: common hook running from inner"
  assert_output --partial "bash: sourcing inner profile"
  assert_output --partial "bash: the inner alias is defined"
  assert_output --partial "bash: the outer alias is defined"
  assert_output --partial "bash: the current alias is inner"
}

# bats test_tags=activate,activate:profile,activate:profile:interactive,activate:profile:interactive:fish
@test "profile scripts run for all environments in nested fish interactive activation" {
  nested_environment_setup
  _FLOX_SHELL_FORCE="$(command -v fish)" NO_COLOR=1 run -0 \
    expect "$TESTS_DIR/activate/nested-activate.exp" \
    "$PROJECT_DIR/outer" "no" "$FLOX_BIN activate --dir $PROJECT_DIR/inner"
  assert_success
  assert_output --partial "fish: common hook running from outer"
  assert_output --partial "fish: sourcing outer profile"
  assert_output --partial "fish: common hook running from inner"
  assert_output --partial "fish: sourcing inner profile"
  assert_output --partial "fish: the inner alias is defined"
  assert_output --partial "fish: the outer alias is defined"
  assert_output --partial "fish: the current alias is inner"
}

# bats test_tags=activate,activate:profile,activate:profile:interactive,activate:profile:interactive:tcsh
@test "profile scripts run for all environments in nested tcsh interactive activation" {
  nested_environment_setup
  _FLOX_SHELL_FORCE="$(command -v tcsh)" NO_COLOR=1 run -0 \
    expect "$TESTS_DIR/activate/nested-activate.exp" \
    "$PROJECT_DIR/outer" "yes" "$FLOX_BIN activate --dir $PROJECT_DIR/inner"
  assert_success
  assert_output --partial "tcsh: common hook running from outer"
  assert_output --partial "tcsh: sourcing outer profile"
  assert_output --partial "tcsh: common hook running from inner"
  assert_output --partial "tcsh: sourcing inner profile"
  assert_output --partial "tcsh: the inner alias is defined"
  assert_output --partial "tcsh: the outer alias is defined"
  assert_output --partial "tcsh: the current alias is inner"
}

# bats test_tags=activate,activate:profile,activate:profile:interactive,activate:profile:interactive:zsh
@test "profile scripts run for all environments in nested zsh interactive activation" {
  nested_environment_setup
  _FLOX_SHELL_FORCE="$(command -v zsh)" NO_COLOR=1 run -0 \
    expect "$TESTS_DIR/activate/nested-activate.exp" \
    "$PROJECT_DIR/outer" "yes" "$FLOX_BIN activate --dir $PROJECT_DIR/inner"
  assert_success
  assert_output --partial "zsh: common hook running from outer"
  assert_output --partial "zsh: sourcing outer profile"
  assert_output --partial "zsh: common hook running from inner"
  assert_output --partial "zsh: sourcing inner profile"
  assert_output --partial "zsh: the inner alias is defined"
  assert_output --partial "zsh: the outer alias is defined"
  assert_output --partial "zsh: the current alias is inner"
}

# Command mode: aliases only supported in interactive shells so we instead
# only look for echo statements made within the profile hooks.

# bats test_tags=activate,activate:profile,activate:profile:command,activate:profile:command:bash
@test "profile scripts run for all environments in nested bash command activation" {
  nested_environment_setup
  _FLOX_SHELL_FORCE="$(command -v bash)" NO_COLOR=1 run -0 \
     "$FLOX_BIN" activate --dir "$PROJECT_DIR/outer" -c \
     '"$FLOX_BIN" activate --dir "$PROJECT_DIR/inner" -c :'
  assert_success
  assert_output --partial "bash: common hook running from outer"
  assert_output --partial "bash: sourcing outer profile"
  assert_output --partial "bash: common hook running from inner"
  assert_output --partial "bash: sourcing inner profile"
}

# bats test_tags=activate,activate:profile,activate:profile:command,activate:profile:command:fish
@test "profile scripts run for all environments in nested fish command activation" {
  nested_environment_setup
  _FLOX_SHELL_FORCE="$(command -v fish)" NO_COLOR=1 run -0 \
     "$FLOX_BIN" activate --dir "$PROJECT_DIR/outer" -c \
     '"$FLOX_BIN" activate --dir "$PROJECT_DIR/inner" -c :'
  assert_success
  assert_output --partial "fish: common hook running from outer"
  assert_output --partial "fish: sourcing outer profile"
  assert_output --partial "fish: common hook running from inner"
  assert_output --partial "fish: sourcing inner profile"
}

# bats test_tags=activate,activate:profile,activate:profile:command,activate:profile:command:tcsh
@test "profile scripts run for all environments in nested tcsh command activation" {
  nested_environment_setup
  _FLOX_SHELL_FORCE="$(command -v tcsh)" NO_COLOR=1 run -0 \
     "$FLOX_BIN" activate --dir "$PROJECT_DIR/outer" -c \
     '"$FLOX_BIN" activate --dir "$PROJECT_DIR/inner" -c :'
  assert_success
  assert_output --partial "tcsh: common hook running from outer"
  assert_output --partial "tcsh: sourcing outer profile"
  assert_output --partial "tcsh: common hook running from inner"
  assert_output --partial "tcsh: sourcing inner profile"
}

# bats test_tags=activate,activate:profile,activate:profile:command,activate:profile:command:zsh
@test "profile scripts run for all environments in nested zsh command activation" {
  nested_environment_setup
  _FLOX_SHELL_FORCE="$(command -v zsh)" NO_COLOR=1 run -0 \
     "$FLOX_BIN" activate --dir "$PROJECT_DIR/outer" -c \
     '"$FLOX_BIN" activate --dir "$PROJECT_DIR/inner" -c :'
  assert_success
  assert_output --partial "zsh: common hook running from outer"
  assert_output --partial "zsh: sourcing outer profile"
  assert_output --partial "zsh: common hook running from inner"
  assert_output --partial "zsh: sourcing inner profile"
}

# bats test_tags=activate,activate:profile,activate:profile:inplace,activate:profile:inplace:bash
@test "profile scripts run for all environments in nested bash in-place activation" {
  nested_environment_setup
  _FLOX_SHELL_FORCE="$(command -v bash)" NO_COLOR=1 run -0 \
    expect "$TESTS_DIR/activate/nested-activate.exp" \
    "$PROJECT_DIR/outer" "yes" "eval \"\$($FLOX_BIN activate --dir $PROJECT_DIR/inner)\""
  assert_success
  assert_output --partial "bash: common hook running from outer"
  assert_output --partial "bash: sourcing outer profile"
  assert_output --partial "bash: common hook running from inner"
  assert_output --partial "bash: sourcing inner profile"
  assert_output --partial "bash: the inner alias is defined"
  assert_output --partial "bash: the outer alias is defined"
  assert_output --partial "bash: the current alias is inner"
}

# bats test_tags=activate,activate:profile,activate:profile:inplace,activate:profile:inplace:fish
@test "profile scripts run for all environments in nested fish in-place activation" {
  nested_environment_setup
  _FLOX_SHELL_FORCE="$(command -v fish)" NO_COLOR=1 run -0 \
    expect "$TESTS_DIR/activate/nested-activate.exp" \
    "$PROJECT_DIR/outer" "no" "eval \"\$($FLOX_BIN activate --dir $PROJECT_DIR/inner)\""
  assert_success
  assert_output --partial "fish: common hook running from outer"
  assert_output --partial "fish: sourcing outer profile"
  assert_output --partial "fish: common hook running from inner"
  assert_output --partial "fish: sourcing inner profile"
  assert_output --partial "fish: the inner alias is defined"
  assert_output --partial "fish: the outer alias is defined"
  assert_output --partial "fish: the current alias is inner"
}

# bats test_tags=activate,activate:profile,activate:profile:inplace,activate:profile:inplace:tcsh
@test "profile scripts run for all environments in nested tcsh in-place activation" {
  nested_environment_setup
  _FLOX_SHELL_FORCE="$(command -v tcsh)" NO_COLOR=1 run -0 \
    expect "$TESTS_DIR/activate/nested-activate.exp" \
    "$PROJECT_DIR/outer" "yes" "eval \"\`$FLOX_BIN activate --dir $PROJECT_DIR/inner\`\""
  assert_success
  assert_output --partial "tcsh: common hook running from outer"
  assert_output --partial "tcsh: sourcing outer profile"
  assert_output --partial "tcsh: common hook running from inner"
  assert_output --partial "tcsh: sourcing inner profile"
  assert_output --partial "tcsh: the inner alias is defined"
  assert_output --partial "tcsh: the outer alias is defined"
  assert_output --partial "tcsh: the current alias is inner"
}

# bats test_tags=activate,activate:profile,activate:profile:inplace,activate:profile:inplace:zsh
@test "profile scripts run for all environments in nested zsh in-place activation" {
  nested_environment_setup
  _FLOX_SHELL_FORCE="$(command -v zsh)" NO_COLOR=1 run -0 \
    expect "$TESTS_DIR/activate/nested-activate.exp" \
    "$PROJECT_DIR/outer" "yes" "eval \"\$($FLOX_BIN activate --dir $PROJECT_DIR/inner)\""
  assert_success
  assert_output --partial "zsh: common hook running from outer"
  assert_output --partial "zsh: sourcing outer profile"
  assert_output --partial "zsh: common hook running from inner"
  assert_output --partial "zsh: sourcing inner profile"
  assert_output --partial "zsh: the inner alias is defined"
  assert_output --partial "zsh: the outer alias is defined"
  assert_output --partial "zsh: the current alias is inner"
}

in_place_doesnt_override_user_initiated() {
  shell="${1?}"
  shell_path="$(which "$shell")"
  export _FLOX_SHELL_FORCE="$shell_path"

  PROJECT_DIR_CANONICAL="$(realpath "$PROJECT_DIR")"
  PROJECT_DEFAULT="default-rc"
  PROJECT_USER="user-initiated"
  MODE="dev"

  run "$FLOX_BIN" init -d "$PROJECT_DEFAULT"
  run "$FLOX_BIN" init -d "$PROJECT_USER"

  # If any of these values appear in the assertion output then either:
  # - activate is letting them leak into activations
  # - this test is expanding them too early due to incorrect quoting
  export \
    FLOX_ENV=WRONG \
    FLOX_ENV_CACHE=WRONG \
    FLOX_ENV_PROJECT=WRONG \
    FLOX_ENV_DESCRIPTION=WRONG

  # Inspect the values within an activation. Syntax must be shell agnostic.
  ECHO_COMMANDS='echo FLOX_ENV: $FLOX_ENV;
echo FLOX_ENV_CACHE: $FLOX_ENV_CACHE;
echo FLOX_ENV_PROJECT: $FLOX_ENV_PROJECT;
echo FLOX_ENV_DESCRIPTION: $FLOX_ENV_DESCRIPTION;
echo ---;'
  IN_PLACE_COMMAND="${FLOX_BIN} activate -m ${MODE} -d ${PROJECT_DEFAULT}"

  case "$shell" in
    bash)
      cat > "${HOME}/.bashrc" <<EOF
eval "\$(${IN_PLACE_COMMAND})"
${ECHO_COMMANDS}
EOF
      ;;
    fish)
      cat > "${HOME}/.config/fish/config.fish" <<EOF
${IN_PLACE_COMMAND} | source
${ECHO_COMMANDS}
EOF
      ;;
    tcsh)
      cat > "${HOME}/.tcshrc" <<EOF
eval "\`${IN_PLACE_COMMAND}\`"
${ECHO_COMMANDS}
EOF
      ;;
    zsh)
      cat > "${HOME}/.zshenv" <<EOF
eval "\$(${IN_PLACE_COMMAND})"
${ECHO_COMMANDS}
EOF
      ;;
    *)
      echo "Unsupported shell: ${shell}"
      exit 1
      ;;
  esac

  # Pass commands unquoted and without `$shell -c` because we don't want to
  # start an extra shell which also sources the RC file.
  run "$FLOX_BIN" activate -m "$MODE" -d "${PROJECT_USER}" -c "${ECHO_COMMANDS}"
  assert_success

  # Assert on both activations to ensure that we really got an in-place activation first.
  assert_output - << EOF
FLOX_ENV: ${PROJECT_DIR_CANONICAL}/${PROJECT_DEFAULT}/.flox/run/${NIX_SYSTEM}.${PROJECT_DEFAULT}-${MODE}
FLOX_ENV_CACHE: ${PROJECT_DIR_CANONICAL}/${PROJECT_DEFAULT}/.flox/cache
FLOX_ENV_PROJECT: ${PROJECT_DIR_CANONICAL}/${PROJECT_DEFAULT}
FLOX_ENV_DESCRIPTION: ${PROJECT_DEFAULT}
---
FLOX_ENV: ${PROJECT_DIR_CANONICAL}/${PROJECT_USER}/.flox/run/${NIX_SYSTEM}.${PROJECT_USER}-${MODE}
FLOX_ENV_CACHE: ${PROJECT_DIR_CANONICAL}/${PROJECT_USER}/.flox/cache
FLOX_ENV_PROJECT: ${PROJECT_DIR_CANONICAL}/${PROJECT_USER}
FLOX_ENV_DESCRIPTION: ${PROJECT_USER}
---
EOF
}

@test "bash: FLOX_ENV_* should reflect most recent user-initiated activation" {
  project_setup_common
  in_place_doesnt_override_user_initiated bash
}

@test "fish: FLOX_ENV_* should reflect most recent user-initiated activation" {
  project_setup_common
  in_place_doesnt_override_user_initiated fish
}

@test "tcsh: FLOX_ENV_* should reflect most recent user-initiated activation" {
  project_setup_common
  in_place_doesnt_override_user_initiated tcsh
}

@test "zsh: FLOX_ENV_* should reflect most recent user-initiated activation" {
  project_setup_common
  in_place_doesnt_override_user_initiated zsh
}

@test "can activate an environment that includes environments" {
  project_setup

  "$FLOX_BIN" init -d lowest_precedence
  MANIFEST_CONTENTS_LOWEST_PRECEDENCE="$(cat << "EOF"
    version = 1
    [vars]
    foo = "lowest precedence"
    bar = "lowest precedence"
EOF
  )"
  echo "$MANIFEST_CONTENTS_LOWEST_PRECEDENCE" | "$FLOX_BIN" edit -d lowest_precedence -f -

  "$FLOX_BIN" init -d higher_precedence
  MANIFEST_CONTENTS_HIGHER_PRECEDENCE="$(cat << "EOF"
    version = 1
    [vars]
    foo = "higher precedence"
    bar = "higher precedence"
EOF
  )"
  echo "$MANIFEST_CONTENTS_HIGHER_PRECEDENCE" | "$FLOX_BIN" edit -d higher_precedence -f -

  MANIFEST_CONTENTS_HIGHEST_PRECEDENCE="$(cat << "EOF"
    version = 1
    [include]
    environments = [
      { dir = "lowest_precedence" },
      { dir = "higher_precedence" }
    ]
    [vars]
    foo = "highest precedence"
EOF
  )"
  echo "$MANIFEST_CONTENTS_HIGHEST_PRECEDENCE" | "$FLOX_BIN" edit -f -

  run "$FLOX_BIN" activate -c 'echo "foo: $foo; bar: $bar"'
  assert_success
  assert_output - <<EOF
Sourcing .bashrc
Setting PATH from .bashrc
foo: highest precedence; bar: higher precedence
EOF
}

@test "shows notice about composition overrides when not locked" {
  "$FLOX_BIN" init -d included
  "$FLOX_BIN" edit -d included -f - <<- EOF
version = 1

[vars]
foo = "included"
EOF

  "$FLOX_BIN" init -d composer
  cat > composer/.flox/env/manifest.toml <<- EOF
version = 1

[vars]
foo = "composer"

[include]
environments = [
  { dir = "../included" },
]
EOF

  run --separate-stderr "$FLOX_BIN" activate -d composer -c 'echo "locking"'
  assert_success
  assert_equal "$stderr" "ℹ The following manifest fields were overridden during merging:
- This environment set:
  - vars.foo
Sourcing .bashrc
Setting PATH from .bashrc"

  run --separate-stderr "$FLOX_BIN" activate -d composer -c 'echo "already locked"'
  assert_success
  assert_equal "$stderr" "Sourcing .bashrc
Setting PATH from .bashrc"
}

# bats test_tags=activate:upgrade-checks
@test "runs upgrade checks in the background on activate" {
  skip_x86_64_darwin_replay
    project_setup_common
    unset _FLOX_TESTING_DISABLE_BG_SIDE_EFFECTS # allow background checks for this test
    "$FLOX_BIN" init
    _FLOX_USE_CATALOG_MOCK="$GENERATED_DATA/resolve/old_hello.yaml" "$FLOX_BIN" install hello
    _FLOX_USE_CATALOG_MOCK="$GENERATED_DATA/resolve/hello.yaml" "$FLOX_BIN" activate -c true

    timeout 5s bash -c "while [ ! -f .flox/cache/upgrade-checks.json ]; do sleep 0.1; done"

    run jq '.upgrade_result.new_lockfile == .upgrade_result.old_lockfile'  .flox/cache/upgrade-checks.json
    assert_success
    assert_output false # lockfile content should differ due to upgrade
}

# bats test_tags=activate:upgrade-checks
@test "a failed background upgrade check is recorded" {
  skip_x86_64_darwin_replay
    project_setup_common
    unset _FLOX_TESTING_DISABLE_BG_SIDE_EFFECTS # allow background checks for this test
    "$FLOX_BIN" init
    _FLOX_USE_CATALOG_MOCK="$GENERATED_DATA/resolve/old_hello.yaml" "$FLOX_BIN" install hello

    # This recording has no response for the check's resolve, so the check fails.
    _FLOX_USE_CATALOG_MOCK="$GENERATED_DATA/resolve/badpkg.yaml" "$FLOX_BIN" activate -c true

    # The only check to run fails, so the file appears only if the detached
    # process records the failure; the wait is what fails otherwise.
    timeout 5s bash -c "while [ ! -f .flox/cache/upgrade-checks.json ]; do sleep 0.1; done"

    # The record holds the lockfile that the check failed to upgrade and why.
    run jq --slurpfile lockfile .flox/env/manifest.lock \
      '.failed_check.lockfile == $lockfile[0] and (.failed_check.error | length > 0)' \
      .flox/cache/upgrade-checks.json
    assert_success
    assert_output true

    run "$FLOX_BIN" list --all
    assert_success
    assert_line "Upgrades:             check failed"
}

# =============================================================================
# Nested activation PATH/MANPATH tests and helpers
# =============================================================================

# Prepares a default environment that will later be activated in a shell's
# rc file. This also undoes changes to PATH caused by user_dotfiles_setup.
nested_activation_setup() {
  export original_path="$PATH"
  project_setup_common
  # Undo PATH changes from project_setup_common
  export PATH="$original_path"
  echo "" > "$HOME/.bashrc"
  echo "" > "$HOME/.profile"
  echo "" > "$HOME/.tcshrc"
  echo "" > "$HOME/.config/fish/config.fish"

  "$FLOX_BIN" init -d default
  "$FLOX_BIN" init -d outer

  proj="$(realpath "$PROJECT_DIR")"
  export default_stub="$proj/default/.flox/run/$NIX_SYSTEM.default-dev"
  export outer_stub="$proj/outer/.flox/run/$NIX_SYSTEM.outer-dev"
}

# Produces the command that will run an in-place activation in a particular
# shell dialect. This is echoed to a shell's rc file.
inplace_activation_cmd() {
  shell="${1:?}"
  env_path="${2:?}"
  case "$shell" in
    bash)
      echo "eval \"\$(\"$FLOX_BIN\" activate -d $env_path)\";"
      ;;
    tcsh)
      echo "eval \"\`'$FLOX_BIN' activate -d $env_path\`\";"
      ;;
    fish)
      echo "$FLOX_BIN activate -d $env_path | source;"
      ;;
    *)
      echo "invalid shell" >&3
      exit 1
      ;;
  esac
}

# Prepare the rc file for the specified shell by adding an in-place activation
# of the default environment, and make it explicitly set PATH before the
# activation to "accidentally" remove the default environment when a second
# activation sources the rc file.
nested_activation_prep_rc_file() {
  shell="${1:?}"
  original_path="${2:?}"
  case "$shell" in
    bash)
      echo "export PATH=\"before_path:$original_path\";" >> "$HOME/.bashrc"
      inplace_activation_cmd bash "$PWD/default" >> "$HOME/.bashrc"
      echo "export PATH=\"before_path:$original_path\";" >> "$HOME/.profile"
      inplace_activation_cmd bash "$PWD/default" >> "$HOME/.profile"
      ;;
    tcsh)
      echo "setenv PATH \"before_path:$original_path\";" >> "$HOME/.tcshrc"
      inplace_activation_cmd tcsh "$PWD/default" >> "$HOME/.tcshrc"
      ;;
    fish)
      echo "set -gx PATH \"before_path:$original_path\";" >> "$HOME/.config/fish/config.fish"
      inplace_activation_cmd fish "$PWD/default" >> "$HOME/.config/fish/config.fish"
      ;;
    *)
      echo "invalid shell" >&3
      exit 1
      ;;
  esac
}

# Runs a command that produces output from the nested activation process. We'll
# check this output in a separate command.
run_activation_check_command() {
  shell="${1:?}"
  flags="${2:?}"
  # Quotes around PATH are needed with fish, otherwise it prints components
  # separated by spaces instead of ':' (since all variables in fish are lists).
  run "$shell" "$flags" "$FLOX_BIN activate -d outer -c \"$shell $flags 'echo PATH is:; printenv PATH; echo MANPATH is:; printenv MANPATH'\""
}

# Produces a script that when sourced will produce output from the nested
# activation process. We'll check this output in a separate command.
inplace_activation_check_script() {
  shell="${1:?}"
  # We have to manually source ~/.bashrc because we now skip it for
  # in-place activations, and without it we lose out on the PATH
  # customization that we're trying to observe.
  if [ "$shell" = "bash" ]; then
    echo "$(cat << EOF
      if [ "$shell" = "bash" ]; then
        source ~/.bashrc
      fi
      $(inplace_activation_cmd "$shell" "$PWD/outer")
      echo "PATH is \$PATH";
      echo "MANPATH is \$MANPATH";
EOF
)"
  else
    echo "$(cat << EOF
      $(inplace_activation_cmd "$shell" "$PWD/outer")
      echo "PATH is \$PATH";
      echo "MANPATH is \$MANPATH";
EOF
)"
  fi
}

# Get output from the nested activation process so that we can make assertions
# about it.
nested_activation_get_output() {
  shell="${1:?}"
  flags="${2:?}"
  if [ "$flags" = "eval" ]; then
    run "$shell" -c "$(inplace_activation_check_script "$shell")"
  else
    run_activation_check_command "$shell" "$flags"
  fi
}

# Make assertions about the contents of the output from the nested activation
# process, namely that PATH and MANPATH have been repaired properly.
#
# In this context, "repaired" means that both the outer and default environments
# are present in PATH, and the outer environment appears first. `sbin` is
# excluded by default: only `bin` subdirectories are prepended.
nested_activation_assertions() {
  # Check that PATH is repaired
  assert_output --partial "$outer_stub/bin:$default_stub/bin:before_path"
  # Ensure `sbin` is NOT silently prepended
  refute_output --partial "$outer_stub/sbin"
  refute_output --partial "$default_stub/sbin"
  # Check that MANPATH is repaired
  assert_output --partial "$outer_stub/share/man:$default_stub/share/man"
}

# Check that the nested activation process (for a particular shell and way of
# invoking it) produces the expected PATH and MANPATH.
check_nested_activation_repairs_path_and_manpath() {
  shell="${1:?}"
  flags="${2:?}"
  nested_activation_setup # exports $original_path
  nested_activation_prep_rc_file "$shell" "$original_path"
  nested_activation_get_output "$shell" "$flags"
  nested_activation_assertions
}

# bats test_tags=activate:bash,activate:nested
@test "bash: command: nested activation repairs (MAN)PATH" {
  check_nested_activation_repairs_path_and_manpath bash -lc
}

# bats test_tags=activate:bash,activate:nested
@test "bash: interactive: nested activation repairs (MAN)PATH" {
  check_nested_activation_repairs_path_and_manpath bash -ic
}

# bats test_tags=activate:bash,activate:nested
@test "bash: in-place: nested activation repairs (MAN)PATH" {
  check_nested_activation_repairs_path_and_manpath bash eval
}

# bats test_tags=activate:tcsh,activate:nested
@test "tcsh: command: nested activation repairs (MAN)PATH" {
  check_nested_activation_repairs_path_and_manpath tcsh -c
}

# bats test_tags=activate:tcsh,activate:nested
@test "tcsh: interactive: nested activation repairs (MAN)PATH" {
  check_nested_activation_repairs_path_and_manpath tcsh -ic
}

# bats test_tags=activate:tcsh,activate:nested
@test "tcsh: in-place: nested activation repairs (MAN)PATH" {
  check_nested_activation_repairs_path_and_manpath tcsh eval
}

# bats test_tags=activate:fish,activate:nested
@test "fish: command: nested activation repairs (MAN)PATH" {
  check_nested_activation_repairs_path_and_manpath fish -c
}

# bats test_tags=activate:fish,activate:nested
@test "fish: interactive: nested activation repairs (MAN)PATH" {
  check_nested_activation_repairs_path_and_manpath fish -ic
}

# bats test_tags=activate:fish,activate:nested
@test "fish: in-place: nested activation repairs (MAN)PATH" {
  check_nested_activation_repairs_path_and_manpath fish eval
}

# ---------------------------------------------------------------------------- #
# `flox activate --add-sbin`
#
# sbin is excluded from PATH by default so that e.g. BusyBox's sbin/ifconfig
# doesn't shadow a dedicated networking package's bin/ifconfig. The CLI flag
# `--add-sbin` opts back in, per activation.
# ---------------------------------------------------------------------------- #

# bats test_tags=activate,activate:sbin
@test "activate: excludes sbin from PATH by default" {
  project_setup
  run "$FLOX_BIN" activate -- sh -c 'echo "$PATH"'
  assert_success
  local env_dir="$(realpath "$PROJECT_DIR")/.flox/run/$NIX_SYSTEM.$PROJECT_NAME-dev"
  # The `bin` entry for this env must be present.
  assert_output --partial "$env_dir/bin"
  # The `sbin` entry for this env must NOT be present.
  refute_output --partial "$env_dir/sbin"
}

# bats test_tags=activate,activate:sbin
@test "activate: --add-sbin prepends sbin to PATH" {
  project_setup
  run "$FLOX_BIN" activate --add-sbin -- sh -c 'echo "$PATH"'
  assert_success
  local env_dir="$(realpath "$PROJECT_DIR")/.flox/run/$NIX_SYSTEM.$PROJECT_NAME-dev"
  assert_output --partial "$env_dir/bin:$env_dir/sbin"
}

# bats test_tags=activate,activate:sbin
@test "activate: nested activation only adds sbin for opted-in activations" {
  project_setup
  # The inner env is activated with `--add-sbin`; the outer (project) env is
  # activated without it.
  "$FLOX_BIN" init -d inner

  run "$FLOX_BIN" activate --add-sbin -d inner -- \
    "$FLOX_BIN" activate -- sh -c 'echo "$PATH"'
  assert_success
  local outer_env="$(realpath "$PROJECT_DIR")/.flox/run/$NIX_SYSTEM.$PROJECT_NAME-dev"
  local inner_env="$(realpath "$PROJECT_DIR")/inner/.flox/run/$NIX_SYSTEM.inner-dev"
  # Most-recently-activated env comes first; only the opted-in activation
  # gets sbin.
  assert_output --partial "$outer_env/bin:$inner_env/bin:$inner_env/sbin"
  refute_output --partial "$outer_env/sbin"
}

# bats test_tags=activate,activate:sbin,activate:inplace-reactivate
@test "bash: 'flox activate --add-sbin' keeps sbin on PATH when already activated" {
  project_setup
  _bash="$(command -v bash)"
  FLOX_SHELL="bash" run -- \
    "$FLOX_BIN" activate --add-sbin -c \
    "$_bash -c \"source <($FLOX_BIN activate); $_bash $TESTS_DIR/activate/verify_PATH_with_sbin.bash\""
  assert_success
}

# bats test_tags=activate,activate:sbin,activate:inplace-reactivate
@test "zsh: 'flox activate --add-sbin' keeps sbin on PATH when already activated" {
  project_setup
  _bash="$(command -v bash)"
  _zsh="$(command -v zsh)"
  FLOX_SHELL="zsh" run -- \
    "$FLOX_BIN" activate --add-sbin -c \
    "$_zsh -c \"source =($FLOX_BIN activate); $_bash $TESTS_DIR/activate/verify_PATH_with_sbin.bash\""
  assert_success
}

# A first in-place activation has no spawned shell to receive _FLOX_ADD_SBIN,
# so the generated zsh startup commands must set it themselves before sourcing
# activate.d/zsh.
# bats test_tags=activate,activate:sbin
@test "zsh: first in-place activation honors --add-sbin" {
  project_setup
  _bash="$(command -v bash)"
  _zsh="$(command -v zsh)"
  run "$_zsh" -c "eval \"\$(FLOX_SHELL=zsh '$FLOX_BIN' activate --add-sbin)\"; $_bash $TESTS_DIR/activate/verify_PATH_with_sbin.bash"
  assert_success
}

# bats test_tags=activate,activate:sbin
@test "zsh: nested in-place activation does not inherit --add-sbin" {
  project_setup
  "$FLOX_BIN" init -d inner
  _zsh="$(command -v zsh)"
  # The outer activation opts in; the nested in-place activation of a
  # different env does not, and must not inherit the opt-in from the
  # ambient _FLOX_ADD_SBIN.
  FLOX_SHELL="zsh" run -- \
    "$FLOX_BIN" activate --add-sbin -c \
    "$_zsh -c 'eval \"\$(FLOX_SHELL=zsh \"$FLOX_BIN\" activate -d inner)\"; echo \"PATH=\$PATH\"'"
  assert_success
  local outer_env="$(realpath "$PROJECT_DIR")/.flox/run/$NIX_SYSTEM.$PROJECT_NAME-dev"
  local inner_env="$(realpath "$PROJECT_DIR")/inner/.flox/run/$NIX_SYSTEM.inner-dev"
  # The inner env is on PATH, but without its sbin.
  assert_output --partial "$inner_env/bin"
  refute_output --partial "$inner_env/sbin"
  # The outer env keeps its sbin.
  assert_output --partial "$outer_env/bin:$outer_env/sbin"
}

# Every variable an activation is expected to add to the environment, on any
# platform. If a test below fails naming a variable missing from this list,
# either the variable is an accidental leak (a bug — e.g. the transient
# `_FLOX_ADD_SBIN` signal must never appear here) or it is a new intentional
# addition and belongs in this list.
activation_added_vars_allowlist() {
  cat <<'EOF'
ACLOCAL_PATH
BUILDENV_NIX
CMAKE_PREFIX_PATH
CPATH
DYLD_FALLBACK_LIBRARY_PATH
FLOX_ACTIVATE_START_SERVICES
FLOX_CONFIG_DIR
FLOX_ENV
FLOX_ENV_CACHE
FLOX_ENV_DESCRIPTION
FLOX_ENV_DIRS
FLOX_ENV_PROJECT
FLOX_PROMPT_COLOR_1
FLOX_PROMPT_COLOR_2
FLOX_PROMPT_ENVIRONMENTS
GLIBC_TUNABLES
INFOPATH
LD_AUDIT
LD_LIBRARY_PATH
LIBRARY_PATH
LOCALE_ARCHIVE
MANPATH
NIX_SSL_CERT_FILE
OLDPWD
PATH_LOCALE
PKG_CONFIG_PATH
PWD
SHLVL
SSL_CERT_FILE
XDG_DATA_DIRS
_
_FLOX_ACTIVATIONS_VERBOSITY
_FLOX_ACTIVE_ENVIRONMENTS
_FLOX_ENV_DIRS_ADD_SBIN
_FLOX_HOOK_DIFF
_FLOX_HOOK_SAVE_COMPINIT_DUMPFILE
_FLOX_HOOK_SAVE_FPATH
_FLOX_PROMPT_HOOK_VERSION
_FLOX_SUBSYSTEM_VERBOSITY
_activate_d
_flox_activate_tracelevel
_flox_activate_tracer
_flox_activations
EOF
}

# Assert that the variables present in `$2` but not `$1` (files of sorted
# variable names) are all in the allowlist above.
assert_only_expected_added_vars() {
  local before="$1" after="$2"
  # Guard against a vacuous pass: both captures must have produced data, and
  # the post-activation capture must show the activation actually happened.
  assert [ -s "$before" ]
  assert grep -qx "FLOX_ENV" "$after"
  local unexpected
  unexpected="$(LC_ALL=C comm -13 "$before" "$after" | grep -vxF -f <(activation_added_vars_allowlist) || true)"
  assert_equal "$unexpected" ""
}

# Null-delimited so that variable values containing newlines (exported
# functions, the `_FLOX_HOOK_DIFF` snapshot) can't masquerade as names.
# Absolute tool paths: the capture also runs in shells whose rc files have
# reset PATH to a GNU-less system PATH (see the dotfile fixtures above).
# LC_ALL=C: activation changes the locale context (PATH_LOCALE,
# LOCALE_ARCHIVE), and `comm` silently mis-diffs inputs sorted under
# disagreeing collations — pin bytewise collation on every sort and the comm.
ENV_VAR_NAMES="$(command -v env) -0 | $(command -v cut) -zd= -f1 | $(command -v tr) '\0' '\n' | LC_ALL=C $(command -v sort) -u"

# bats test_tags=activate,activate:sbin
@test "activate: adds only expected variables to the command environment" {
  project_setup
  eval "$ENV_VAR_NAMES" > "$PROJECT_DIR/before_vars"
  "$FLOX_BIN" activate --add-sbin -- sh -c "$ENV_VAR_NAMES" > "$PROJECT_DIR/after_vars"
  assert_only_expected_added_vars "$PROJECT_DIR/before_vars" "$PROJECT_DIR/after_vars"
}

# bats test_tags=activate,activate:sbin
@test "zsh: in-place activation adds only expected variables" {
  project_setup
  _zsh="$(command -v zsh)"
  run "$_zsh" -c "$ENV_VAR_NAMES > '$PROJECT_DIR/before_vars'; eval \"\$(FLOX_SHELL=zsh '$FLOX_BIN' activate --add-sbin)\"; $ENV_VAR_NAMES > '$PROJECT_DIR/after_vars'"
  assert_success
  assert_only_expected_added_vars "$PROJECT_DIR/before_vars" "$PROJECT_DIR/after_vars"
}

# With an in-place activation in dotfiles, an interactive activation should only
# run profile scripts once.
profile_scripts_only_run_once() {
  local shell="${1?}"

  "$FLOX_BIN" init -d "$PROJECT_DIR/default"
  case "$shell" in
    bash)
      cat > "${HOME}/.bashrc" <<EOF
eval "\$("$FLOX_BIN" activate -d "$PROJECT_DIR/default")"
EOF
      ;;
    fish)
      cat > "${HOME}/.config/fish/config.fish" <<EOF
"$FLOX_BIN" activate -d "$PROJECT_DIR/default" | source
EOF
      ;;
    tcsh)
      cat > "${HOME}/.tcshrc" <<EOF
eval "\`$FLOX_BIN activate -d $PROJECT_DIR/default\`"
EOF
      ;;
    zsh)
      cat > "${HOME}/.zshenv" <<EOF
eval "\$("$FLOX_BIN" activate -d "$PROJECT_DIR/default")"
EOF
      ;;
    *)
      echo "Unsupported shell: ${shell}"
      exit 1
      ;;
  esac

  "$FLOX_BIN" init -d project
  MANIFEST_CONTENTS="$(cat << EOF
    version = 1
    [profile]
    $shell = """
      echo "project profile.$shell"
    """
EOF
  )"
  echo "$MANIFEST_CONTENTS" | "$FLOX_BIN" edit -d project -f -

  _FLOX_SHELL_FORCE="$shell" \
    run "$FLOX_BIN" activate -d project -c true
  assert_success
  assert_output - <<EOF
project profile.$shell
EOF
}

@test "bash: profile scripts only run once with activation in dotfiles" {
  project_setup_common
  profile_scripts_only_run_once bash
}

@test "fish: profile scripts only run once with activation in dotfiles" {
  project_setup_common
  profile_scripts_only_run_once fish
}

@test "tcsh: profile scripts only run once with activation in dotfiles" {
  project_setup_common
  profile_scripts_only_run_once tcsh
}

@test "zsh: profile scripts only run once with activation in dotfiles" {
  project_setup_common
  profile_scripts_only_run_once zsh
}

# With an in-place activation in dotfiles, shell variables should be set when a
# subshell is started from within an activation.
# Test with shell variables instead of aliases since we can't use an interactive
# shell for bash
shell_vars_preserved_in_subshells() {
  local shell="${1?}"

  "$FLOX_BIN" init -d "$PROJECT_DIR/default"
  case "$shell" in
    bash)
      # We use a non-interactive Bash invocation below, so use .bash_profile
      rm "${HOME}/.bashrc"
      cat > "${HOME}/.bash_profile" <<EOF
eval "\$("$FLOX_BIN" activate -d "$PROJECT_DIR/default")"
EOF
      set_shell_var='shell_var="hello from project"'
      ;;
    fish)
      cat > "${HOME}/.config/fish/config.fish" <<EOF
"$FLOX_BIN" activate -d "$PROJECT_DIR/default" | source
EOF
      set_shell_var='set -g shell_var "hello from project"'
      ;;
    tcsh)
      cat > "${HOME}/.tcshrc" <<EOF
eval "\`$FLOX_BIN activate -d $PROJECT_DIR/default\`"
EOF
      set_shell_var='set shell_var = "hello from project"'
      ;;
    zsh)
      cat > "${HOME}/.zshenv" <<EOF
eval "\$("$FLOX_BIN" activate -d "$PROJECT_DIR/default")"
EOF
      set_shell_var='typeset -g shell_var="hello from project"'
      # We don't want extra output
      rm "${HOME}/.zshrc"
      ;;
    *)
      echo "Unsupported shell: ${shell}"
      exit 1
      ;;
  esac

  "$FLOX_BIN" init -d project
  MANIFEST_CONTENTS="$(cat << EOF
    version = 1
    [profile]
    $shell = """
      echo "project profile.$shell"
      $set_shell_var
    """
EOF
  )"
  echo "$MANIFEST_CONTENTS" | "$FLOX_BIN" edit -d project -f -

  if [[ "$shell" == "bash" ]]; then
    # Use a login shell instead of an interactive one because of the /dev/tty
    # issue
    _FLOX_SHELL_FORCE="$shell" \
      run "$FLOX_BIN" activate -d project -c "\"$shell\" -lc 'echo \$shell_var'"
  elif [[ "$shell" == "tcsh" ]]; then
    # tcsh does not parse the following:
    #   % tcsh -m -c 'tcsh -ic "echo \"$shell_var\""'
    #   Unmatched '"'.
    # ... so we skip the quoting of $shell_var below.
    _FLOX_SHELL_FORCE="$shell" \
      run "$FLOX_BIN" activate -d project -c "\"$shell\" -ic 'echo \$shell_var'"
  else
    _FLOX_SHELL_FORCE="$shell" \
      run "$FLOX_BIN" activate -d project -c "\"$shell\" -ic 'echo \$shell_var'"
  fi
  assert_success
  assert_output - <<EOF
project profile.$shell
project profile.$shell
hello from project
EOF
}

@test "bash: shell variables are preserved in subshells" {
  project_setup_common
  shell_vars_preserved_in_subshells bash
}

@test "fish: shell variables are preserved in subshells" {
  project_setup_common
  shell_vars_preserved_in_subshells fish
}

@test "tcsh: shell variables are preserved in subshells" {
  project_setup_common
  shell_vars_preserved_in_subshells tcsh
}

@test "zsh: shell variables are preserved in subshells" {
  project_setup_common
  shell_vars_preserved_in_subshells zsh
}

profile_scripts_can_modify_path_with_default_environment() {
  local shell="${1?}"

  "$FLOX_BIN" init -d "$PROJECT_DIR/default"
  case "$shell" in
    bash)
      # We use a non-interactive Bash invocation below, so use .bash_profile
      rm "${HOME}/.bashrc"
      cat > "${HOME}/.bash_profile" <<EOF
eval "\$("$FLOX_BIN" activate -d "$PROJECT_DIR/default")"
EOF
      set_shell_path='export PATH="/me-first:${PATH}"'
      ;;
    fish)
      cat > "${HOME}/.config/fish/config.fish" <<EOF
"$FLOX_BIN" activate -d "$PROJECT_DIR/default" | source
EOF
      set_shell_path='set -gx PATH "/me-first:$PATH"'
      ;;
    tcsh)
      cat > "${HOME}/.tcshrc" <<EOF
eval "\`$FLOX_BIN activate -d $PROJECT_DIR/default\`"
EOF
      set_shell_path='setenv PATH "/me-first:${PATH}"'
      ;;
    zsh)
      cat > "${HOME}/.zshenv" <<EOF
eval "\$("$FLOX_BIN" activate -d "$PROJECT_DIR/default")"
EOF
      set_shell_path='export PATH="/me-first:${PATH}"'
      # We don't want extra output
      rm "${HOME}/.zshrc"
      ;;
    *)
      echo "Unsupported shell: ${shell}"
      exit 1
      ;;
  esac

  "$FLOX_BIN" init -d project
  MANIFEST_CONTENTS="$(cat << EOF
    version = 1
    [profile]
    $shell = """
      $set_shell_path
    """
EOF
  )"
  echo "$MANIFEST_CONTENTS" | "$FLOX_BIN" edit -d project -f -

  if [[ "$shell" == "bash" ]]; then
    # Use a login shell instead of an interactive one because of the /dev/tty
    # issue
    _FLOX_SHELL_FORCE="$shell" \
      run "$FLOX_BIN" activate -d project -c "\"$shell\" -lc 'printenv PATH'"
  elif [[ "$shell" == "tcsh" ]]; then
    # tcsh does not parse the following:
    #   % tcsh -m -c 'tcsh -ic "echo \"$shell_var\""'
    #   Unmatched '"'.
    # ... so we skip the quoting of $shell_var below.
    _FLOX_SHELL_FORCE="$shell" \
      run "$FLOX_BIN" activate -d project -c "\"$shell\" -ic 'printenv PATH'"
  else
    _FLOX_SHELL_FORCE="$shell" \
      run "$FLOX_BIN" activate -d project -c "\"$shell\" -ic 'printenv PATH'"
  fi
  assert_success
  assert_output --regexp '^/me-first:'
}

@test "bash: profile scripts can modify PATH with default environment" {
  project_setup_common
  profile_scripts_can_modify_path_with_default_environment bash
}

@test "fish: profile scripts can modify PATH with default environment" {
  skip "broken on fish"
  project_setup_common
  profile_scripts_can_modify_path_with_default_environment fish
}

@test "tcsh: profile scripts can modify PATH with default environment" {
  skip "broken on tcsh"
  project_setup_common
  profile_scripts_can_modify_path_with_default_environment tcsh
}

@test "zsh: profile scripts can modify PATH with default environment" {
  project_setup_common
  profile_scripts_can_modify_path_with_default_environment zsh
}

@test "zsh: path modifications are preserved" {
  project_setup
  echo 'export PATH="/rc_extra_path:$PATH";' > "$HOME/.zshenv.extra"
  echo "source <(\"$FLOX_BIN\" activate -d \"$PROJECT_DIR\");" >> "$HOME/.zshenv.extra"
  tomlq --in-place --toml-output --arg hook 'export PATH="/project:$PATH";' '.hook."on-activate" = $hook' .flox/env/manifest.toml

  FLOX_SHELL=zsh run zsh -c 'echo $PATH'
  assert_output --partial "/project:"
  assert_output --partial "/rc_extra_path:"
}

@test "correct messaging when hook.on-activate fails" {
  project_setup

  MANIFEST_CONTENTS="$(cat << "EOF"
    version = 1
    [hook]
    on-activate = """
      echo "on-activate stdout message"
      echo "on-activate stderr message" >&2
      exit 1
    """
EOF
  )"

  echo "$MANIFEST_CONTENTS" | "$FLOX_BIN" edit -f -

  unset RUST_BACKTRACE
  run --separate-stderr "$FLOX_BIN" activate -c true
  assert_failure
  assert_output ""
  expected_stderr="$(cat << EOF
on-activate stdout message
on-activate stderr message
✘ ERROR: Running hook.on-activate failed
EOF
)"
  assert_equal "$stderr" "$expected_stderr"
}

@test "hook.on-activate exit 0 produces helpful error" {
  project_setup

  MANIFEST_CONTENTS="$(cat << "EOF"
    version = 1
    [hook]
    on-activate = """
      export TEST_VAR="captured"
      exit 0
    """
EOF
  )"

  echo "$MANIFEST_CONTENTS" | "$FLOX_BIN" edit -f -

  unset RUST_BACKTRACE
  run "$FLOX_BIN" activate -c 'echo "TEST_VAR=$TEST_VAR"'
  assert_failure
  assert_output "✘ ERROR: The hook.on-activate script did not complete normally.

Review your script for the use of:
- 'exit' commands, which should be replaced with 'return'
- 'exec' commands, which should be run in a subshell: '(exec command)'"
}

@test "hook.on-activate exec produces helpful error" {
  project_setup

  MANIFEST_CONTENTS="$(cat << "EOF"
    version = 1
    [hook]
    on-activate = """
      exec true
    """
EOF
  )"

  echo "$MANIFEST_CONTENTS" | "$FLOX_BIN" edit -f -

  unset RUST_BACKTRACE
  run "$FLOX_BIN" activate -c 'echo hello'
  assert_failure
  assert_output "✘ ERROR: The hook.on-activate script did not complete normally.

Review your script for the use of:
- 'exit' commands, which should be replaced with 'return'
- 'exec' commands, which should be run in a subshell: '(exec command)'"
}

@test "activation state directory and files are not world-readable (may contain secrets)" {
  project_setup

  FLOX_SHELL="bash" run "$FLOX_BIN" activate -c '
    ACTIVATIONS_DIR=$("$FLOX_BIN" activation-state -d "$FLOX_ENV_PROJECT")
    [ -d "$ACTIVATIONS_DIR" ] || exit 1
    [ -n "$ACTIVATIONS_DIR" ] || exit 2

    bad_dirs=$(find "$ACTIVATIONS_DIR" -type d ! -perm 700)
    # Skip state.lock since we create that with fslock::LockFile
    bad_files=$(find "$ACTIVATIONS_DIR" -type f ! -perm 600 ! -name state.lock)

    if [ -n "$bad_dirs" ]; then
      echo "ERROR: Directories with incorrect permissions (expected 700):" >&2
      echo "$bad_dirs" >&2
      exit 3
    fi

    if [ -n "$bad_files" ]; then
      echo "ERROR: Files with incorrect permissions (expected 600):" >&2
      echo "$bad_files" >&2
      exit 4
    fi

    echo "Completed successfully"
  '
  assert_success
  assert_output - <<'EOF'
Sourcing .bashrc
Setting PATH from .bashrc
Completed successfully
EOF
}

# These are not exported (or unexported) but they shouldn't leak out of the hook
# and into other userShells. Profile scripts should be used for userShell
# specific exported functions.
activate_succeeds_with_exported_functions_in_hook() {
  local shell="${1?}"

  project_setup

  function _func_to_unexport() { true; }
  export -f _func_to_unexport

  MANIFEST_CONTENTS="$(cat << EOF
    version = 1
    [hook]
    on-activate = """
      function _func_to_export() { true; }
      export -f _func_to_export
      unset -f _func_to_unexport
    """
EOF
  )"
  echo "$MANIFEST_CONTENTS" | "$FLOX_BIN" edit -f -

  local rc_file
  case "$shell" in
    bash) rc_file=".bashrc" ;;
    fish) rc_file="config.fish" ;;
    tcsh) rc_file=".tcshrc" ;;
    zsh)  rc_file=".zshenv" ;;
    *) fail "Unknown shell: $shell" ;;
  esac

  _FLOX_SHELL_FORCE="$shell" \
    run "$FLOX_BIN" activate -c 'echo success'
  assert_success
  assert_output "Sourcing ${rc_file}
Setting PATH from ${rc_file}
success"
}

@test "bash: activate succeeds with exported functions in hook" {
  activate_succeeds_with_exported_functions_in_hook bash
}

@test "fish: activate succeeds with exported functions in hook" {
  activate_succeeds_with_exported_functions_in_hook fish
}

@test "tcsh: activate succeeds with exported functions in hook" {
  activate_succeeds_with_exported_functions_in_hook tcsh
}

@test "zsh: activate succeeds with exported functions in hook" {
  activate_succeeds_with_exported_functions_in_hook zsh
}

# bats test_tags=activate,activate:default-flag
@test "activate -D fails without auth in non-interactive context" {
  # Ensure we're not logged in by unsetting auth token
  unset FLOX_FLOXHUB_TOKEN

  run "$FLOX_BIN" activate -D
  assert_failure
  assert_output --partial "You are not logged in to FloxHub."
}

# bats test_tags=activate,activate:default-flag
@test "activate -D activates default environment when logged in" {
  project_setup
  floxhub_setup "test"

  # Create a directory for the default environment
  DEFAULT_ENV_DIR="$PROJECT_DIR/default-env"
  mkdir "$DEFAULT_ENV_DIR"

  # Create and push test/default environment
  run "$FLOX_BIN" init -d "$DEFAULT_ENV_DIR" --name default
  assert_success
  run "$FLOX_BIN" push -d "$DEFAULT_ENV_DIR" --owner test
  assert_success

  # Activate using -D should work
  run "$FLOX_BIN" activate -D -- echo "activated"
  assert_success
  assert_output --partial "activated"
}

# bats test_tags=activate,activate:default-flag
@test "activate -D warns but does not block with an expired token" {
  project_setup
  floxhub_setup "test"

  # Create a directory for the default environment
  DEFAULT_ENV_DIR="$PROJECT_DIR/default-env"
  mkdir "$DEFAULT_ENV_DIR"

  # Create and push test/default environment while the token is still valid
  run "$FLOX_BIN" init -d "$DEFAULT_ENV_DIR" --name default
  assert_success
  run "$FLOX_BIN" push -d "$DEFAULT_ENV_DIR" --owner test
  assert_success

  # Swap in an expired token (exp: 2024-01-01T00:00:00+00:00, handle: "test").
  # The handle is still readable from the expired token, so activation should
  # proceed with a warning rather than blocking on the auth check.
  export FLOX_FLOXHUB_TOKEN="eyJ0eXAiOiJKV1QiLCJhbGciOiJIUzI1NiJ9.eyJodHRwczovL2Zsb3guZGV2L2hhbmRsZSI6InRlc3QiLCJleHAiOjE3MDQwNjM2MDB9.-5VCofPtmYQuvh21EV1nEJhTFV_URkRP0WFu4QDPFxY"

  run "$FLOX_BIN" activate -D -- echo "activated"
  assert_success
  assert_output --partial "activated"
  assert_output --partial "You are not logged in to FloxHub. Run 'flox auth login' to log in."
}

# bats test_tags=activate,activate:idempotent
@test "activate is idempotent for an already-locked already-built environment" {
  skip_x86_64_darwin_replay
  # Ensure flox activate does not re-lock or re-build when the lockfile is
  # already current and the rendered link is already valid.
  project_setup_common
  "$FLOX_BIN" init
  _FLOX_USE_CATALOG_MOCK="$GENERATED_DATA/resolve/hello.yaml" \
    "$FLOX_BIN" install hello

  # Snapshot state after first activate (which performs the initial lock+build).
  _FLOX_USE_CATALOG_MOCK="$GENERATED_DATA/resolve/hello.yaml" \
    "$FLOX_BIN" activate -c true

  LOCK_HASH_1=$(sha256sum .flox/env/manifest.lock | awk '{print $1}')
  LOCK_MTIME_1=$(stat -c %Y .flox/env/manifest.lock)

  LINK_TARGET_1=$(readlink ".flox/run/$NIX_SYSTEM.$PROJECT_NAME-dev")

  # Second activate — must be a complete no-op.
  _FLOX_USE_CATALOG_MOCK="$GENERATED_DATA/resolve/hello.yaml" \
    "$FLOX_BIN" activate -c true

  LOCK_HASH_2=$(sha256sum .flox/env/manifest.lock | awk '{print $1}')
  LOCK_MTIME_2=$(stat -c %Y .flox/env/manifest.lock)

  LINK_TARGET_2=$(readlink ".flox/run/$NIX_SYSTEM.$PROJECT_NAME-dev")

  # All three signals must be identical between activations.
  assert_equal "$LOCK_HASH_1"    "$LOCK_HASH_2"
  assert_equal "$LOCK_MTIME_1"   "$LOCK_MTIME_2"
  assert_equal "$LINK_TARGET_1"  "$LINK_TARGET_2"
}

@test "activate warns when implicit default systems change on re-lock" {
  skip_x86_64_darwin_replay

  project_setup_common
  "$FLOX_BIN" init
  cp "$MANUALLY_GENERATED"/hello_before_three_system_relock/manifest.{toml,lock} \
    "$PROJECT_DIR/.flox/env"
  tomlq --in-place --toml-output \
    '.install.curl."pkg-path" = "curl"' "$PROJECT_DIR/.flox/env/manifest.toml"

  _FLOX_USE_CATALOG_MOCK="$GENERATED_DATA/resolve/curl_three_systems_after_hello.yaml" \
    FLOX_SHELL=bash run "$FLOX_BIN" activate -- true
  assert_success
  assert_output --partial "! packages have been removed from lockfile for 'x86_64-darwin'"
  assert_output --partial "Flox no longer supports 'x86_64-darwin'"
}

# Initialize an environment whose manifest and lockfile have the systems that
# 'flox init' used to write, as a Flox that still supported x86_64-darwin
# would have locked it.
init_with_former_default_systems() {
  "$FLOX_BIN" init
  local systems='["x86_64-linux", "x86_64-darwin", "aarch64-linux", "aarch64-darwin"]'
  tomlq --in-place --toml-output ".options.systems = $systems" \
    "$PROJECT_DIR/.flox/env/manifest.toml"
  jq ".manifest.options.systems = $systems" "$PROJECT_DIR/.flox/env/manifest.lock" \
    > manifest.lock.tmp
  mv manifest.lock.tmp "$PROJECT_DIR/.flox/env/manifest.lock"
}

@test "activate keeps the former default systems of an up to date lockfile" {
  project_setup_common
  init_with_former_default_systems

  FLOX_SHELL=bash run "$FLOX_BIN" activate -- true
  assert_success
  run tomlq -e '.options.systems | length == 4' "$PROJECT_DIR/.flox/env/manifest.toml"
  assert_success
}

@test "activate removes the former default systems when it locks" {
  project_setup_common
  init_with_former_default_systems
  tomlq --in-place --toml-output '.vars.FOO = "bar"' "$PROJECT_DIR/.flox/env/manifest.toml"

  FLOX_SHELL=bash run "$FLOX_BIN" activate -- true
  assert_success
  assert_output --partial "! Removed 'options.systems' from manifest.toml since Flox no longer supports 'x86_64-darwin'."
  run tomlq -e '.options | has("systems") | not' "$PROJECT_DIR/.flox/env/manifest.toml"
  assert_success

  # The lockfile is up to date with the rewritten manifest, so activating
  # again doesn't lock or warn.
  FLOX_SHELL=bash run "$FLOX_BIN" activate -- true
  assert_success
  refute_output --partial "Removed 'options.systems'"
}

# bats test_tags=activate,activate:idempotent,activate:prior-release
@test "activate does not rewrite a prior-release lockfile" {
  # A lockfile produced by an earlier Flox release must be accepted as-is by
  # the current release's activate, without rewriting it.
  BASELINES="$MANUALLY_GENERATED/prior_release_baselines"

  project_setup_common

  # Copy prior-release manifest.toml and manifest.lock into the environment
  # directory that project_setup_common created under $PROJECT_DIR.
  mkdir -p "$PROJECT_DIR/.flox/env"
  cp "$BASELINES/plain/manifest.toml" \
     "$PROJECT_DIR/.flox/env/manifest.toml"
  cp "$BASELINES/plain/manifest.lock" \
     "$PROJECT_DIR/.flox/env/manifest.lock"

  # Write the environment pointer file that flox requires.
  printf '{"name":"%s","version":1}\n' "$PROJECT_NAME" \
    > "$PROJECT_DIR/.flox/env.json"

  LOCK_HASH_1=$(sha256sum "$PROJECT_DIR/.flox/env/manifest.lock" \
    | awk '{print $1}')
  LOCK_MTIME_1=$(stat -c %Y "$PROJECT_DIR/.flox/env/manifest.lock")

  # Activate against the prior-release lockfile.
  # No catalog mock needed: the lockfile is already up-to-date so lock()
  # is skipped entirely; no catalog call is made.
  run "$FLOX_BIN" activate -d "$PROJECT_DIR" -c true
  assert_success

  LOCK_HASH_2=$(sha256sum "$PROJECT_DIR/.flox/env/manifest.lock" \
    | awk '{print $1}')
  LOCK_MTIME_2=$(stat -c %Y "$PROJECT_DIR/.flox/env/manifest.lock")

  assert_equal "$LOCK_HASH_1"  "$LOCK_HASH_2"  \
    "lockfile hash changed: prior-release lockfile was rewritten by activate"
  assert_equal "$LOCK_MTIME_1" "$LOCK_MTIME_2" \
    "lockfile mtime changed: prior-release lockfile was rewritten by activate"
}
