mod activate;
mod activation_state;
mod archive;
mod auth;
mod beta;
mod build;
mod check_for_upgrades;
mod containerize;
mod deactivate;
mod delete;
mod develop;
mod edit;
mod envs;
mod factory;
mod gc;
pub(crate) mod general;
mod generations;
mod hook_env;
mod include;
mod init;
mod install;
mod list;
mod lock_manifest;
mod publish;
mod publish_credentials;
mod pull;
mod push;
mod remote_sync;
mod run;
mod search;
mod send_telemetry;
pub use send_telemetry::{
    record_completed_and_spawn_if_due,
    spawn_if_due as spawn_telemetry_if_due,
};
mod services;
mod services_socket;
mod show;
mod unarchive;
mod uninstall;
mod upgrade;

use std::collections::HashMap;
use std::fmt::Display;
use std::path::PathBuf;
use std::str::FromStr;
use std::{env, fmt, mem};

use anyhow::{Context, Result, bail};
use bpaf::{Args, Bpaf, Doc, ParseFailure, Parser, ShellComp};
use flox_config::{Config, EnvironmentTrust, FLOX_DIR_NAME, TokenStorageMode};
use flox_core::data::environment_ref::{self, DEFAULT_NAME, RemoteEnvironmentRef};
use flox_core::floxhub::{DEFAULT_FLOXHUB_URL, Floxhub};
use flox_core::sentry::stop_sentry_reporting;
use flox_core::vars::FLOX_DISABLE_METRICS_VAR;
use flox_events::{EventKind, EventsHub};
use flox_manifest::interfaces::AsLatestSchema;
use flox_manifest::{Manifest, TypedOnly};
use flox_rust_sdk::flox::{AuthContext, FLOX_VERSION, Flox};
use flox_rust_sdk::models::env_registry;
use flox_rust_sdk::models::env_registry::{ENV_REGISTRY_FILENAME, EnvRegistry};
use flox_rust_sdk::models::environment::generations::GenerationId;
use flox_rust_sdk::models::environment::managed_environment::ManagedEnvironment;
use flox_rust_sdk::models::environment::remote_environment::RemoteEnvironment;
use flox_rust_sdk::models::environment::{
    ConcreteEnvironment,
    DOT_FLOX,
    DotFlox,
    Environment,
    EnvironmentError,
    ManagedPointer,
    UninitializedEnvironment,
    find_dot_flox,
    open_path,
};
use floxhub_client::{CredentialKind, PackageSystem};
use indoc::{formatdoc, indoc};
use tempfile::TempDir;
use thiserror::Error;
use toml_edit::visit_mut::VisitMut;
use toml_edit::{Item, KeyMut, Value};
use tracing::{debug, info};
use url::Url;
use xdg::BaseDirectories;

use self::envs::DisplayEnvironments;
use crate::commands::general::update_config;
use crate::utils::active_environments::{
    ActiveEnvironments,
    activated_environments,
    last_activated_environment,
};
use crate::utils::credential_store::{CredentialMigration, CredentialStores};
use crate::utils::dialog::{Dialog, Select};
use crate::utils::errors::display_chain;
use crate::utils::events::{build_events_client, resolve_invocation_id};
use crate::utils::init::init_floxhub_client;
use crate::utils::message;
use crate::utils::metrics::{AWSDatalakeConnection, Client, Hub, read_metrics_uuid};
use crate::utils::update_notifications::UpdateNotification;

pub(crate) const SHELL_COMPLETION_DIR: ShellComp = ShellComp::Dir { mask: None };
const SHELL_COMPLETION_FILE: ShellComp = ShellComp::File { mask: None };
const SHELL_COMPLETION_COMMAND: ShellComp = ShellComp::Raw {
    bash: r#"COMPREPLY=($(compgen -A command -- "${COMP_WORDS[$COMP_CWORD]}"))"#,
    zsh: "_command_names",
    fish: "",
    elvish: "",
};

static FLOX_DESCRIPTION: &'_ str = indoc! {"
    Flox is a virtual environment and package manager all in one.\n\n

    With Flox you create environments that layer and replace dependencies just where it matters,
    making them portable across the full software lifecycle."
};

/// Error for the commands that need the whole project rather than just the
/// environment, when the environment is linked to FloxHub. `action` is the
/// verb the caller is refusing, e.g. "build".
///
/// `flox pull --copy` without an `<OWNER>/<NAME>` argument converts a
/// ManagedEnvironment into a PathEnvironment in place.
pub(crate) fn needs_project_files_error(env: &ManagedEnvironment, action: &str) -> String {
    let pointer = env.pointer();
    formatdoc! {"
        Cannot {action} from an environment on FloxHub.

        A pushed or pulled environment cannot be assumed to have its project files.
        If this directory no longer needs to track FloxHub, disconnect it with:

          flox pull --copy -d '{dir}'

        The environment {owner}/{name} will remain available on FloxHub.",
        owner = pointer.owner,
        name = pointer.name,
        dir = env.parent_path().expect(".flox is not '/'").display(),
    }
}

fn vec_len<T>(x: Vec<T>) -> usize {
    Vec::len(&x)
}

fn vec_not_empty<T>(x: Vec<T>) -> bool {
    !x.is_empty()
}

#[derive(Bpaf, Clone, Copy, Debug)]
pub enum Verbosity {
    Verbose(
        /// Increase logging verbosity
        ///
        /// Invoke multiple times for increasing detail.
        #[bpaf(short('v'), long("verbose"), req_flag(()), many, map(vec_len))]
        usize,
    ),

    /// Silence logs except for errors
    #[bpaf(short, long)]
    Quiet,
}

impl Verbosity {
    pub fn to_i32(self) -> i32 {
        match self {
            Verbosity::Quiet => -1,
            Verbosity::Verbose(n) => n
                .try_into()
                .expect("If you passed -v enough times to overflow an i32, I'm impressed"),
        }
    }
}

/// Whether temporary files kept for diagnosis outlive the command:
/// `keep_tempdir` is set and debug or verbose logging is enabled.
/// Verbosity alone is not the opt-in.
pub fn retains_diagnostic_tempfiles(keep_tempdir: bool, debug: bool, verbosity: Verbosity) -> bool {
    keep_tempdir && (debug || matches!(verbosity, Verbosity::Verbose(1..)))
}

impl Default for Verbosity {
    fn default() -> Self {
        Verbosity::Verbose(0)
    }
}

#[derive(Bpaf)]
#[bpaf(
    options,
    descr(FLOX_DESCRIPTION),
    footer("Run 'man flox' for more details.")
)]
pub struct FloxCli(#[bpaf(external(flox_args))] pub FloxArgs);

/// Main flox args parser
///
/// This struct is used to parse the command line arguments
/// and allows to be composed with other parsers.
///
/// To parse the flox CLI, use [`FloxCli`] instead using [`flox_cli()`].
#[derive(Debug, Bpaf)]
#[bpaf(ignore_rustdoc)] // we don't want this struct to be interpreted as a group
pub struct FloxArgs {
    /// Verbose mode
    ///
    /// Invoke multiple times for increasing detail.
    #[bpaf(external, fallback(Default::default()))]
    pub verbosity: Verbosity,

    /// Debug mode
    #[bpaf(long, req_flag(()), many, map(vec_not_empty), hide)]
    pub debug: bool,

    /// Enable beta features for this invocation
    #[bpaf(long, hide)]
    pub beta: bool,

    /// Base URL of the FloxHub instance to target for this invocation
    #[bpaf(long, argument("URL"), optional)]
    pub floxhub_url: Option<Url>,

    /// Print the version of the program
    #[allow(dead_code)] // fake arg, `--version` is checked for separately (see [Version])
    #[bpaf(long, short('V'))]
    version: bool,

    #[bpaf(external(commands), optional)]
    command: Option<Commands>,
}

impl FloxArgs {
    /// The v2 wire subcommand name for this invocation; `"help"` when no
    /// subcommand was given.
    pub fn subcommand_name(&self) -> &'static str {
        self.command
            .as_ref()
            .map(Commands::subcommand_name)
            .unwrap_or("help")
    }
}

impl fmt::Debug for Commands {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Command")
    }
}

impl Commands {
    /// Subcommand name stamped onto v2 `cli.command_run` /
    /// `cli.command_completed` events.
    ///
    /// Each sub-enum owns its own [`Self::subcommand_name`] returning the
    /// full wire string; nested commands join as `parent::child` (see
    /// `services::start`, `generations::switch`, etc.).
    pub fn subcommand_name(&self) -> &'static str {
        match self {
            Commands::Help(_) => "help",
            Commands::Manage(c) => c.subcommand_name(),
            Commands::Use(c) => c.subcommand_name(),
            Commands::Discover(c) => c.subcommand_name(),
            Commands::Modify(c) => c.subcommand_name(),
            Commands::Share(c) => c.subcommand_name(),
            Commands::Admin(c) => c.subcommand_name(),
            Commands::Internal(c) => c.subcommand_name(),
            Commands::Beta(c) => c.subcommand_name(),
            // Hidden operator command group; the legacy pipeline emitted no
            // metric for it, so the bare parent name is sufficient here.
            Commands::Factory(_) => "factory",
        }
    }
}

/// Ctrl-C ended the dispatch before it completed. Classified as
/// `interrupted` by the telemetry emit in `main.rs`.
#[derive(Debug, Error)]
#[error("user interrupted process")]
pub struct Interrupted;

