use std::backtrace::BacktraceStatus;
use std::env;
use std::fmt::{Debug, Display};
use std::process::ExitCode;
use std::time::Instant;

use anyhow::Result;
use bpaf::{Args, Parser};
use commands::publish_credentials::PublishCredentials;
use commands::{
    EnvironmentSelectError,
    FloxArgs,
    FloxCli,
    Interrupted,
    NoEnvironmentError,
    Prefix,
    Version,
    is_telemetry_flush_command,
};
use flox_config::Config;
use flox_core::sentry::init_sentry;
use flox_core::util::{capture_startup_tls_env, set_nix_cache_home};
use flox_core::vars::{FLOX_VERSION_STRING, FLOX_VERSION_VAR};
use flox_events::{EventsHub, LifecycleFields};
use flox_rust_sdk::flox::FLOX_VERSION;
use flox_rust_sdk::models::environment::EnvironmentError;
use flox_rust_sdk::models::environment::managed_environment::ManagedEnvironmentError;
use flox_rust_sdk::models::environment::remote_environment::RemoteEnvironmentError;
use flox_rust_sdk::providers::services::process_compose::ServiceError;
use tracing::{debug, warn};
use utils::errors::format_service_error;
use utils::init::init_logger;
use utils::{message, populate_default_nix_env_vars};

use crate::utils::errors::{
    format_environment_select_error,
    format_error,
    format_managed_error,
    format_remote_error,
};
use crate::utils::events::duration_to_ms;
use crate::utils::init::init_telemetry_uuid;
use crate::utils::metrics::{Hub, read_metrics_uuid};

mod beta;
mod commands;
mod utils;

async fn run(args: FloxArgs, config: Config) -> Result<()> {
    args.handle(config).await?;
    Ok(())
}

fn main() -> ExitCode {
    // Avoid SIGPIPE from killing the process
    reset_sigpipe();

    // Record the certificate variables as the user left them and apply the
    // Nix-software defaults, before Sentry, any HTTP client or the async
    // runtime: on Linux the first TLS client built writes SSL_CERT_FILE and
    // SSL_CERT_DIR into this process when they are unset or point at a
    // missing path, which would otherwise be taken for the user's, and the
    // process is still single-threaded here, which env::set_var requires.
    capture_startup_tls_env();
    populate_default_nix_env_vars();

    // Eagerly evaluate version and prevent it from propagating to sub-processes.
    let _ = *FLOX_VERSION_STRING;
    // SAFETY: Writing to the environment is safe here since we can guarantee
    // not to look up the env concurrently,
    // because at this point the program is still single threaded.
    unsafe {
        env::remove_var(FLOX_VERSION_VAR);
    }

    // Override bpaf's bash completion script to fix unsafe eval.
    // bpaf's generated script interpolates COMP_WORDS into a string
    // and passes it to `eval`, so unclosed quotes in user input
    // (e.g. `flox activate -c "bas<TAB>`) cause parse errors.
    // Our version uses array-based argument passing instead.
    // Upstream issue: https://github.com/pacak/bpaf/issues/440
    // This must run before any bpaf parser call (Prefix::check, etc.)
    // because bpaf's ArgScanner intercepts this flag and calls
    // process::exit(0) directly.
    if env::args_os().any(|a| a == "--bpaf-complete-style-bash") {
        print!("{}", BASH_COMPLETION_SCRIPT);
        return ExitCode::from(0);
    }

    // Quit early if `--prefix` is present
    if Prefix::check() {
        println!(env!("out"));
        return ExitCode::from(0);
    }

    // Quit early if `--version` is present
    if Version::check() {
        println!("{}", *FLOX_VERSION);
        return ExitCode::from(0);
    }

    // Parse verbosity flags to affect help message/parse errors
    let verbosity = {
        let verbosity_parser = commands::verbosity();
        let other_parser = bpaf::any("_", Some::<String>).many();

        bpaf::construct!(verbosity_parser, other_parser)
            .map(|(v, _)| v)
            .to_options()
            .run_inner(Args::current_args())
            .unwrap_or_default()
    };

    init_logger(Some(verbosity));
    debug!("FLOX_VERSION={}", *FLOX_VERSION);

    // The upload credential helper runs once per S3 request of a publish. It
    // runs before the rest of startup, which it does not need and whose
    // failures would exit non-zero; see `PublishCredentials::run`.
    if let Some(helper) = PublishCredentials::from_args(Args::current_args()) {
        return helper.run();
    }

    if let Err(err) = set_user() {
        message::error(err.to_string());
        return ExitCode::from(1);
    }

    // Exit rather than fall back to the defaults, which enable metrics and
    // leave the data and cache dirs empty, so they would create the metrics
    // UUID in the current directory whatever the unparsed sources set.
    let config = match Config::parse() {
        Ok(config) => config,
        Err(err) => {
            message::error(format!("{err:#}"));
            return ExitCode::from(1);
        },
    };
    if let Some(cache_home) = config
        .flox
        .nix
        .as_ref()
        .and_then(|nix| nix.cache_home.clone())
    {
        set_nix_cache_home(cache_home);
    }
    let args = commands::flox_cli().run_inner(Args::current_args());
    // Completion must not print the first-run notice or create its device ID.
    // Let bpaf recognize completion requests rather than inspecting raw flags.
    if let Err(bpaf::ParseFailure::Completion(c)) = &args {
        print!("{c}");
        return ExitCode::from(0);
    }

    let metrics_uuid = if !config.flox.disable_metrics {
        init_telemetry_uuid(&config.flox.data_dir, &config.flox.cache_dir)
            .and_then(|_| read_metrics_uuid(&config))
            .inspect_err(|e| warn!("Failed to initialize metrics UUID: {e}"))
            .ok()
    } else {
        None
    };

    // Sentry client must be initialized before starting an async runtime or spawning threads
    // https://docs.sentry.io/platforms/rust/#async-main-function
    let _sentry_guard = metrics_uuid.map(|uuid| init_sentry("flox-cli", uuid));
    let _metrics_guard = Hub::global().try_guard().ok();
    let _v2_events_guard = EventsHub::global().try_guard().ok();

    // Pass down the verbosity level to all sub-processes. Subsystems have no
    // quiet mode, so `-q` is clamped to 0 rather than passed through as -1:
    // the interpreter scripts treat any nonzero tracelevel as `set -x`, which
    // would turn a request for quiet into a full execution trace.
    let subsystem_verbosity = verbosity.to_i32().max(0);
    unsafe {
        std::env::set_var(
            "_FLOX_SUBSYSTEM_VERBOSITY",
            format!("{subsystem_verbosity}"),
        );
    }
    debug!("set _FLOX_SUBSYSTEM_VERBOSITY={subsystem_verbosity}");

    // Pass through Stdout failure; This represents `--help`
    // todo: just `run()` the parser? Unless we still need to control which std{err/out} to use

    if let Some(parse_err) = args.as_ref().err() {
        // `flox <name>` may be an installed beta extension rather than a typo.
        // Both non-completion arms need this, so it runs once ahead of the
        // match: `Stderr` is the ordinary unknown-subcommand failure, and
        // `flox <name> --help` lands in `Stdout` rather than `Stderr` because
        // bpaf treats `--help` as a global short-circuit that fires before it
        // decides `<name>` is unknown. Dispatching first shows an installed
        // extension's own `--help`; the reserved-name guard and a lookup miss
        // both return `None` and fall through to the unchanged behavior below.
        //
        // Gated here rather than inside the beta module, mirroring how the
        // `Commands::Beta` arm gates the beta subcommands before dispatching.
        // `Flox` is not initialized at this point, so read the flag from the
        // parsed config the same way that arm derives `Flox::features`. The
        // config also folds in `FLOX_FEATURES_BETA`, so the env var enables
        // dispatch too.
        #[allow(deprecated)]
        let beta_enabled = config.features.unwrap_or_default().beta;
        if beta_enabled
            && !matches!(parse_err, bpaf::ParseFailure::Completion(_))
            && let Some(exit) = beta::extensions::try_dispatch_external(
                &config.flox.data_dir,
                config.flox.disable_metrics,
            )
        {
            return exit;
        }
        match parse_err {
            bpaf::ParseFailure::Stdout(m, _) => {
                commands::display_help(m);
                return ExitCode::from(0);
            },
            bpaf::ParseFailure::Stderr(m) => {
                message::error(format!("{m:80}"));
                return ExitCode::from(1);
            },
            bpaf::ParseFailure::Completion(_) => {
                unreachable!("completion handled before telemetry")
            },
        }
    }

    // Errors handled above
    let FloxCli(args) = args.unwrap();

    let v2_subcommand = args.subcommand_name();

    // Runtime creates our SIGINT/Ctrl-C handler, so care must be taken to drop it last
    let runtime = tokio::runtime::Runtime::new().unwrap();

    let dispatch_start = Instant::now();
    let result = runtime.block_on(run(args, config.clone()));

    // Print errors; derive the exit code and the telemetry `error_kind`.
    let (code, error_kind): (u8, Option<&'static str>) = match &result {
        Ok(()) => (0, None),

        // Do not print any error for a controlled exit
        Err(e) if e.is::<Exit>() => (e.downcast_ref::<Exit>().unwrap().0, Some("controlled_exit")),

        Err(e) => {
            let kind = if let Some((message, kind)) = display_and_kind(e) {
                message::error(message);
                kind
            } else {
                // unknown errors are printed with an error trace
                let err_str = e
                    .chain()
                    .skip(1)
                    .fold(e.to_string(), |acc, cause| format!("{acc}: {cause}"));
                message::error(err_str);
                "uncategorized"
            };

            if matches!(e.backtrace().status(), BacktraceStatus::Captured) {
                eprintln!("{}", e.backtrace());
            }

            (1, Some(kind))
        },
    };

    // Emit the v2 `cli.command_completed`. The hub no-ops when no client was
    // installed (e.g. a bare `flox` invocation) or when `activate.rs` or
    // `develop.rs` already recorded the pre-exec completion before their
    // own `exec`.
    //
    // Recording is gated by `is_telemetry_flush_command` — see its doc.
    if !is_telemetry_flush_command(v2_subcommand)
        && let Err(err) = flox_events::EventsHub::global().record_command_completed(
            v2_subcommand.to_string(),
            LifecycleFields {
                exit_code: i32::from(code),
                duration_ms: Some(duration_to_ms(dispatch_start.elapsed())),
                error_kind: error_kind.map(String::from),
            },
        )
    {
        debug!(error = %err, "Failed to record v2 cli.command_completed event");
    }

    // Flush both telemetry pipelines from their on-disk buffers in a detached
    // child, so no network I/O blocks the shell prompt.
    commands::spawn_telemetry_if_due(&config, v2_subcommand);

    drop(_v2_events_guard);
    drop(_metrics_guard);
    drop(_sentry_guard);

    ExitCode::from(code)

    // drop(runtime) should implicitly be last
}