impl FloxArgs {
    /// Initialize the command line by creating an initial FloxBuilder
    pub async fn handle(self, config: Config) -> Result<()> {
        // Sentry was initialized with the device ID that this command deletes,
        // and a span of the command would be reported under that ID.
        // Unbind before the handler's span starts; see `is_telemetry_reset_command`.
        if self
            .command
            .as_ref()
            .is_some_and(|command| is_telemetry_reset_command(command.subcommand_name()))
        {
            stop_sentry_reporting();
        }

        // ensure xdg dirs exist
        tokio::fs::create_dir_all(&config.flox.config_dir).await?;
        tokio::fs::create_dir_all(&config.flox.data_dir).await?;
        let flox_dirs = BaseDirectories::with_prefix(FLOX_DIR_NAME);
        // runtime_dir is used for socket paths,
        // so we have to try to keep it short.
        // See comment on services_socket_path for more
        let runtime_dir = match flox_dirs.get_runtime_directory() {
            Ok(runtime_dir) => runtime_dir.to_path_buf(),
            Err(_) => config.flox.cache_dir.join("run"),
        };
        tokio::fs::create_dir_all(&runtime_dir).await?;

        // prepare a temp dir for the run:
        let process_dir = config.flox.cache_dir.join("process");
        tokio::fs::create_dir_all(&process_dir).await?;

        // `temp_dir` will automatically be removed from disk when the function returns
        let temp_dir = TempDir::new_in(process_dir)?;

        let update_channel = config.flox.installer_channel.clone();

        // Given no command, skip initialization and print welcome message
        if self.command.is_none() {
            let envs = env_registry::read_environment_registry(
                config.flox.data_dir.join(ENV_REGISTRY_FILENAME),
            )?
            .unwrap_or_default();
            let active_environments = activated_environments();
            print_welcome_message(envs, active_environments);
            let update_prompted = UpdateNotification::check_for_and_print_update_notification(
                &config.flox.cache_dir,
                &update_channel,
            )
            .await;
            if update_prompted
                && let Some(mut events_client) = build_events_client(
                    &config,
                    resolve_invocation_id(),
                    // This path runs before any credential is resolved, and
                    // the event carries none: `AuthContext::default` is
                    // the not-logged-in credential, already resolved.
                    &AuthContext::default(),
                    None,
                )
                .await
                && let Err(err) = events_client.record_event(EventKind::CliUpdatePrompted {})
            {
                debug!(error = %err, "Failed to record v2 cli.update_prompted event");
            }
            return Ok(());
        }

        let cache_dir = config.flox.cache_dir.clone();

        let check_for_update_handle = {
            let update_channel = update_channel.clone();
            tokio::spawn(async move {
                UpdateNotification::check_for_update(cache_dir, &update_channel).await
            })
        };

        if !config.flox.disable_metrics {
            debug!("Metrics collection enabled");

            let connection = AWSDatalakeConnection::default();
            let client = Client::new_with_config(&config, connection)?;
            Hub::global().set_client(client);
        } else {
            debug!("Metrics collection disabled");
            unsafe {
                env::set_var(FLOX_DISABLE_METRICS_VAR, "true");
            }
        }

        // Explicit floxhub_url override via CLI flag, on top of config.
        let floxhub_url = self
            .floxhub_url
            .as_ref()
            .or(config.flox.floxhub_url.as_ref())
            .unwrap_or_else(|| &DEFAULT_FLOXHUB_URL)
            .clone();

        let api_url_override = config.flox.catalog_url.clone();

        // Explicit git-endpoint override, for testing against a local FloxHub.
        let git_url_override = if let Ok(env_set_host) = std::env::var("_FLOX_FLOXHUB_GIT_URL") {
            if !self.is_program_invoked() {
                message::warning(formatdoc! {"
                    Using {env_set_host} as the FloxHub git endpoint.
                    '$_FLOX_FLOXHUB_GIT_URL' overrides the git endpoint and is intended for testing only.
                "});
            }
            Some(Url::parse(&env_set_host)?)
        } else {
            None
        };

        let floxhub = Floxhub::new(floxhub_url, api_url_override, git_url_override)?;

        // Share one auth context across warnings, requests, and telemetry.
        // Program-invoked commands must never access the keyring, and
        // Kerberos must not migrate an unrelated token left in configuration.
        let stores = CredentialStores::new(
            floxhub.base_url(),
            &config.flox.config_dir,
            &config.flox.cache_dir,
        );
        let authn_mode = config.effective_authn_mode(&floxhub);
        let uses_token_auth = matches!(authn_mode, flox_config::AuthnMode::Token);
        let should_store_credentials = uses_token_auth && !self.is_program_invoked();
        let credential = if should_store_credentials {
            let resolved = stores.resolve(&config);
            match resolved.migration {
                Some(CredentialMigration::Migrated) => message::info(
                    "Moved your FloxHub credential from plain text into your system keyring.",
                ),
                Some(CredentialMigration::PlaintextRemains) => message::warning(indoc! {"
                    Stored your credential in the system keyring.
                    The plain-text copy in flox.toml could not be removed.
                    Remove 'floxhub_token' from flox.toml so it does not shadow the keyring."}),
                None => {},
            }
            resolved.context
        } else {
            auth_context_from_config(&config, &authn_mode)
        };

        self.warn_if_logged_out(&config, &credential);

        let invocation_id = resolve_invocation_id();

        let metrics_device_uuid = (!config.flox.disable_metrics)
            .then(|| read_metrics_uuid(&config).ok())
            .flatten();

        let floxhub_client = init_floxhub_client(
            floxhub.api_url_str(),
            credential.clone(),
            metrics_device_uuid,
            invocation_id,
        )?;

        // Program-invoked commands must not gain a telemetry-only network
        // dependency. Their credential type still reflects an explicitly
        // configured token, but opaque-token subjects remain absent.
        let events_floxhub_client = (!self.is_program_invoked()).then_some(&floxhub_client);
        if let Some(events_client) =
            build_events_client(&config, invocation_id, &credential, events_floxhub_client).await
        {
            EventsHub::global().set_client(events_client);
        }

        // Emit the v2 `cli.command_run` once at dispatch start. The matching
        // `cli.command_completed` is emitted when the dispatch finishes (or by
        // `activate` before it replaces the process); the hub deduplicates.
        //
        // "Dispatch start" sits after credential resolution and best-effort
        // PAT/SAT subject resolution so the event carries `auth_subject` and
        // `credential_type`. The cost: an invocation that dies upstream — on
        // fallible FloxHub setup, killed while credential resolution waits on an OS
        // keyring unlock, or killed during credential resolution (e.g.
        // kerberos ticket I/O) — records neither `cli.command_run` nor the
        // matching `cli.command_completed` (no client installs, so the
        // invocation is invisible to v2 telemetry). Accepted: such an
        // invocation errors out or is aborted before doing any work.
        let v2_subcommand: &'static str = self
            .command
            .as_ref()
            .map(Commands::subcommand_name)
            .unwrap_or("help");
        // Recording is gated by `is_telemetry_flush_command` and
        // `is_telemetry_reset_command` — see their docs.
        if !is_telemetry_flush_command(v2_subcommand)
            && !is_telemetry_reset_command(v2_subcommand)
            && let Err(err) = EventsHub::global().record_command_run(v2_subcommand.to_string())
        {
            debug!(error = %err, "Failed to record v2 cli.command_run event");
        }

        // we already make sure $USER corresponds to **euid** earlier on in the process.
        let system_user_name =
            std::env::var("USER").context("could not determine username from $USER")?;
        let system_hostname = sys_info::hostname().context("could not determine hostname")?;
        let argv = std::env::args().collect();

        let retain_tempfiles = retains_diagnostic_tempfiles(
            config.flox.keep_tempdir.unwrap_or_default(),
            self.debug,
            self.verbosity,
        );

        let system = flox_system(env::var(FLOX_SYSTEM_OVERRIDE_VAR).ok().as_deref())?;

        let flox = Flox {
            cache_dir: config.flox.cache_dir.clone(),
            data_dir: config.flox.data_dir.clone(),
            state_dir: config.flox.state_dir.clone(),
            config_dir: config.flox.config_dir.clone(),
            runtime_dir,
            temp_dir: temp_dir.path().to_path_buf(),
            system,
            system_user_name,
            system_hostname,
            argv,
            auth_context: credential,
            floxhub,
            floxhub_client,
            remote_sync: config.flox.remote_sync,
            installable_locker: Default::default(),
            #[allow(deprecated, reason = "This should be the only internal use")]
            features: {
                let mut features = config.features.unwrap_or_default();
                // `--beta` enables beta features for this invocation only; it can
                // only turn the flag on, never off.
                features.beta = features.beta || self.beta;
                features
            },
            verbosity: self.verbosity.to_i32(),
            retain_diagnostic_tempfiles: retain_tempfiles,
            metrics_device_uuid,
            default_systems_memo: Default::default(),
        };
        debug!(
            configured = ?flox.features,
            "feature flags"
        );

        let signal_handler = async { tokio::signal::ctrl_c().await.unwrap() };

        let cli_worker = async move {
            // command handled above
            let result = match self.command.unwrap() {
                Commands::Help(group) => {
                    group.handle();
                    Ok(())
                },
                Commands::Manage(args) => args.handle(flox).await,
                Commands::Use(args) => args.handle(config, flox).await,
                Commands::Discover(args) => args.handle(config, flox).await,
                Commands::Modify(args) => args.handle(config, flox).await,
                Commands::Share(args) => args.handle(config, flox).await,
                Commands::Admin(args) => args.handle(config, flox).await,
                Commands::Internal(args) => args.handle(config, flox).await,
                Commands::Beta(args) => {
                    if !flox.features.beta {
                        bail!(indoc! {"
                        Enable beta features to run this command:
                          flox config --set features.beta true"});
                    }
                    args.handle(flox).await
                },
                Commands::Factory(args) => args.handle(flox).await,
            };

            // This will print the update notification after output from a successful
            // command but before an error is printed for an unsuccessful command.
            // That's a bit weird,
            // but I'm not sure it's worth a refactor.
            match check_for_update_handle.await {
                Ok(update_notification) => {
                    if UpdateNotification::handle_update_result(
                        update_notification,
                        &update_channel,
                    ) && let Err(err) =
                        EventsHub::global().record_event(EventKind::CliUpdatePrompted {})
                    {
                        debug!(error = %err, "Failed to record v2 cli.update_prompted event");
                    }
                },
                Err(e) => debug!("Failed to check for CLI update: {}", display_chain(&e)),
            }

            result
        };

        // Wait for either an interrupting signal or completion of the cli work
        let result = tokio::task::LocalSet::new()
            .run_until(async {
                tokio::select! {
                    _ = tokio::task::spawn_local(signal_handler) => {
                        // TODO:
                        // For now we rely on subprocesses to inherit `flox` process group
                        // and thus being sent ctrl_c signals in sync with flox itself.
                        // If we do need more control here,
                        // we can find process children and propagate signals manually.
                        Err(Interrupted.into())
                    }
                    result = tokio::task::spawn_local(cli_worker) => result?
                }
            })
            .await;

        // Remove tempdirs
        if retain_tempfiles {
            debug!(temp_dir = ?temp_dir.path(), "leaving process tempdir in place");
            let _ = temp_dir.keep();
        } else {
            debug!(temp_dir = ?temp_dir.path(), "removing process tempdir");
            drop(temp_dir);
        }

        result
    }

    /// Whether another program, not a user at a terminal, runs this
    /// invocation, and reads only its stdout and exit status. Such a command
    /// does no keyring access, prints no advisory messages, and adds no
    /// telemetry-only network dependency; the next user-invoked command
    /// surfaces what was skipped.
    ///
    /// - `flox hook-env`: the shell prompt hook runs it on every prompt
    ///   inside a command substitution that captures only stdout, so anything
    ///   the preamble printed to stderr would appear above every prompt.
    /// - `flox deactivate`: it hands the deactivation off to that hook, and
    ///   in `--print-script` mode the emitted script invokes it, so the same
    ///   messages would appear once more on the way out.
    /// - `flox publish-credentials`: `nix copy` runs it as an AWS
    ///   `credential_process` once per S3 request, so a keyring prompt or a
    ///   telemetry request would delay every upload request.
    fn is_program_invoked(&self) -> bool {
        matches!(
            self.command,
            Some(Commands::Internal(InternalCommands::HookEnv(_)))
                | Some(Commands::Use(UseCommands::Deactivate(_)))
                | Some(Commands::Internal(InternalCommands::PublishCredentials(_)))
        )
    }

    /// Remind a user who is not logged in — no credential, or one whose `exp`
    /// claim has passed — to run 'flox auth login'. The reminder is suppressed
    /// for `flox auth`, `push`, and `publish` subcommands, program-invoked
    /// commands (see [Self::is_program_invoked]), activations the prompt hook
    /// launches, invocations nested inside an activation, and when the
    /// `auth_notifications` config key is set to `false`.
    ///
    /// The credential is not consumed when the configured authn mode does not
    /// use it (e.g. Kerberos), so warning about its state never happens there.
    ///
    /// For program-invoked commands the state is reported by the next
    /// user-invoked command instead.
    ///
    /// No credential can be rejected locally: a `flox_pat_` token is opaque by
    /// design, and any other string may be an issuer's opaque access token, so
    /// both count as logged in until the server says otherwise. Expiry is only
    /// known locally for a token carrying the `exp` claim.
    ///
    /// This asks [AuthContext] rather than the credential itself, so a
    /// deferred credential is not read just to decide whether to print a
    /// reminder. The answer then comes from a record an earlier invocation
    /// wrote, and a record that disagrees with the keyring misses or invents
    /// one reminder.
    fn warn_if_logged_out(&self, config: &Config, credential: &AuthContext) {
        if credential.is_unauthenticated() {
            // These commands report authentication state themselves or require
            // authentication, so the startup reminder would be redundant.
            let reports_auth = matches!(
                self.command,
                Some(Commands::Admin(AdminCommands::Auth(_)))
                    | Some(Commands::Share(
                        ShareCommands::Push(_)
                            | ShareCommands::Publish(_)
                            | ShareCommands::Archive(_)
                            | ShareCommands::Unarchive(_)
                    ))
            );
            // The outermost activation surfaces the reminder; any `flox`
            // invocation already running inside an activation — a nested
            // `flox activate`, or a command in an
            // activated shell whose rc re-activates an environment — stays
            // quiet. Activations export `_FLOX_ACTIVE_ENVIRONMENTS` into the
            // shell, including in-place `eval "$(flox activate)"` ones, so
            // it is a reliable signal even across the parent shell.
            let nested = activated_environments().last_active().is_some();
            // An activation the prompt hook launches on entering a directory
            // stays quiet as well, whether or not an environment is already
            // active, as in a shell set up with `flox activate print-hook`.
            let launched_by_hook = matches!(
                &self.command,
                Some(Commands::Use(UseCommands::Activate(activate))) if activate.launched_by_hook()
            );
            let quieted = !config.flox.auth_notifications.unwrap_or(true);
            if !reports_auth
                && !self.is_program_invoked()
                && !nested
                && !launched_by_hook
                && !quieted
            {
                message::warning(
                    "You are not logged in to FloxHub. Run 'flox auth login' to log in.",
                );
            }
        }
    }
}

/// Hidden override for [Flox::system], for recording catalog mocks.
/// Every command reads it, so it is not scoped to mock recording.
///
/// `flox.system` is otherwise the compile-time `NIX_TARGET_SYSTEM`, so one host
/// cannot record the per-system resolve responses a mock replays. Setting this
/// to another catalog system makes `flox` request that system instead; commands
/// that then need to build or fetch for it fail, after the resolve is recorded.
const FLOX_SYSTEM_OVERRIDE_VAR: &str = "_FLOX_SYSTEM";

/// Returns the system `flox` resolves for: the validated `override_value`
/// (the contents of [FLOX_SYSTEM_OVERRIDE_VAR]) if there is one, otherwise
/// the compile-time native system.
///
/// A set but unsupported value is an error rather than a fallback, so a typo
/// cannot record a mock for the wrong system.
fn flox_system(override_value: Option<&str>) -> Result<String> {
    let Some(value) = override_value else {
        return Ok(env!("NIX_TARGET_SYSTEM").to_string());
    };
    match PackageSystem::from_str(value) {
        Ok(PackageSystem::Invalid) | Err(_) => bail!(
            "'{value}' is not a valid {FLOX_SYSTEM_OVERRIDE_VAR}; expected 'aarch64-darwin', 'aarch64-linux', 'x86_64-darwin' or 'x86_64-linux'."
        ),
        Ok(system) => {
            debug!(%system, "using {FLOX_SYSTEM_OVERRIDE_VAR} as the system");
            Ok(system.to_string())
        },
    }
}

/// The credential named by the already-merged config and the effective
/// authn mode.
///
/// Kerberos ignores the FloxHub token entirely and resolves a principal from
/// the ccache instead; every other mode routes the merged `floxhub_token` by
/// its form (see [AuthContext::new_from_token]). An empty token is treated as
/// absent — an explicit empty `FLOX_FLOXHUB_TOKEN` masks saved credentials for
/// one invocation.
///
/// Only Kerberos is deferred here. A token is already in hand — the merge read
/// it from the environment or a config file — so there is nothing to defer;
/// the keyring is the expensive case and it is handled by
/// [CredentialStores::resolve].
fn auth_context_from_config(config: &Config, authn_mode: &flox_config::AuthnMode) -> AuthContext {
    if let flox_config::AuthnMode::Kerberos = authn_mode {
        return AuthContext::new_kerberos();
    }
    AuthContext::new_from_token(
        config
            .flox
            .floxhub_token
            .as_deref()
            .filter(|token| !token.is_empty()),
    )
}

/// Print general welcome message with short usage instructions
/// and give hints for creating and activating environments.
/// List active environments if any are active.
fn print_welcome_message(envs: EnvRegistry, active_environments: ActiveEnvironments) {
    let welcome_message = {
        let version = FLOX_VERSION.to_string();
        formatdoc! {r#"
            flox version {version}

            Usage: flox OPTIONS (init|activate|search|install|...) [--help]

            Use 'flox --help' for full list of commands and more information
        "#}
    };

    message::plain(welcome_message);

    // print trailer message
    // - if no environments are known to Flox yet, hint at creating one
    // - if no environments are active, hint at activating one
    // - if environments are active, list them

    if envs.entries.is_empty() {
        message::plain("First time? Create an environment with 'flox init'\n");
        return;
    }

    if active_environments.last_active().is_none() {
        message::plain("No active environments. Use 'flox envs' to list all environments.\n");
    } else {
        message::created("Active environments:");
        // No `Flox` exists yet on this bare-command path (it runs before
        // `FloxArgs::handle` builds one for a dispatched subcommand), so
        // this list shows no descriptions -- accepted rather than
        // threading an `Option<&Flox>` through the shared display type.
        let envs = indent::indent_all_by(
            2,
            DisplayEnvironments::without_descriptions(active_environments.iter(), true).to_string(),
        );
        // We should use message::plain once bold formatting is fixed in
        // tracing-subscriber
        // https://github.com/tokio-rs/tracing/issues/3369
        eprintln!("{envs}");
    }
}

#[allow(clippy::large_enum_variant)] // there's only a single instance of this enum
#[derive(Bpaf, Clone)]
enum Commands {
    /// Prints help information
    #[bpaf(command, hide)]
    Help(#[bpaf(external(help))] Help),

    Manage(#[bpaf(external(manage_commands))] ManageCommands),
    Use(#[bpaf(external(use_commands))] UseCommands),
    Discover(#[bpaf(external(discover_commands))] DiscoverCommands),
    Modify(#[bpaf(external(modify_commands))] ModifyCommands),
    Share(#[bpaf(external(share_commands))] ShareCommands),
    Admin(#[bpaf(external(admin_commands))] AdminCommands),

    Internal(#[bpaf(external(internal_commands))] InternalCommands),

    Beta(#[bpaf(external(beta::beta_commands))] beta::BetaCommands),

    /// Flox Factory operator commands (hidden; see operator runbook)
    #[bpaf(command, hide, fallback_to_usage)]
    Factory(#[bpaf(external(factory::factory_commands))] factory::FactoryCommands),
}

#[derive(Debug, Bpaf, Clone)]
struct Help {
    /// Command to show help for
    #[bpaf(positional("cmd"))]
    cmd: Option<String>,
}

/// Render generated help consistently for flags, bare groups, and help commands.
pub fn display_help(doc: &Doc) {
    print!("{doc:80}");
}

/// Force `--help` output for `flox` with a given command
pub fn display_command_help(cmd: Option<String>) {
    // `flox run` uses an unconditional catchall that consumes `--help`, so
    // running `flox_cli().run_inner(["run", "--help"])` would parse OK and
    // hit the `unreachable!()` arm below — a panic. Route to the hand-written
    // synopsis instead.
    if cmd.as_deref() == Some("run") {
        run::print_help();
        return;
    }

    let mut args = Vec::from_iter(cmd.as_deref());
    args.push("--help");

    match flox_cli().run_inner(Args::from(&*args).set_name("flox")) {
        Ok(_) => unreachable!(),
        Err(ParseFailure::Completion(comp)) => print!("{comp:80}"),
        Err(ParseFailure::Stdout(doc, _)) => display_help(&doc),
        Err(ParseFailure::Stderr(err)) => message::error(err),
    }
}
impl Help {
    fn handle(self) {
        display_command_help(self.cmd);
    }
}

/// Manage environments
#[derive(Bpaf, Clone)]
enum ManageCommands {
    /// Create an environment in the current directory
    #[bpaf(
        command,
        long("create"),
        footer("Run 'man flox-init' for more details.")
    )]
    Init(#[bpaf(external(init::init))] init::Init),

    /// Show active and available environments
    #[bpaf(command, footer("Run 'man flox-envs' for more details."))]
    Envs(#[bpaf(external(envs::envs))] envs::Envs),

    /// Delete an environment
    #[bpaf(
        command,
        long("destroy"),
        footer("Run 'man flox-delete' for more details.")
    )]
    Delete(#[bpaf(external(delete::delete))] delete::Delete),
}

impl ManageCommands {
    async fn handle(self, flox: Flox) -> Result<()> {
        match self {
            ManageCommands::Init(args) => args.handle(flox).await?,
            ManageCommands::Envs(args) => args.handle(flox)?,
            ManageCommands::Delete(args) => args.handle(flox).await?,
        }
        Ok(())
    }

    fn subcommand_name(&self) -> &'static str {
        match self {
            ManageCommands::Init(_) => "init",
            ManageCommands::Envs(_) => "envs",
            ManageCommands::Delete(_) => "delete",
        }
    }
}

/// Use environments
#[derive(Bpaf, Clone)]
enum UseCommands {
    /// Enter the environment, run 'flox deactivate' to leave
    #[bpaf(
        command,
        header(indoc! {"
            When called with no arguments 'flox activate' will look for a '.flox' directory
            in the current directory. Calling 'flox activate' in your home directory will
            activate a default environment. Environments in other directories and FloxHub
            environments are activated with the '-d' and '-r' flags respectively.
        "}),
        footer("Run 'man flox-activate' for more details.")
    )]
    Activate(#[bpaf(external(activate::activate))] activate::Activate),

    /// Enter a development shell for a Nix expression build
    #[bpaf(command, footer("Run 'man flox-develop' for more details."))]
    Develop(#[bpaf(external(develop::develop))] develop::Develop),

    /// Deactivate the current environment
    #[bpaf(command, long("exit"))]
    Deactivate(#[bpaf(external(deactivate::deactivate))] deactivate::Deactivate),

    /// Run a command from a Flox Catalog package
    #[bpaf(command, footer("Run 'man flox-run' for more details."))]
    Run(#[bpaf(external(run::run))] run::Run),

    /// Manage services in an environment
    #[bpaf(command, long("service"), fallback_to_usage)]
    Services(#[bpaf(external(services::services_commands))] services::ServicesCommands),
}

impl UseCommands {
    async fn handle(self, config: Config, flox: Flox) -> Result<()> {
        match self {
            UseCommands::Activate(args) => args.handle(config, flox).await,
            UseCommands::Develop(args) => args.handle(&config, flox).await,
            UseCommands::Deactivate(args) => args.handle(config, flox),
            UseCommands::Run(args) => args.handle(config, flox).await,
            UseCommands::Services(args) => args.handle(config, flox).await,
        }
    }

    fn subcommand_name(&self) -> &'static str {
        match self {
            UseCommands::Activate(args) => args.subcommand_name(),
            UseCommands::Develop(args) => args.subcommand_name(),
            UseCommands::Deactivate(_) => "deactivate",
            UseCommands::Run(_) => "run",
            UseCommands::Services(sub) => sub.subcommand_name(),
        }
    }
}

/// Discover packages
#[derive(Bpaf, Clone)]
enum DiscoverCommands {
    /// Search for system or library packages to install
    #[bpaf(command, footer("Run 'man flox-search' for more details."))]
    Search(#[bpaf(external(search::search))] search::Search),

    /// Show details about a single package
    #[bpaf(command, long("show"), footer("Run 'man flox-show' for more details."))]
    Show(#[bpaf(external(show::show))] show::Show),
}

impl DiscoverCommands {
    async fn handle(self, config: Config, flox: Flox) -> Result<()> {
        match self {
            DiscoverCommands::Search(args) => args.handle(config, flox).await?,
            DiscoverCommands::Show(args) => args.handle(flox).await?,
        }
        Ok(())
    }

    fn subcommand_name(&self) -> &'static str {
        match self {
            DiscoverCommands::Search(_) => "search",
            DiscoverCommands::Show(_) => "show",
        }
    }
}

/// Modify environments
#[derive(Bpaf, Clone)]
enum ModifyCommands {
    /// Install packages into an environment
    #[bpaf(
        command,
        short('i'),
        footer("Run 'man flox-install' for more details.")
    )]
    Install(#[bpaf(external(install::install))] install::Install),

    /// List packages installed in an environment
    #[bpaf(
        command,
        long("list"),
        short('l'),
        footer("Run 'man flox-list' for more details.")
    )]
    List(#[bpaf(external(list::list))] list::List),

    /// Edit declarative environment configuration file
    #[bpaf(command, footer("Run 'man flox-edit' for more details."))]
    Edit(#[bpaf(external(edit::edit))] edit::Edit),

    /// Compose environments together
    #[bpaf(command, fallback_to_usage)]
    Include(#[bpaf(external(include::include_commands))] include::IncludeCommands),

    /// Upgrade packages in an environment
    #[bpaf(command, long("update"), footer("Run 'man flox-upgrade' for more details."), header(indoc! {"
        When no arguments are specified,
        all packages in the environment are upgraded if possible.
        A package is upgraded if its version, build configuration,
        or dependency graph changes.\n\n

        Packages to upgrade can be specified by group name.
        Packages without a specified pkg-group in the manifest
        are placed in a group named 'toplevel'.
        The packages in that group can be upgraded without updating any other groups
        by passing 'toplevel' as the group name.\n\n

        A single package can only be specified to upgrade by ID
        if it is not in a group with any other packages.
    "}))]
    Upgrade(#[bpaf(external(upgrade::upgrade))] upgrade::Upgrade),

    /// Uninstall installed packages from an environment
    #[bpaf(
        command,
        long("remove"),
        long("rm"),
        footer("Run 'man flox-uninstall' for more details.")
    )]
    Uninstall(#[bpaf(external(uninstall::uninstall))] uninstall::Uninstall),

    /// Version control for environments pushed to FloxHub
    #[bpaf(command, long("generations"), long("generation"), fallback_to_usage)]
    Generations(
        #[bpaf(external(generations::generations_commands))] generations::GenerationsCommands,
    ),
}

impl ModifyCommands {
    async fn handle(self, config: Config, flox: Flox) -> Result<()> {
        match self {
            ModifyCommands::Install(args) => args.handle(flox).await?,
            ModifyCommands::List(args) => args.handle(config, flox).await?,
            ModifyCommands::Edit(args) => args.handle(flox).await?,
            ModifyCommands::Include(args) => args.handle(flox).await?,
            ModifyCommands::Upgrade(args) => args.handle(flox).await?,
            ModifyCommands::Uninstall(args) => args.handle(flox).await?,
            ModifyCommands::Generations(args) => args.handle(config, flox).await?,
        }
        Ok(())
    }

    fn subcommand_name(&self) -> &'static str {
        match self {
            ModifyCommands::Install(_) => "install",
            ModifyCommands::List(_) => "list",
            ModifyCommands::Edit(_) => "edit",
            ModifyCommands::Include(sub) => sub.subcommand_name(),
            ModifyCommands::Upgrade(_) => "upgrade",
            ModifyCommands::Uninstall(_) => "uninstall",
            ModifyCommands::Generations(sub) => sub.subcommand_name(),
        }
    }
}

/// Share with others
#[derive(Bpaf, Clone)]
enum ShareCommands {
    /// Build packages for Flox
    #[bpaf(
        command,
        header(indoc!{"Build packages from the manifest's 'build' table, Nix
                       expression files in '.flox/pkgs/', or run 'clean'
                       subcommand if specified."}),
        footer("Run 'man flox-build' for more details.")
    )]
    Build(#[bpaf(external(build::build))] build::Build),

    /// Publish packages for Flox
    #[bpaf(
        command,
        header(indoc!{"Publish the specified `<package>` from the environment in `<path>`, uploading
                       artifact metadata and copying the artifacts so that it is available in the
                       Flox Catalog."}),
        footer("Run 'man flox-publish' for more details.")
    )]
    Publish(#[bpaf(external(publish::publish))] publish::Publish),

    /// Archive a package so that it can no longer be installed by name
    #[bpaf(
        command,
        hide,
        header(indoc!{"Archive `<catalog>/<package>`, hiding it from search and stopping it from
                       being installed by name. Environments that already pin it keep working."}),
        footer("Run 'man flox-archive' for more details.")
    )]
    Archive(#[bpaf(external(archive::archive))] archive::Archive),

    /// Unarchive a package so that it can be installed by name again
    #[bpaf(command, hide, footer("Run 'man flox-unarchive' for more details."))]
    Unarchive(#[bpaf(external(unarchive::unarchive))] unarchive::Unarchive),

    /// Send an environment to FloxHub
    #[bpaf(command, footer("Run 'man flox-push' for more details."))]
    Push(#[bpaf(external(push::push))] push::Push),

    /// Pull an environment from FloxHub
    #[bpaf(command, footer("Run 'man flox-pull' for more details."))]
    Pull(#[bpaf(external(pull::pull))] pull::Pull),

    /// Containerize an environment
    #[bpaf(command, footer("Run 'man flox-containerize' for more details."))]
    Containerize(#[bpaf(external(containerize::containerize))] containerize::Containerize),
}

impl ShareCommands {
    async fn handle(self, config: Config, flox: Flox) -> Result<()> {
        match self {
            ShareCommands::Build(args) => args.handle(&config, flox).await?,
            ShareCommands::Publish(args) => args.handle(config, flox).await?,
            ShareCommands::Archive(args) => args.handle(flox).await?,
            ShareCommands::Unarchive(args) => args.handle(flox).await?,
            ShareCommands::Push(args) => args.handle(flox).await?,
            ShareCommands::Pull(args) => args.handle(flox).await?,
            ShareCommands::Containerize(args) => args.handle(flox).await?,
        }
        Ok(())
    }

    fn subcommand_name(&self) -> &'static str {
        match self {
            ShareCommands::Build(args) => args.subcommand_name(),
            ShareCommands::Publish(_) => "publish",
            ShareCommands::Archive(_) => "archive",
            ShareCommands::Unarchive(_) => "unarchive",
            ShareCommands::Push(_) => "push",
            ShareCommands::Pull(_) => "pull",
            ShareCommands::Containerize(_) => "containerize",
        }
    }
}

/// Administration
#[derive(Bpaf, Clone)]
enum AdminCommands {
    /// FloxHub authentication commands
    #[bpaf(
        command,
        fallback_to_usage,
        footer("Run 'man flox-auth' for more details.")
    )]
    Auth(#[bpaf(external(auth::auth))] auth::Auth),

    /// View and set configuration options
    #[bpaf(command, footer("Run 'man flox-config' for more details."))]
    Config(#[bpaf(external(general::config_args))] general::ConfigArgs),

    /// Garbage collects any data for deleted environments.
    #[bpaf(
        command,
        header(
            "This both deletes data managed by Flox and runs garbage collection on the Nix store."
        ),
        footer("Run 'man flox-gc' for more details.")
    )]
    Gc(#[bpaf(external(gc::gc))] gc::Gc),
}

impl AdminCommands {
    async fn handle(self, config: Config, flox: Flox) -> Result<()> {
        match self {
            AdminCommands::Auth(args) => args.handle(config, flox).await?,
            AdminCommands::Config(args) => args.handle(config, flox).await?,
            AdminCommands::Gc(args) => args.handle(flox)?,
        }
        Ok(())
    }

    /// The `Auth` arm emits `"auth2"` (not `"auth"`) to preserve the
    /// downstream classifier that keys off `subcommand == "auth2"`
    /// with `exit_code == 0`. The legacy `auth.rs:251` already wrote
    /// `"auth2"` on the wire; mirroring it here keeps the consumer
    /// contract intact post-cutover.
    fn subcommand_name(&self) -> &'static str {
        match self {
            AdminCommands::Auth(_) => "auth2",
            AdminCommands::Config(_) => "config",
            AdminCommands::Gc(_) => "gc",
        }
    }
}

/// Internal commands that aren't documented or supported for public use.
#[allow(clippy::large_enum_variant)]
#[derive(Bpaf, Clone)]
#[bpaf(hide)]
enum InternalCommands {
    /// Delete the telemetry device ID, the unsent telemetry events and the send-telemetry log
    #[bpaf(command("reset-metrics"), hide)]
    ResetMetrics(#[bpaf(external(general::reset_metrics))] general::ResetMetrics),

    /// Lock a manifest file
    #[bpaf(command, hide)]
    LockManifest(#[bpaf(external(lock_manifest::lock_manifest))] lock_manifest::LockManifest),

    /// Check for environment upgrades
    #[bpaf(command, hide)]
    CheckForUpgrades(
        #[bpaf(external(check_for_upgrades::check_for_upgrades))]
        check_for_upgrades::CheckForUpgrades,
    ),

    /// Print the activation state directory path for an environment.
    /// Useful for debugging activation state.
    #[bpaf(command, long("activation-state"), hide)]
    ActivationState(
        #[bpaf(external(activation_state::activation_state))] activation_state::ActivationState,
    ),

    /// Print the services socket path for an environment.
    #[bpaf(command, long("services-socket"), hide)]
    ServicesSocket(
        #[bpaf(external(services_socket::services_socket))] services_socket::ServicesSocket,
    ),

    /// Compute env changes for auto-activation (called on every prompt)
    #[bpaf(command("hook-env"), hide)]
    HookEnv(#[bpaf(external(hook_env::hook_env))] hook_env::HookEnv),

    /// Flush buffered telemetry (invoked as a detached background child)
    #[bpaf(command("send-telemetry"), hide)]
    SendTelemetry(#[bpaf(external(send_telemetry::send_telemetry))] send_telemetry::SendTelemetry),

    /// Serve S3 upload credentials to 'nix copy' during 'flox publish'
    #[bpaf(command("publish-credentials"), hide)]
    PublishCredentials(
        #[bpaf(external(publish_credentials::publish_credentials))]
        publish_credentials::PublishCredentials,
    ),
}

impl InternalCommands {
    async fn handle(self, config: Config, flox: Flox) -> Result<()> {
        match self {
            InternalCommands::ResetMetrics(args) => args.handle(flox).await?,
            InternalCommands::LockManifest(args) => args.handle(flox).await?,
            InternalCommands::CheckForUpgrades(args) => args.handle(flox).await?,
            InternalCommands::ActivationState(args) => args.handle(flox).await?,
            InternalCommands::ServicesSocket(args) => args.handle(flox).await?,
            InternalCommands::HookEnv(args) => args.handle(config, flox).await?,
            InternalCommands::SendTelemetry(args) => args.handle(config, flox).await?,
            InternalCommands::PublishCredentials(args) => args.handle().await,
        }
        Ok(())
    }

    /// `Deactivate(_)` always maps to `"deactivate"`. The legacy
    /// `deactivate.rs::old_exit` emits `subcommand_metric!("exit")` —
    /// that `"exit"` pseudo-subcommand is dropped on the new path; the
    /// centrally-derived name is always the parsed clap command's
    /// name, never the handler method's name.
    ///
    /// `LockManifest(_)` maps to `"lock"` (not `"lock-manifest"`) to
    /// preserve parity with the legacy `lock_manifest.rs:34`
    /// `subcommand_metric!("lock")` wire string. Same shape as the
    /// `Auth → "auth2"` carve-out on [`AdminCommands::subcommand_name`].
    fn subcommand_name(&self) -> &'static str {
        match self {
            InternalCommands::ResetMetrics(_) => "reset-metrics",
            InternalCommands::LockManifest(_) => "lock",
            InternalCommands::CheckForUpgrades(_) => "check-for-upgrades",
            InternalCommands::ActivationState(_) => "activation-state",
            InternalCommands::ServicesSocket(_) => "services-socket",
            InternalCommands::HookEnv(_) => "hook-env",
            InternalCommands::SendTelemetry(_) => "send-telemetry",
            InternalCommands::PublishCredentials(_) => "publish-credentials",
        }
    }
}

/// Whether `name` is a detached background child, and so must not itself spawn
/// a `send-telemetry` child. `send-telemetry` spawning one would fork-bomb;
/// `check-for-upgrades` spawning one would add a redundant background process
/// per activation. Gates only the spawn site in `main`.
pub fn is_detached_side_effect_command(name: &str) -> bool {
    matches!(name, "send-telemetry" | "check-for-upgrades")
}

/// Whether `name` must not record its own `cli.command_run` /
/// `cli.command_completed` events. Only `send-telemetry` qualifies: it flushes
/// the buffer, so recording into it would re-arm the buffer it just drained and
/// make every prompt re-flush forever. `check-for-upgrades` neither flushes nor
/// spawns a flush, so recording its events is safe — and it did so before this
/// change, so keeping it preserves that telemetry.
pub fn is_telemetry_flush_command(name: &str) -> bool {
    name == "send-telemetry"
}

/// Whether `name` deletes the device ID. Such a command must not report
/// anything under the ID it deletes, nor recreate the files it deleted.
///
/// - `FloxArgs::handle` neither records its `cli.command_run` event nor leaves
///   Sentry bound, because a span or event would carry the old ID.
/// - `send_telemetry::spawn_if_due_with` does not spawn the `send-telemetry`
///   child: the flush check recreates `metrics-lock` and the legacy buffer,
///   and the spawn recreates the send-telemetry log.
///
/// The `reset-metrics` handler removes the events client for everything else.
pub fn is_telemetry_reset_command(name: &str) -> bool {
    name == "reset-metrics"
}

/// Special command to check for the presence of the `--prefix` flag.
///
/// With `--prefix` the application will print the prefix of the program
/// and quit early.
#[derive(Bpaf, Default)]
pub struct Prefix {
    #[bpaf(long)]
    prefix: bool,
    #[bpaf(any("REST", Some), many)]
    _catchall: Vec<String>,
}

impl Prefix {
    /// Parses to [Self] and extract the `--prefix` flag
    pub fn check() -> bool {
        prefix()
            .to_options()
            .run_inner(Args::current_args())
            .unwrap_or_default()
            .prefix
    }
}

/// Fake argument used to parse `--version` separately
///
/// bpaf allows `flox --invalid option --version`
/// (https://github.com/pacak/bpaf/issues/288) but common utilities,
/// such as git always require correct arguments even in the presence of
/// short circuiting flags such as `--version`
#[derive(Bpaf, Default)]
pub struct Version(#[bpaf(short('V'), long("version"))] bool);

impl Version {
    /// Parses to [Self] and extract the `--version` flag
    pub fn check() -> bool {
        bpaf::construct!(version(), flox_args())
            .to_options()
            .run_inner(bpaf::Args::current_args())
            .map(|(v, _)| v)
            .unwrap_or_default()
            .0
    }
}

#[derive(Debug, Default, Bpaf, Clone)]
pub enum EnvironmentSelect {
    Dir(
        /// Path containing a .flox/ directory
        #[bpaf(
            long("dir"),
            short('d'),
            argument("path"),
            complete_shell(SHELL_COMPLETION_DIR)
        )]
        PathBuf,
    ),
    Remote(
        /// A FloxHub environment
        #[bpaf(long("reference"), long("ref"), short('r'), argument("owner>/<name"))]
        environment_ref::RemoteEnvironmentRef,
    ),
    /// Shorthand for "-r <current_user>/default"
    #[bpaf(long("default"), short('D'))]
    Default,
    #[default]
    #[bpaf(hide)]
    Unspecified,
}

#[derive(Debug, Default, Bpaf, Clone)]
pub enum DirEnvironmentSelect {
    Dir(
        /// Path containing a .flox/ directory
        #[bpaf(
            long("dir"),
            short('d'),
            argument("path"),
            complete_shell(SHELL_COMPLETION_DIR)
        )]
        PathBuf,
    ),
    #[default]
    #[bpaf(hide)]
    Unspecified,
}

#[derive(Debug, Error, strum::IntoStaticStr)]
#[strum(serialize_all = "snake_case", prefix = "env_select.")]
pub enum EnvironmentSelectError {
    #[error(transparent)]
    EnvironmentError(#[from] EnvironmentError),
    #[error("Did not find an environment in the current directory.")]
    EnvNotFoundInCurrentDirectory,
    #[error("Did not find an active environment or an environment in the current directory.")]
    EnvNotFound,
    #[error("Remote environments not supported for this operation")]
    RemoteNotSupported,
    #[error(transparent)]
    Anyhow(#[from] anyhow::Error),
}

/// A missing-environment error that also suggests `flox init`. It carries the
/// hint in its own `Display`, so a command can surface it without the shared
/// `EnvironmentError` / `EnvironmentSelectError` formatters rendering the hint
/// on every occurrence.
#[derive(Debug, Error, strum::IntoStaticStr)]
#[strum(serialize_all = "snake_case", prefix = "no_environment.")]
pub enum NoEnvironmentError {
    #[error(
        "Did not find an environment in the current directory.\n\nCreate an environment with 'flox init'"
    )]
    CurrentDirectory,
    #[error(
        "Did not find an environment in '{0}'\n\nCreate an environment with 'flox init --dir {0}'"
    )]
    Directory(String),
    /// The `uninstall`-specific current-directory message — carries the packages
    /// and the `--dir` alternative, so the hint travels with a typed error that
    /// still classifies as `env_not_found` (the packages string is `.0`).
    #[error(
        "Did not find an environment in the current directory.\n\nCreate an environment with 'flox init' or uninstall packages from an environment found elsewhere with 'flox uninstall {0} --dir <path>'"
    )]
    CurrentDirectoryUninstall(String),
}

/// Emit a warning if the manifest specifies a minimum CLI version
/// that is greater than the currently running CLI version.
fn warn_minimum_cli_version(env: &ConcreteEnvironment, flox: &Flox) {
    let manifest = match env.manifest_without_migrating(flox) {
        Ok(m) => m,
        Err(e) => {
            debug!("could not read manifest for minimum-cli-version check: {e}");
            return;
        },
    };
    // Migrate without locking because we're in the hot path of other commands
    // that don't expect locking, either prematurely or at all.
    let manifest = match manifest.migrate(None) {
        Ok(m) => m,
        Err(e) => {
            debug!("could not migrate manifest for minimum-cli-version check: {e}");
            return;
        },
    };
    let Some(mcv) = manifest.as_latest_schema().minimum_cli_version.as_ref() else {
        return;
    };
    let min_version = mcv.version();
    let current_semver = semver::Version::parse(&FLOX_VERSION.base_semver())
        .expect("FLOX_VERSION should be valid semver");

    if current_semver < *min_version {
        message::warning(format!(
            "This environment requires Flox v{min_version} or later, you have v{current_semver}."
        ));
        if let Some(reason) = mcv.reason() {
            message::plain(format!("Reason: {reason}"));
        }
    }
}

impl EnvironmentSelect {
    /// Open a concrete environment, not detecting the currently active
    /// environment.
    ///
    /// Use this method for commands like `activate` that shouldn't change
    /// behavior based on whether an environment is already active. For example,
    /// `flox activate` should never re-activate the last activated environment;
    /// it should default to an environment in the current directory.
    pub async fn to_concrete_environment(
        &self,
        flox: &mut Flox,
        generation: Option<GenerationId>,
    ) -> Result<ConcreteEnvironment, EnvironmentSelectError> {
        let env = match self {
            EnvironmentSelect::Dir(path) => {
                debug!(
                    path = %path.display(),
                    "getting concrete environment from supplied path"
                );
                open_path(flox, path, generation)?
            },
            EnvironmentSelect::Unspecified => {
                debug!("getting concrete environment without explicit args");
                let current_dir = env::current_dir().context("could not get current directory")?;
                let maybe_found_environment = find_dot_flox(&current_dir)?;
                match maybe_found_environment {
                    Some(found) => UninitializedEnvironment::DotFlox(found)
                        .into_concrete_environment(flox, generation)?,
                    None => return Err(EnvironmentSelectError::EnvNotFoundInCurrentDirectory),
                }
            },
            EnvironmentSelect::Remote(env_ref) => {
                debug!(
                    remote = env_ref.to_string(),
                    "getting concrete environment from remote"
                );
                let pointer = ManagedPointer::new(
                    env_ref.owner().clone(),
                    env_ref.name().clone(),
                    &flox.floxhub,
                );

                let env = RemoteEnvironment::new(flox, pointer, generation)
                    .map_err(anyhow::Error::new)?;
                ConcreteEnvironment::Remote(env)
            },
            EnvironmentSelect::Default => {
                let user_handle = ensure_auth_allowing_expired(flox).await?;

                debug!(
                    user = %user_handle,
                    "getting default environment for logged-in user"
                );

                let env_ref = RemoteEnvironmentRef::new(user_handle, DEFAULT_NAME)
                    .context("Failed to construct default environment reference")?;

                let pointer = ManagedPointer::new(
                    env_ref.owner().clone(),
                    env_ref.name().clone(),
                    &flox.floxhub,
                );

                let env = RemoteEnvironment::new(flox, pointer, generation)
                    .map_err(anyhow::Error::new)?;
                ConcreteEnvironment::Remote(env)
            },
        };
        warn_minimum_cli_version(&env, flox);
        Ok(env)
    }

    /// Open a concrete environment, detecting the currently active environment.
    ///
    /// Use this method for commands like `install` that should use the
    /// currently activated environment. For example, `flox install` should
    /// install to the last activated environment if there isn't an environment
    /// in the current directory.
    pub async fn detect_concrete_environment(
        &self,
        flox: &mut Flox,
        message: &str,
    ) -> Result<ConcreteEnvironment, EnvironmentSelectError> {
        let env = match self {
            EnvironmentSelect::Dir(path) => DirEnvironmentSelect::Dir(path.clone())
                .detect_concrete_environment(flox, message)?,
            EnvironmentSelect::Unspecified => match detect_environment(message)? {
                Some(env) => {
                    let generation = activated_environments().is_active_with_generation(&env);
                    env.into_concrete_environment(flox, generation)?
                },
                None => Err(EnvironmentSelectError::EnvNotFound)?,
            },
            EnvironmentSelect::Remote(env_ref) => {
                let pointer = ManagedPointer::new(
                    env_ref.owner().clone(),
                    env_ref.name().clone(),
                    &flox.floxhub,
                );

                let generation = activated_environments()
                    .is_active_with_generation(&UninitializedEnvironment::Remote(pointer.clone()));

                let env = RemoteEnvironment::new(flox, pointer, generation)
                    .map_err(anyhow::Error::new)?;

                ConcreteEnvironment::Remote(env)
            },

            EnvironmentSelect::Default => {
                let user_handle = ensure_auth(flox).await?;

                debug!(
                    user = %user_handle,
                    "getting default environment for logged-in user"
                );

                let env_ref = RemoteEnvironmentRef::new(user_handle, DEFAULT_NAME)
                    .context("Failed to construct default environment reference")?;

                let pointer = ManagedPointer::new(
                    env_ref.owner().clone(),
                    env_ref.name().clone(),
                    &flox.floxhub,
                );

                let generation = activated_environments()
                    .is_active_with_generation(&UninitializedEnvironment::Remote(pointer.clone()));

                let env = RemoteEnvironment::new(flox, pointer, generation)
                    .map_err(anyhow::Error::new)?;

                ConcreteEnvironment::Remote(env)
            },
        };
        warn_minimum_cli_version(&env, flox);
        Ok(env)
    }

    fn to_flags(&self) -> Option<Vec<String>> {
        match self {
            EnvironmentSelect::Dir(path) => {
                Some(vec!["-d".to_string(), path.display().to_string()])
            },
            EnvironmentSelect::Remote(env_ref) => Some(vec!["-r".to_string(), env_ref.to_string()]),
            EnvironmentSelect::Default => Some(vec!["-D".to_string()]),
            EnvironmentSelect::Unspecified => None,
        }
    }
}

impl DirEnvironmentSelect {
    pub fn detect_concrete_environment(
        &self,
        flox: &mut Flox,
        message: &str,
    ) -> Result<ConcreteEnvironment, EnvironmentSelectError> {
        match self {
            DirEnvironmentSelect::Dir(path) => Ok(open_path(flox, path, None)?),
            // If the user doesn't specify an environment, check if there's an
            // already activated environment or an environment in the current
            // directory.
            DirEnvironmentSelect::Unspecified => match detect_environment(message)? {
                Some(UninitializedEnvironment::Remote(_)) => {
                    Err(EnvironmentSelectError::RemoteNotSupported)
                },
                Some(env) => {
                    let generation = activated_environments().is_active_with_generation(&env);
                    Ok(env.into_concrete_environment(flox, generation)?)
                },
                None => Err(EnvironmentSelectError::EnvNotFoundInCurrentDirectory)?,
            },
        }
    }
}

/// Determine what environment a flox command should use.
///
/// - Look in current directory and search upwards from the current directory if
///   inside a git repo.
/// - Check if there's an already activated environment.
/// - Prompt if both are true.
pub fn detect_environment(
    message: &str,
) -> Result<Option<UninitializedEnvironment>, EnvironmentSelectError> {
    let current_dir = env::current_dir().context("could not get current directory")?;
    let maybe_activated = last_activated_environment();
    let maybe_found_environment = find_dot_flox(&current_dir)?;

    let found = match (maybe_activated, maybe_found_environment) {
        (
            Some(ref activated @ UninitializedEnvironment::DotFlox(DotFlox { ref path, .. })),
            Some(found),
        ) if path == &found.path => Some(activated.clone()),

        // If both a 'default' environment is activated and an environment is
        // found in the current directory or git repo, prefer the detected one.
        (Some(activated), Some(detected))
            if activated.pointer().name().as_ref() == DEFAULT_NAME =>
        {
            Some(UninitializedEnvironment::DotFlox(detected))
        },

        // If an environment is activated and a 'default' environment is present
        // in the current directory or git repo, prefer the activated one.
        (Some(activated), Some(detected)) if detected.pointer.name().as_ref() == DEFAULT_NAME => {
            Some(activated.clone())
        },

        // If we can't prompt, use the environment found in the current directory or git repo
        (Some(_), Some(found)) if !Dialog::can_prompt() => {
            debug!(
                "No TTY detected, using the environment {found:?} found in the current directory or an ancestor directory"
            );
            Some(UninitializedEnvironment::DotFlox(found))
        },
        // If there's both an activated environment and an environment in the
        // current directory or git repo, prompt for which to use.
        (Some(activated_env), Some(found)) => {
            let found_in_current_dir = found.path == current_dir.join(DOT_FLOX);
            Some(query_which_environment(
                message,
                activated_env,
                found,
                found_in_current_dir,
            )?)
        },
        (Some(activated_env), None) => Some(activated_env),
        (None, Some(found)) => Some(UninitializedEnvironment::DotFlox(found)),
        (None, None) => None,
    };
    Ok(found)
}

/// Helper function for [detect_environment] which handles the user prompt to decide which environment to use for the current operation.
fn query_which_environment(
    message: &str,
    activated_env: UninitializedEnvironment,
    found: DotFlox,
    found_in_current_dir: bool,
) -> Result<UninitializedEnvironment> {
    let type_of_directory = if found_in_current_dir {
        "current directory"
    } else {
        "detected in git repo"
    };
    let found = UninitializedEnvironment::DotFlox(found);

    let message = format!("{message} which environment?");

    let dialog = Dialog {
        message: &message,
        help_message: None,
        typed: Select {
            options: vec![
                format!("{type_of_directory} [{}]", found.bare_description()),
                format!("currently active [{}]", activated_env.bare_description()),
            ],
        },
    };
    let (index, _) = dialog.raw_prompt().map_err(anyhow::Error::new)?;
    match index {
        0 => Ok(found),
        1 => Ok(activated_env),
        _ => unreachable!(),
    }
}

/// Resolve the effective trust for `env_ref` by checking for an exact entry
/// first, then falling back to an org-level wildcard (`owner/*`).
fn resolve_trust<'a>(
    trusted: &'a HashMap<RemoteEnvironmentRef, EnvironmentTrust>,
    env_ref: &RemoteEnvironmentRef,
) -> Option<&'a EnvironmentTrust> {
    let wildcard_ref = RemoteEnvironmentRef::new(env_ref.owner().as_str(), "*")
        .expect("* is always valid in EnvironmentName");
    trusted.get(env_ref).or_else(|| trusted.get(&wildcard_ref))
}

/// Check whether the given [EnvironmentRef] is trusted.
///
/// If not, prompt the user to choose a trust level or bail in non-interactive mode.
///
/// This function returns [`Ok`] if the environment is trusted
/// and a formatted error message if not.
pub(super) async fn ensure_environment_trust(
    config: &mut Config,
    flox: &Flox,
    env_ref: &RemoteEnvironmentRef,
    env_included: bool,
    manifest_contents: &String,
) -> Result<()> {
    let trust = resolve_trust(&config.flox.trusted_environments, env_ref);
    let env_config_key = format!("trusted_environments.{env_ref}");
    let env_prefixed_name = match env_included {
        true => format!("included environment {env_ref}"),
        false => format!("environment {env_ref}"),
    };

    // Official Flox environments are trusted by default
    // Only applies to the current flox owned FloxHub,
    // so this rule might need to be revisited in the future.
    if env_ref.owner().as_str() == "flox" {
        debug!("Official Flox {env_prefixed_name} is trusted by default");
        return Ok(());
    }

    // Configured trust does not depend on the current credential or FloxHub
    // availability, so honor it before loading credentials or resolving identity.
    if matches!(trust, Some(EnvironmentTrust::Trust)) {
        debug!("{env_prefixed_name} is trusted by config");
        return Ok(());
    }

    // Load the credential before trusting its identity: a saved handle alone
    // may belong to a different token. A matching cache avoids the /me request.
    let handle = flox
        .auth_context
        .identity(&flox.floxhub_client)
        .await
        .ok()
        .flatten()
        .map(|identity| identity.handle);
    if handle.as_deref() == Some(env_ref.owner().as_str()) {
        debug!("{env_prefixed_name} is trusted by auth handle");
        return Ok(());
    }

    if matches!(trust, Some(EnvironmentTrust::Deny)) {
        debug!("{env_prefixed_name} is denied by config");

        let message = if config.flox.trusted_environments.contains_key(env_ref) {
            // Denied by an exact owner/name entry — a wildcard can't override it.
            formatdoc! {"
                The {env_prefixed_name} is not trusted.

                Run 'flox config --set {env_config_key} trust' to trust this environment."}
        } else {
            // Denied by an org-level wildcard (owner/*).
            let owner = env_ref.owner();
            formatdoc! {"
                The {env_prefixed_name} is not trusted.

                Run 'flox config --set {env_config_key} trust' to trust this environment,
                or run flox config --set 'trusted_environments.{owner}/*' trust to trust all environments from {owner}."}
        };
        bail!("{message}");
    }

    #[derive(Debug, PartialEq)]
    enum Choices {
        Trust,
        TrustOrg,
        Deny,
        TrustTemporarily,
        ShowConfig,
    }

    #[derive(Debug, derive_more::AsRef)]
    struct Choice<K: fmt::Display, V: PartialEq>(K, #[as_ref] V);
    impl<K: fmt::Display, V: PartialEq> Display for Choice<K, V> {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            self.0.fmt(f)
        }
    }
    impl<K: fmt::Display, V: PartialEq> PartialEq for Choice<K, V> {
        fn eq(&self, other: &Self) -> bool {
            self.1 == other.1
        }
    }

    let message = formatdoc! {"
        The {env_prefixed_name} is not trusted.

        flox environments do not run in a sandbox.
        Activation hooks can run arbitrary code on your machine.
        Thus, environments need to be trusted to be activated."};

    if Dialog::can_prompt() {
        message::warning(message);
    } else {
        bail!("{message}")
    }

    loop {
        let message = format!("Do you trust the {env_prefixed_name}?");
        let choice = Dialog {
            message: &message,
            help_message: None,
            typed: Select {
                options: vec![
                    Choice("Never trust".to_string(), Choices::Deny),
                    Choice("Trust one time".to_string(), Choices::TrustTemporarily),
                    Choice("Trust always".to_string(), Choices::Trust),
                    Choice(
                        format!("Trust everything from '{}'", env_ref.owner()),
                        Choices::TrustOrg,
                    ),
                    Choice("Show the manifest".to_string(), Choices::ShowConfig),
                ],
            },
        }
        .prompt()
        .await?;

        debug!("user chose: {choice:?}");

        match choice.as_ref() {
            Choices::Trust => {
                update_config(
                    &flox.config_dir,
                    &env_config_key,
                    Some(EnvironmentTrust::Trust),
                )
                .context("Could not write token to config")?;
                let _ = mem::replace(config, Config::parse()?);
                info!("Trusted {env_prefixed_name} (saved choice)",);
                return Ok(());
            },
            Choices::Deny => {
                update_config(
                    &flox.config_dir,
                    &env_config_key,
                    Some(EnvironmentTrust::Deny),
                )
                .context("Could not write token to config")?;
                let _ = mem::replace(config, Config::parse()?);
                bail!("Denied {env_prefixed_name} (saved choice).");
            },
            Choices::TrustOrg => {
                let org_key = format!("trusted_environments.{}/*", env_ref.owner());
                update_config(&flox.config_dir, &org_key, Some(EnvironmentTrust::Trust))
                    .context("Could not update trust config")?;
                let _ = mem::replace(config, Config::parse()?);
                info!(
                    "Trusted all environments from '{}' (saved choice)",
                    env_ref.owner()
                );
                return Ok(());
            },
            Choices::TrustTemporarily => {
                info!("Trusted {env_prefixed_name} (temporary)");
                return Ok(());
            },
            Choices::ShowConfig => eprintln!("{}", manifest_contents),
        }
    }
}

/// Validate authentication and return the user's handle.
///
/// If the credential is expired/missing and we can prompt interactively,
/// triggers the login flow as a fallback.
pub(super) async fn ensure_auth(flox: &mut Flox) -> Result<String> {
    use floxhub_client::AuthFailure;

    // Gating authentication is the caller that treats an expired identity
    // as a failure.
    let identity = match flox.auth_context.identity(&flox.floxhub_client).await {
        Ok(Some(identity)) if identity.is_expired() => Err(AuthFailure::TokenExpired),
        other => other,
    };
    match identity {
        Ok(Some(identity)) => Ok(identity.handle),
        // Identity unknown (e.g. FloxHub unreachable): proceed under the
        // UNKNOWN display handle — the server stays the authority for
        // authn/authz.
        Ok(None) => Ok(floxhub_client::UNKNOWN_HANDLE.to_string()),
        // A personal access token that fails identity resolution never
        // blocks the operation either: /me verification can be down or
        // misconfigured server-side, and re-authenticating interactively
        // cannot mint a new PAT anyway. Warn and let the actual request be
        // the authority.
        Err(AuthFailure::TokenExpired)
            if matches!(
                flox.auth_context.kind(),
                CredentialKind::PersonalAccessToken
                    | CredentialKind::ServiceAccountToken
                    | CredentialKind::OpaqueToken
            ) =>
        {
            message::warning(
                "Your FloxHub token could not be verified and may be expired or revoked.",
            );
            Ok(floxhub_client::UNKNOWN_HANDLE.to_string())
        },
        Err(ref failure @ (AuthFailure::TokenExpired | AuthFailure::NotLoggedIn))
            if Dialog::can_prompt() =>
        {
            message::plain(format!("{} Re-authenticating...", match failure {
                AuthFailure::TokenExpired => "Your FloxHub token has expired.",
                AuthFailure::NotLoggedIn => "You are not logged in to FloxHub.",
                _ => unreachable!(),
            }));
            // Implicit re-authentication stores to the secure default (keyring).
            // The standing storage preference is not threaded through the many
            // `ensure_auth` call sites, so an implicit re-login does not honor a
            // `plaintext` preference; an explicit `flox auth login` does. This is
            // an accepted limitation; see
            // docs/superpowers/specs/2026-06-22-implicit-reauth-token-storage-followup.md.
            auth::login_flox(
                flox,
                auth::LoginMode::Interactive,
                false,
                false,
                TokenStorageMode::Keyring,
            )
            .await
        },
        Err(failure) => {
            let message = match failure {
                AuthFailure::TokenExpired => formatdoc! {"
                    Your FloxHub token has expired.

                    To re-authenticate you can either
                    * login to FloxHub with 'flox auth login',
                    * set the 'floxhub_token' field to '<your token>' in your config
                    * set the '$FLOX_FLOXHUB_TOKEN=<your_token>' environment variable.
                "},
                AuthFailure::NotLoggedIn => formatdoc! {"
                    You are not logged in to FloxHub.

                    To login you can either
                    * login to FloxHub with 'flox auth login',
                    * set the 'floxhub_token' field to '<your token>' in your config
                    * set the '$FLOX_FLOXHUB_TOKEN=<your_token>' environment variable.
                "},
                AuthFailure::NoKerberosTicket => formatdoc! {"
                    Kerberos ticket not found.

                    Run 'kinit' to authenticate.
                "},
            };
            bail!("{message}");
        },
    }
}

/// Validate authentication for the default-environment activate path and return
/// the user's handle.
///
/// Unlike [`ensure_auth`], an expired Auth0 token is not a hard failure: the
/// handle is still readable from the token, and [`FloxArgs::warn_if_logged_out`]
/// has already warned that the user is not logged in, so activation proceeds
/// with the handle rather than blocking. FloxHub still validates the token on
/// the actual request. Missing credentials (not logged in / no Kerberos ticket) fall back
/// to [`ensure_auth`] and its recovery flow.
async fn ensure_auth_allowing_expired(flox: &mut Flox) -> Result<String> {
    // An expired identity still carries its handle; only a missing identity
    // (not logged in, no ticket, or a server-rejected token) falls back to
    // the recovery flow.
    match flox.auth_context.identity(&flox.floxhub_client).await {
        Ok(Some(identity)) => Ok(identity.handle),
        // Identity unknown: proceed under the UNKNOWN display handle.
        Ok(None) => Ok(floxhub_client::UNKNOWN_HANDLE.to_string()),
        Err(_) => ensure_auth(flox).await,
    }
}

pub fn environment_description(environment: &ConcreteEnvironment) -> Result<String> {
    uninitialized_environment_description(&UninitializedEnvironment::from_concrete_environment(
        environment,
    ))
}

/// The environment description when displayed in messages
/// Use UninitializedEnvironment::bare_description for other cases
pub fn uninitialized_environment_description(
    environment: &UninitializedEnvironment,
) -> Result<String> {
    if let Some(owner) = environment.owner_if_remote() {
        Ok(format!("'{}/{}' (local)", owner, environment.name()))
    } else if let Some(owner) = environment.owner_if_managed() {
        Ok(format!("'{}/{}'", owner, environment.name()))
    } else if is_current_dir(environment).context("couldn't read current directory")? {
        Ok(String::from("in current directory"))
    } else {
        Ok(format!("'{}'", environment.name()))
    }
}

/// Returns true if the environment is in the current directory
fn is_current_dir(environment: &UninitializedEnvironment) -> Result<bool> {
    match environment {
        UninitializedEnvironment::DotFlox(DotFlox { path, .. }) => {
            let current_dir = std::env::current_dir()?;
            let is_current = current_dir.canonicalize()? == path.canonicalize()?;
            Ok(is_current)
        },
        UninitializedEnvironment::Remote(_) => Ok(false),
    }
}

/// Render a merged or included `Manifest` to a string for displaying to the user.
///
/// `Environment::manifest_contents` should be used for non-composition
/// manifests so that it matches what the user has on disk.
fn render_composition_manifest(manifest: &Manifest<TypedOnly>) -> Result<String> {
    // A visitor that converts inline tables to proper tables
    // Nested tables are rendered as `dotted` tables.
    // The default behavior when instantiating with `Visitor::new_for_document`,
    // is to render toplevel tables as non-dotted, sections.
    struct Visitor {
        dotted: bool,
    }
    impl Visitor {
        fn new_for_document() -> Self {
            Visitor { dotted: false }
        }
    }
    impl VisitMut for Visitor {
        fn visit_table_like_kv_mut(&mut self, _key: KeyMut<'_>, node: &mut Item) {
            if let toml_edit::Item::Value(Value::InlineTable(inline_table)) = node {
                let mut table = std::mem::take(inline_table).into_table();
                table.set_implicit(true);
                table.set_dotted(self.dotted);
                toml_edit::visit_mut::visit_table_mut(&mut Visitor { dotted: true }, &mut table);
                *node = toml_edit::Item::Table(table);
            }
        }
    }

    let mut document = toml_edit::ser::to_document(manifest)?;
    toml_edit::visit_mut::visit_document_mut(&mut Visitor::new_for_document(), &mut document);

    Ok(document.to_string())
}

#[cfg(test)]
mod retention_policy_tests {
    use super::*;

    #[test]
    fn diagnostic_tempfiles_need_keep_tempdir_and_debug_or_verbose() {
        let cases = [
            (false, false, Verbosity::Verbose(0), false),
            (false, true, Verbosity::Verbose(2), false),
            (true, false, Verbosity::Verbose(0), false),
            (true, false, Verbosity::Quiet, false),
            (true, true, Verbosity::Verbose(0), true),
            (true, false, Verbosity::Verbose(1), true),
        ];
        for (keep_tempdir, debug, verbosity, expected) in cases {
            assert_eq!(
                retains_diagnostic_tempfiles(keep_tempdir, debug, verbosity),
                expected,
                "keep_tempdir={keep_tempdir} debug={debug} verbosity={verbosity:?}"
            );
        }
    }
}

#[cfg(test)]
mod detached_predicate_tests {
    use super::*;

    /// The spawn exclusion covers both detached children: `send-telemetry`
    /// would fork-bomb by re-spawning itself, and `check-for-upgrades` would
    /// add a redundant background spawn per activation.
    #[test]
    fn spawn_exclusion_covers_both_detached_children() {
        assert!(is_detached_side_effect_command("send-telemetry"));
        assert!(is_detached_side_effect_command("check-for-upgrades"));
        assert!(!is_detached_side_effect_command("install"));
    }

    /// The recording exclusion covers only `send-telemetry`: it flushes, so
    /// recording re-arms the buffer it drained. `check-for-upgrades` neither
    /// flushes nor spawns a flush, so it keeps recording its own events.
    #[test]
    fn recording_exclusion_covers_only_the_flush_command() {
        assert!(is_telemetry_flush_command("send-telemetry"));
        assert!(!is_telemetry_flush_command("check-for-upgrades"));
        assert!(!is_telemetry_flush_command("install"));
    }

    /// The reset exclusion matches the name that the parsed `reset-metrics`
    /// command derives, so renaming either one cannot silently drop it.
    #[test]
    fn reset_exclusion_covers_only_the_reset_command() {
        let reset = flox_args()
            .to_options()
            .run_inner(&["reset-metrics"])
            .unwrap_or_else(|err| panic!("failed to parse reset-metrics: {err:?}"))
            .command
            .expect("expected the reset-metrics subcommand");
        assert!(is_telemetry_reset_command(reset.subcommand_name()));
        assert!(!is_telemetry_reset_command("send-telemetry"));
        assert!(!is_telemetry_reset_command("install"));
    }
}

#[cfg(test)]
mod subcommand_name_tests {
    use super::*;

    /// Run the top-level `flox_args` parser against `argv` and return
    /// the resulting [`Commands`] for assertion. Treats any parser
    /// failure as a test failure so the assertion site stays terse.
    fn parse_command(argv: &[&str]) -> Commands {
        let parsed = flox_args()
            .to_options()
            .run_inner(argv)
            .unwrap_or_else(|err| panic!("failed to parse {argv:?}: {err:?}"));
        parsed
            .command
            .expect("expected an inner subcommand after parsing")
    }

    /// `auth` must derive to the literal `"auth2"` on the wire so
    /// the downstream classifier that keys off `subcommand == "auth2"`
    /// keeps firing post-cutover. Removing this carve-out silently
    /// changes the wire string without surfacing a producer-side
    /// error; the test pins the parity contract.
    #[test]
    fn auth_command_derives_to_auth2_subcommand_name() {
        let command = parse_command(&["auth", "status"]);
        assert_eq!(command.subcommand_name(), "auth2");
    }

    /// `deactivate` must derive to the literal `"deactivate"`, not the
    /// legacy `"exit"` pseudo-subcommand that `deactivate.rs::old_exit`
    /// emits via the legacy macro. The new path is keyed off the
    /// parsed clap command's name, not the handler method's name.
    #[test]
    fn deactivate_command_derives_to_deactivate_not_exit() {
        let command = parse_command(&["deactivate"]);
        assert_eq!(command.subcommand_name(), "deactivate");
    }

    /// `lock-manifest` must derive to the literal `"lock"` to preserve
    /// parity with the legacy `lock_manifest.rs:34`
    /// `subcommand_metric!("lock")` wire string. Removing the
    /// carve-out changes the wire string silently and breaks any
    /// downstream classifier keyed off `subcommand == "lock"`. Same
    /// shape as the `auth → "auth2"` test above.
    #[test]
    fn lock_manifest_command_derives_to_lock_for_parity() {
        let command = parse_command(&["lock-manifest", "/dev/null"]);
        assert_eq!(command.subcommand_name(), "lock");
    }

    /// Nested `services <sub>` commands must use the `parent::child`
    /// join convention so the wire string matches the legacy
    /// `environment_subcommand_metric!("services::start", …)` value
    /// — the consumer's join-key continuity on `cli.telemetry`
    /// depends on it.
    #[test]
    fn services_start_uses_parent_child_join_encoding() {
        let command = parse_command(&["services", "start"]);
        assert_eq!(command.subcommand_name(), "services::start");
    }

    /// `generations list` must use the same `parent::child` encoding.
    #[test]
    fn generations_list_uses_parent_child_join_encoding() {
        let command = parse_command(&["generations", "list"]);
        assert_eq!(command.subcommand_name(), "generations::list");
    }

    /// `include upgrade` must use the same `parent::child` encoding —
    /// covers the third nested-command family alongside services and
    /// generations.
    #[test]
    fn include_upgrade_uses_parent_child_join_encoding() {
        let command = parse_command(&["include", "upgrade"]);
        assert_eq!(command.subcommand_name(), "include::upgrade");
    }

    /// `activate allow` / `activate deny` are bpaf-parsed sub-commands
    /// of `flox activate` (auto-activation permission management). The
    /// legacy stream stamps `activate::allow` / `activate::deny` at
    /// `cli/flox/src/commands/activate.rs:323,328`; without the
    /// `Activate::subcommand_name` carve-out the central derivation
    /// collapses both to bare `"activate"` and silently drops two
    /// downstream join keys.
    #[test]
    fn activate_allow_uses_parent_child_join_encoding() {
        let command = parse_command(&["activate", "allow"]);
        assert_eq!(command.subcommand_name(), "activate::allow");
    }

    #[test]
    fn activate_deny_uses_parent_child_join_encoding() {
        let command = parse_command(&["activate", "deny"]);
        assert_eq!(command.subcommand_name(), "activate::deny");
    }

    #[test]
    fn activate_print_hook_uses_parent_child_join_encoding() {
        let command = parse_command(&["activate", "print-hook"]);
        assert_eq!(command.subcommand_name(), "activate::print-hook");
    }

    /// `flox build` has three pseudo-subcommands — `clean`,
    /// `import-nixpkgs`, and `update-catalogs` — that the legacy
    /// stream stamps as `build::clean` / `build::import-nixpkgs` /
    /// `build::update-catalogs` at
    /// `cli/flox/src/commands/build.rs:146,154,162`. Without the
    /// `Build::subcommand_name` carve-out the central derivation
    /// collapses all three to bare `"build"`, silently dropping
    /// three downstream join keys.
    #[test]
    fn build_clean_uses_parent_child_join_encoding() {
        let command = parse_command(&["build", "clean"]);
        assert_eq!(command.subcommand_name(), "build::clean");
    }

    #[test]
    fn build_import_nixpkgs_uses_parent_child_join_encoding() {
        let command = parse_command(&["build", "import-nixpkgs", "nixpkgs#hello"]);
        assert_eq!(command.subcommand_name(), "build::import-nixpkgs");
    }

    #[test]
    fn build_update_catalogs_uses_parent_child_join_encoding() {
        let command = parse_command(&["build", "update-catalogs"]);
        assert_eq!(command.subcommand_name(), "build::update-catalogs");
    }

    /// `flox develop <package>` captures the package name itself, not only
    /// the wire name it reports.
    #[test]
    fn develop_package_form_derives_to_develop() {
        let command = parse_command(&["develop", "hello"]);
        assert_eq!(command.subcommand_name(), "develop");

        let Commands::Use(UseCommands::Develop(develop)) = command else {
            panic!("expected the develop command");
        };
        assert_eq!(develop.package.as_deref(), Some("hello"));
    }

    /// A bare `flox develop` leaves the package positional unset rather
    /// than falling through to any other command — the deprecated
    /// `activate` alias no longer exists, so there is nothing else to
    /// fall through to.
    #[test]
    fn develop_without_package_leaves_package_unset() {
        let command = parse_command(&["develop"]);
        assert_eq!(command.subcommand_name(), "develop");

        let Commands::Use(UseCommands::Develop(develop)) = command else {
            panic!("expected the develop command");
        };
        assert_eq!(develop.package, None);
    }

    /// `allow` and `deny` are ordinary package names now that the
    /// deprecated `activate` alias — the only reason they were ever
    /// reserved — is gone.
    #[test]
    fn develop_allow_and_deny_are_ordinary_package_names() {
        for name in ["allow", "deny"] {
            let command = parse_command(&["develop", name]);
            let Commands::Use(UseCommands::Develop(develop)) = command else {
                panic!("expected the develop command");
            };
            assert_eq!(develop.package.as_deref(), Some(name));
        }
    }
}

#[cfg(test)]
mod wildcard_trust_tests {
    use std::collections::HashMap;

    use flox_config::{Config, EnvironmentTrust};
    use flox_core::data::environment_ref::RemoteEnvironmentRef;
    use flox_rust_sdk::flox::test_helpers::flox_instance;
    use floxhub_client::auth::storage::{AuthContextStorageExt, CachedFacts};
    use floxhub_client::client::test_helpers::client_config;
    use floxhub_client::{AuthContext, FloxhubClient};
    use httpmock::MockServer;

    #[tokio::test]
    async fn configured_trust_does_not_load_credentials_or_resolve_identity() {
        let server = MockServer::start();
        let request = server.mock(|when, then| {
            when.method(httpmock::Method::GET)
                .path("/accounts/api/v1/accounts/me");
            then.status(500);
        });
        let (mut flox, _temp_dir) = flox_instance();
        flox.floxhub_client = FloxhubClient::new(client_config(&server.base_url())).unwrap();
        let env_ref = RemoteEnvironmentRef::new("trusted-owner", "env").unwrap();
        for name in ["env", "*"] {
            let mut config = Config::default();
            config.flox.trusted_environments.insert(
                RemoteEnvironmentRef::new("trusted-owner", name).unwrap(),
                EnvironmentTrust::Trust,
            );
            for context in [
                AuthContext::new_from_token(Some("flox_pat_configured-trust")),
                AuthContext::deferred(CachedFacts::default(), || {
                    panic!("configured trust must not load the credential")
                }),
            ] {
                flox.set_auth_context(context).unwrap();
                super::ensure_environment_trust(&mut config, &flox, &env_ref, true, &String::new())
                    .await
                    .unwrap();
            }
        }
        request.assert_calls(0);
    }

    #[test]
    fn wildcard_trust_matches_any_env_from_owner() {
        let mut map = HashMap::new();
        map.insert(
            RemoteEnvironmentRef::new("alice", "*").unwrap(),
            EnvironmentTrust::Trust,
        );
        let env_ref = RemoteEnvironmentRef::new("alice", "env1").unwrap();
        assert_eq!(
            super::resolve_trust(&map, &env_ref),
            Some(&EnvironmentTrust::Trust)
        );
    }

    #[test]
    fn wildcard_deny_matches_any_env_from_owner() {
        let mut map = HashMap::new();
        map.insert(
            RemoteEnvironmentRef::new("alice", "*").unwrap(),
            EnvironmentTrust::Deny,
        );
        let env_ref = RemoteEnvironmentRef::new("alice", "env1").unwrap();
        assert_eq!(
            super::resolve_trust(&map, &env_ref),
            Some(&EnvironmentTrust::Deny)
        );
    }

    #[test]
    fn exact_match_takes_precedence_over_wildcard_trust() {
        let mut map = HashMap::new();
        map.insert(
            RemoteEnvironmentRef::new("alice", "bad").unwrap(),
            EnvironmentTrust::Deny,
        );
        map.insert(
            RemoteEnvironmentRef::new("alice", "*").unwrap(),
            EnvironmentTrust::Trust,
        );
        let env_ref = RemoteEnvironmentRef::new("alice", "bad").unwrap();
        assert_eq!(
            super::resolve_trust(&map, &env_ref),
            Some(&EnvironmentTrust::Deny)
        );
    }

    #[test]
    fn exact_match_takes_precedence_over_wildcard_deny() {
        let mut map = HashMap::new();
        map.insert(
            RemoteEnvironmentRef::new("alice", "good").unwrap(),
            EnvironmentTrust::Trust,
        );
        map.insert(
            RemoteEnvironmentRef::new("alice", "*").unwrap(),
            EnvironmentTrust::Deny,
        );
        let env_ref = RemoteEnvironmentRef::new("alice", "good").unwrap();
        assert_eq!(
            super::resolve_trust(&map, &env_ref),
            Some(&EnvironmentTrust::Trust)
        );
    }
}

#[cfg(test)]
mod auth_context_from_config_tests {
    use floxhub_client::auth::storage::{AuthContextStorageExt, CachedFacts};

    use super::*;

    /// Kerberos answers every startup question without a ticket, so the GSSAPI
    /// acquire must not happen until something needs a SPNEGO token. Reaching
    /// the ccache here would also make the test depend on a Kerberized host.
    #[test]
    fn kerberos_defers_the_ccache_read() {
        let credential =
            auth_context_from_config(&Config::default(), &flox_config::AuthnMode::Kerberos);

        assert_eq!(credential.cached_facts(), CachedFacts {
            logged_in: false,
            // Stated up front rather than read: both Kerberos arms agree, so
            // the ccache has nothing to add to the startup facts.
            kind: floxhub_client::CredentialKind::Kerberos,
            requires_login: false,
            expires_at: None,
            subject: None,
            // A principal would be a handle, but reading one is exactly the
            // ccache round trip this defers.
            handle: None,
            fingerprint: None,
        });
        // The reminder is about logging in to FloxHub, which kerberos mode
        // never does; answering it must not have cost a ticket.
        assert!(!credential.is_unauthenticated());
    }

    /// A token from the merged config is already in hand, so there is nothing
    /// to defer — deferring it would only add a layer over a value we hold.
    #[test]
    fn a_config_token_is_resolved_already() {
        let mut config = Config::default();
        config.flox.floxhub_token = Some("flox_pat_config-token".to_string());

        let credential = auth_context_from_config(&config, &flox_config::AuthnMode::Token);

        assert_eq!(credential.token_secret(), Some("flox_pat_config-token"));
    }

    /// An explicit empty `FLOX_FLOXHUB_TOKEN` masks saved credentials for one
    /// invocation, so an empty merged token is absent, not a credential.
    #[test]
    fn an_empty_config_token_is_not_logged_in() {
        let mut config = Config::default();
        config.flox.floxhub_token = Some(String::new());

        let credential = auth_context_from_config(&config, &flox_config::AuthnMode::Token);

        assert!(!credential.cached_facts().logged_in);
        assert!(credential.is_unauthenticated());
    }
}

#[cfg(test)]
mod flox_system_tests {
    use super::*;

    #[test]
    fn unset_override_is_the_compile_time_system() {
        assert_eq!(flox_system(None).unwrap(), env!("NIX_TARGET_SYSTEM"));
    }

    #[test]
    fn valid_override_replaces_the_compile_time_system() {
        for system in [
            "aarch64-darwin",
            "aarch64-linux",
            "x86_64-darwin",
            "x86_64-linux",
        ] {
            assert_eq!(flox_system(Some(system)).unwrap(), system);
        }
    }

    /// `PackageSystem` parses `invalid`, which the catalog cannot resolve for.
    #[test]
    fn invalid_override_is_an_error() {
        for value in ["", "invalid", "x86_64-windows", "X86_64-LINUX"] {
            let err = flox_system(Some(value)).unwrap_err();
            assert_eq!(
                err.to_string(),
                format!(
                    "'{value}' is not a valid _FLOX_SYSTEM; expected 'aarch64-darwin', 'aarch64-linux', 'x86_64-darwin' or 'x86_64-linux'."
                )
            );
        }
    }
}