/// Display message and telemetry `error_kind` for a typed dispatch error;
/// `None` when the error has no typed match. The kinds are the strum-derived
/// namespaced variant slugs, so classification cannot drift from this ladder.
fn display_and_kind(e: &anyhow::Error) -> Option<(String, &'static str)> {
    e.downcast_ref::<NoEnvironmentError>()
        .map(|err| (err.to_string(), kind_of(err)))
        .or_else(|| {
            e.downcast_ref::<EnvironmentError>()
                .map(|err| (format_error(err), kind_of(err)))
        })
        .or_else(|| {
            e.downcast_ref::<ManagedEnvironmentError>()
                .map(|err| (format_managed_error(err), kind_of(err)))
        })
        .or_else(|| {
            e.downcast_ref::<RemoteEnvironmentError>()
                .map(|err| (format_remote_error(err), kind_of(err)))
        })
        .or_else(|| {
            e.downcast_ref::<EnvironmentSelectError>()
                .map(|err| (format_environment_select_error(err), kind_of(err)))
        })
        .or_else(|| {
            e.downcast_ref::<ServiceError>()
                .map(|err| (format_service_error(err), kind_of(err)))
        })
        .or_else(|| {
            // `Interrupted` is a struct, so it has no strum variant slug.
            e.downcast_ref::<Interrupted>()
                .map(|err| (err.to_string(), "interrupted"))
        })
}

/// The strum-derived namespaced variant slug for `e`.
fn kind_of<T>(e: &T) -> &'static str
where
    for<'a> &'a T: Into<&'static str>,
{
    e.into()
}

/// Fixed bash completion script that replaces bpaf's generated version.
///
/// Workaround for <https://github.com/pacak/bpaf/issues/440>.
///
/// bpaf's script does:
///   line="$1 --bpaf-complete-rev=8 ${COMP_WORDS[@]:1}"
///   source <( eval ${line})
///
/// The unquoted ${COMP_WORDS[@]:1} interpolation means special characters
/// in user input (unclosed quotes, backticks, etc.) are interpreted by eval.
///
/// Our version passes each COMP_WORD as a separate array element, avoiding
/// eval entirely. This correctly preserves word boundaries and handles all
/// special characters.
const BASH_COMPLETION_SCRIPT: &str = r#"_bpaf_dynamic_completion()
{
    local -a _args=("$1" "--bpaf-complete-rev=8" "${COMP_WORDS[@]:1}")
    source <( "${_args[@]}" )
}
complete -o nosort -F _bpaf_dynamic_completion flox
"#;

/// Error to exit without printing an error message. Carries the process exit
/// code as a `u8` (rather than an opaque [`ExitCode`]) so telemetry can
/// report the code the process actually exits with.
#[derive(Debug)]
struct Exit(u8);
impl Display for Exit {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        <Self as Debug>::fmt(self, f)
    }
}
impl std::error::Error for Exit {}

/// Sets `$USER` to match `euid`, resetting `$HOME` only for a stale `$USER`.
///
/// Files written by `sudo flox ...` / `su`,
/// may write into your user's home (instead of /root).
/// Resetting `$USER`/`$HOME` will solve that.
fn set_user() -> Result<()> {
    {
        let effective_uid = nix::unistd::geteuid();
        let user_var = env::var("USER").ok();
        let home_var = env::var_os("HOME");

        if let Some(effective_user) = nix::unistd::User::from_uid(nix::unistd::geteuid())? {
            if user_var.as_deref() != Some(effective_user.name.as_str()) {
                debug!(user_old = ?user_var, user = %effective_user.name, "Resetting USER environment variable");
                unsafe {
                    env::set_var("USER", effective_user.name);
                    // An unset USER does not imply that HOME is stale,
                    // but make sure HOME is set if it is missing.
                    if user_var.is_some() || home_var.is_none() {
                        env::set_var("HOME", effective_user.dir);
                    }
                }
            }
        } else {
            // Corporate LDAP environments rely on finding nss_ldap in
            // ld.so.cache *or* by configuring nscd to perform the LDAP
            // lookups instead. The Nix version of glibc has been modified
            // to disable ld.so.cache, so if nscd isn't configured to do
            // this then ldap access to the passwd map will not work.
            // Bottom line - don't abort or warn if we cannot find a passwd
            // entry for the euid, but do log it in debug output so that we can
            // diagnose whether it has contributed to user reported issues.
            debug!(euid = %effective_uid, user = ?user_var, "Unable to get passwd entry for USER and HOME check");
        };
        Ok(())
    }
}

#[cfg(test)]
mod set_user_tests {
    use super::*;

    fn check_user_home(user: Option<&str>, home: Option<&str>, reset_home: bool) {
        let effective_user = nix::unistd::User::from_uid(nix::unistd::geteuid())
            .unwrap()
            .unwrap();
        let expected_home = if reset_home {
            effective_user.dir.into_os_string()
        } else {
            home.expect("HOME must be set when it is preserved").into()
        };

        temp_env::with_vars([("USER", user), ("HOME", home)], || {
            set_user().unwrap();
            assert_eq!(
                (env::var("USER").unwrap(), env::var_os("HOME").unwrap()),
                (effective_user.name, expected_home)
            );
        });
    }

    #[test]
    fn unset_user_preserves_home() {
        check_user_home(None, Some("/flox-custom-home"), false);
    }

    #[test]
    fn matching_user_preserves_home() {
        let user = nix::unistd::User::from_uid(nix::unistd::geteuid())
            .unwrap()
            .unwrap();
        check_user_home(Some(&user.name), Some("/flox-custom-home"), false);
    }

    #[test]
    fn stale_user_resets_home() {
        check_user_home(Some("flox-stale-user"), Some("/flox-custom-home"), true);
    }

    #[test]
    fn unset_user_and_home_sets_home() {
        check_user_home(None, None, true);
    }
}

/// Avoid SIGPIPE from killing the process
///
/// SECURITY: This is safe because we are setting the signal handler to the default
fn reset_sigpipe() {
    unsafe {
        nix::libc::signal(nix::libc::SIGPIPE, nix::libc::SIG_DFL);
    }
}

#[cfg(test)]
mod error_kind_tests {
    use std::path::PathBuf;

    use super::*;

    #[test]
    fn kind_is_namespaced_variant_slug() {
        let err = anyhow::Error::from(EnvironmentError::ManifestNotFound);
        let (_, kind) = display_and_kind(&err).expect("typed error classifies");
        assert_eq!(kind, "environment.manifest_not_found");
    }

    #[test]
    fn no_environment_error_kind() {
        let err = anyhow::Error::from(NoEnvironmentError::CurrentDirectory);
        let (_, kind) = display_and_kind(&err).expect("typed error classifies");
        assert_eq!(kind, "no_environment.current_directory");
    }

    /// The derived kind is the outer variant: a wrapped `EnvironmentError`
    /// classifies as `env_select.environment_error`, not its inner variant.
    #[test]
    fn nested_environment_error_reports_outer_variant() {
        let inner = EnvironmentError::DotFloxNotFound(PathBuf::from("/tmp/project/.flox"));
        let err = anyhow::Error::from(EnvironmentSelectError::EnvironmentError(inner));
        let (_, kind) = display_and_kind(&err).expect("typed error classifies");
        assert_eq!(kind, "env_select.environment_error");
    }

    #[test]
    fn interrupted_classifies_with_original_message() {
        let err = anyhow::Error::from(Interrupted);
        let (message, kind) = display_and_kind(&err).expect("typed error classifies");
        assert_eq!(kind, "interrupted");
        assert_eq!(message, "user interrupted process");
    }

    #[test]
    fn untyped_error_has_no_kind_and_no_pii() {
        let err = anyhow::anyhow!("could not open /Users/alice/secret.toml");
        assert_eq!(display_and_kind(&err), None);
    }
}
