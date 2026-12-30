use std::borrow::Cow;
use std::io::{BufWriter, Write, stdout};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::{env, fs};

use anyhow::{Context, Result, anyhow, bail};
use bpaf::Bpaf;
use crossterm::tty::IsTty;
use flox_activations::hook::{bash_hook, fish_hook, tcsh_hook, zsh_hook};
use flox_config::{
    AutoActivationPreference,
    Config,
    EnvironmentPromptConfig,
    contains_glob_character,
};
use flox_core::activate::context::{
    ActivateCtx,
    ActivateMode,
    AttachCtx,
    AttachProjectCtx,
    InvocationType,
};
use flox_core::activate::vars::FLOX_ACTIVATIONS_VERBOSITY_VAR;
use flox_core::activations::activation_state_dir_path;
use flox_core::data::System;
use flox_core::data::environment_ref::DEFAULT_NAME;
use flox_core::hook_actions::{PROMPT_HOOK_VERSION_ENV, prompt_hook_version_mismatched};
use flox_core::traceable_path;
use flox_core::util::message::escape_control_chars;
use flox_events::{CliEnvironmentActivatePayload, EventKind, EventsHub};
use flox_manifest::interfaces::{AsLatestSchema, AsWritableManifest, WriteManifest};
use flox_manifest::lockfile::Lockfile;
use flox_manifest::parsed::Inner;
use flox_manifest::parsed::common::IncludeDescriptor;
use flox_manifest::{Manifest, MigratedTypedOnly};
use flox_rust_sdk::flox::Flox;
use flox_rust_sdk::models::environment::floxmeta_branch::BranchOrd;
use flox_rust_sdk::models::environment::generations::{GenerationId, GenerationsExt};
use flox_rust_sdk::models::environment::managed_environment::DivergedMetadata;
use flox_rust_sdk::models::environment::{
    ConcreteEnvironment,
    Environment,
    EnvironmentError,
    UpgradeResult,
    find_dot_flox_parent,
};
use flox_rust_sdk::providers::lock_manifest::LockResult;
use flox_rust_sdk::providers::services::process_compose::{PROCESS_COMPOSE_BIN, ProcessStates};
use flox_rust_sdk::providers::upgrade_checks::UpgradeInformationGuard;
use flox_rust_sdk::utils::FLOX_INTERPRETER;
use indoc::{formatdoc, indoc};
use shell_gen::ShellWithPath;
use toml_edit::Key;
use tracing::{debug, trace, warn};

use super::{
    EnvironmentSelect,
    UninitializedEnvironment,
    activated_environments,
    environment_description,
    environment_select,
};
use crate::commands::check_for_upgrades::spawn_detached_check_for_upgrades_process;
use crate::commands::general::update_config_with_query;
use crate::commands::services::ServicesCommandsError;
use crate::commands::{
    EnvironmentSelectError,
    NoEnvironmentError,
    SHELL_COMPLETION_COMMAND,
    SHELL_COMPLETION_FILE,
    ensure_environment_trust,
    render_composition_manifest,
    uninitialized_environment_description,
};
use crate::utils::detect_shell::{detect_shell_for_in_place, detect_shell_for_subshell};
use crate::utils::errors::format_diverged_metadata;
use crate::utils::events::{env_detail_from_concrete, env_detail_from_concrete_without_lineage};
use crate::utils::markdown::render_markdown_to_stderr;
use crate::utils::upgrade_output::{count_upgrade_categories, format_upgrade_summary};
use crate::utils::{FLOX_ACTIVATIONS_BIN, flox_bin_for_hook, message};
use crate::{Exit, environment_subcommand_metric, subcommand_metric, utils};

#[derive(Debug, Clone, Bpaf)]
pub enum CommandSelect {
    ShellCommand {
        /// Shell command string to run in a subshell started in the activated environment
        #[bpaf(
            long("command"),
            short('c'),
            argument("cmd"),
            complete_shell(SHELL_COMPLETION_COMMAND)
        )]
        shell_command: String,
    },
    ExecCommand {
        /// Command to exec in the activated environment. This does not run any profile scripts
        #[bpaf(positional("cmd"), strict, complete_shell(SHELL_COMPLETION_COMMAND))]
        command: String,
        #[bpaf(positional("arg"), strict, complete_shell(SHELL_COMPLETION_FILE), many)]
        args: Vec<String>,
    },
}

#[derive(Bpaf, Clone)]
pub enum Activate {
    /// Print the Flox prompt hook without activating an environment
    #[bpaf(command("print-hook"))]
    PrintHook,

    Environment {
        #[bpaf(external(environment_select), fallback(Default::default()))]
        environment: EnvironmentSelect,

        #[bpaf(external(activate_subcommand_or_options))]
        subcommand_or_options: ActivateSubcommandOrOptions,
    },
}

impl Activate {
    /// Centrally-derived subcommand string for this invocation. Returns
    /// the `activate::allow` / `activate::deny` form for the auto-activate
    /// permission-management sub-commands, preserving the join-key
    /// continuity the legacy `environment_subcommand_metric!` stream
    /// already used, and `activate::print-hook` for `print-hook`.
    pub fn subcommand_name(&self) -> &'static str {
        match self {
            Self::PrintHook => "activate::print-hook",
            Self::Environment {
                subcommand_or_options: ActivateSubcommandOrOptions::AutoActivate { auto_activate },
                ..
            } => match auto_activate {
                AutoActivate::Allow => "activate::allow",
                AutoActivate::Deny => "activate::deny",
            },
            Self::Environment {
                subcommand_or_options: ActivateSubcommandOrOptions::ActivateOptions { .. },
                ..
            } => "activate",
        }
    }

    /// Whether the prompt hook launched this activation for a directory it
    /// entered, rather than the user running it.
    pub fn launched_by_hook(&self) -> bool {
        matches!(
            self,
            Self::Environment {
                subcommand_or_options: ActivateSubcommandOrOptions::ActivateOptions { options },
                ..
            } if options.from_hook
        )
    }

    fn print_hook(config: &Config) -> Result<()> {
        if config.flox.disable_hook.unwrap_or(false) {
            bail!(indoc! {"
                The Flox prompt hook is disabled ('disable_hook = true').
                Re-enable it with 'flox config --delete disable_hook', then restart your shell."});
        }
        let prompt_hook_version = env::var(PROMPT_HOOK_VERSION_ENV).ok();
        if prompt_hook_version_mismatched(prompt_hook_version.as_deref()) {
            bail!(indoc! {"
                This shell's Flox prompt hook was set up by an incompatible version of Flox.
                Restart your shell to pick up the current version."});
        }
        let shell = detect_shell_for_in_place()?;
        let flox_bin = flox_bin_for_hook(&shell);
        let script = match shell {
            ShellWithPath::Bash(_) => bash_hook(&flox_bin),
            ShellWithPath::Zsh(_) => zsh_hook(&flox_bin),
            ShellWithPath::Fish(_) => fish_hook(&flox_bin, config.flox.auto_activate_fish_mode),
            ShellWithPath::Tcsh(_) => tcsh_hook(&flox_bin),
        };
        stdout().write_all(script.as_bytes())?;
        Ok(())
    }
}

#[derive(Bpaf, Clone)]
pub enum ActivateSubcommandOrOptions {
    AutoActivate {
        #[bpaf(external(auto_activate))]
        auto_activate: AutoActivate,
    },

    ActivateOptions {
        #[bpaf(external(activate_options))]
        options: ActivateOptions,
    },
}

#[derive(Bpaf, Debug, Clone, Copy)]
pub enum AutoActivate {
    /// Allow auto-activation for an environment
    #[bpaf(command)]
    Allow,

    /// Deny auto-activation for an environment
    #[bpaf(command)]
    Deny,
}

#[derive(Bpaf, Clone)]
pub struct ActivateOptions {
    /// Trust a remote environment temporarily for this activation, including
    /// the includes of any remote environments.
    #[bpaf(long, short)]
    pub trust: bool,

    /// Print an activation script to stdout instead of spawning a subshell
    #[bpaf(long("print-script"), short, hide)]
    pub print_script: bool,

    /// Whether to start services when activating the environment
    #[bpaf(long, short)]
    pub start_services: bool,

    /// Suppress automatic service startup even if configured in manifest
    #[bpaf(long)]
    pub no_start_services: bool,

    /// Add the environment's sbin directory to PATH, in addition to bin
    #[bpaf(long("add-sbin"))]
    pub add_sbin: bool,

    /// Activate the environment in either "dev" or "run" mode.
    /// Overrides the "options.activate.mode" setting in the manifest.
    #[bpaf(short, long)]
    pub mode: Option<ActivateMode>,

    /// Activate a FloxHub environment at a specific generation.
    #[bpaf(long, short)]
    pub generation: Option<GenerationId>,

    /// Set by the prompt hook on the activations it launches.
    #[bpaf(long("from-hook"), hide)]
    pub from_hook: bool,

    #[bpaf(external(command_select), optional)]
    pub command: Option<CommandSelect>,
}

impl ActivateOptions {
    /// Validate that `--start-services` and `--no-start-services` are not
    /// used together, since they are mutually exclusive.
    fn validate_service_flags(&self) -> Result<()> {
        if self.start_services && self.no_start_services {
            bail!("--start-services and --no-start-services are mutually exclusive");
        }
        Ok(())
    }
}

impl Activate {
    pub async fn handle(self, config: Config, flox: Flox) -> Result<()> {
        match self {
            Self::PrintHook => Self::print_hook(&config),
            Self::Environment {
                environment,
                subcommand_or_options: ActivateSubcommandOrOptions::AutoActivate { auto_activate },
            } => {
                Self::handle_auto_activation_subcommand(environment, auto_activate, config, flox)
                    .await
            },
            Self::Environment {
                environment,
                subcommand_or_options: ActivateSubcommandOrOptions::ActivateOptions { options },
            } => Self::handle_activation(environment, options, config, flox).await,
        }
    }

    async fn handle_activation(
        environment: EnvironmentSelect,
        options: ActivateOptions,
        mut config: Config,
        mut flox: Flox,
    ) -> Result<()> {
        options.validate_service_flags()?;

        let concrete_environment = match environment
            .to_concrete_environment(&mut flox, options.generation)
            .await
        {
            Ok(concrete_environment) => concrete_environment,
            // Dedicated hinted error: surfaces the `flox init` suggestion here
            // (and classifies as env_not_found) without other commands' generic
            // "no environment" output gaining the hint.
            Err(EnvironmentSelectError::EnvNotFoundInCurrentDirectory) => {
                Err(NoEnvironmentError::CurrentDirectory)?
            },
            Err(EnvironmentSelectError::Anyhow(e)) => Err(e)?,
            Err(e) => Err(e)?,
        };

        environment_subcommand_metric!(
            "activate",
            concrete_environment,
            start_services = options.start_services,
            mode = options
                .mode
                .clone()
                .unwrap_or(ActivateMode::Dev)
                .to_string()
        );

        // Both telemetry stacks emit in parallel through the dormant
        // phase; the new-pipeline mirrors below are no-ops in production
        // until the cutover PR installs an `EventsHub` client.
        //
        // This v2 emit sits at the same dispatch point as the legacy
        // `environment_subcommand_metric!` above — before the remote-trust
        // check below — to mirror it 1:1 (parity contract). The activation
        // *outcome* is carried on `cli.command_completed` (exit_code), not by
        // the presence of this dispatch-time event, so emitting before a
        // possible trust decline is intentional, not a logged false success.
        let v2_env_detail = env_detail_from_concrete_without_lineage(&concrete_environment);
        let v2_mode = options
            .mode
            .clone()
            .unwrap_or(ActivateMode::Dev)
            .to_string();
        if let Err(err) = EventsHub::global().record_event(EventKind::CliEnvironmentActivate(
            CliEnvironmentActivatePayload::new(v2_env_detail)
                .with_start_services(options.start_services)
                .with_mode(v2_mode),
        )) {
            debug!(error = %err, "Failed to record v2 event");
        }

        if let ConcreteEnvironment::Remote(ref env) = concrete_environment
            && !options.trust
        {
            ensure_environment_trust(
                &mut config,
                &flox,
                &env.env_ref(),
                false,
                &env.manifest_without_migrating(&flox)?
                    .as_writable()
                    .to_string(),
            )
            .await?;
        }

        let invocation_type = match options.command {
            None => {
                if options.print_script || !stdout().is_tty() {
                    InvocationType::InPlace
                } else {
                    InvocationType::Interactive
                }
            },
            Some(CommandSelect::ExecCommand {
                ref command,
                ref args,
            }) => {
                if command.is_empty() {
                    bail!("empty command provided");
                } else {
                    let mut exec_command = vec![command.clone()];
                    exec_command.extend(args.iter().cloned());
                    InvocationType::ExecCommand(exec_command)
                }
            },
            Some(CommandSelect::ShellCommand { ref shell_command }) => {
                InvocationType::ShellCommand(shell_command.clone())
            },
        };

        options
            .activate(
                config,
                flox,
                concrete_environment,
                invocation_type,
                Vec::new(),
                Some(&environment),
            )
            .await
    }

    async fn handle_auto_activation_subcommand(
        environment: EnvironmentSelect,
        subcommand: AutoActivate,
        config: Config,
        mut flox: Flox,
    ) -> Result<()> {
        // Resolve the project before opening `.flox`, which may itself be a symlink.
        let environment = match environment {
            EnvironmentSelect::Unspecified => {
                let dir = find_dot_flox_parent(&env::current_dir()?)?
                    .ok_or(EnvironmentSelectError::EnvNotFoundInCurrentDirectory)?;
                EnvironmentSelect::Dir(dir)
            },
            EnvironmentSelect::Dir(dir) => EnvironmentSelect::Dir(dir.canonicalize()?),
            other => other,
        };
        let concrete_environment = environment
            .to_concrete_environment(&mut flox, None)
            .await
            .context("Failed to find environment")?;
        let env_dir = concrete_environment.parent_path()?;
        let project_dir = match &environment {
            EnvironmentSelect::Dir(dir) => dir,
            _ => &env_dir,
        };

        let (verb, preference) = match subcommand {
            AutoActivate::Allow => {
                environment_subcommand_metric!("activate::allow", concrete_environment);
                ("allowed", AutoActivationPreference::Allow)
            },
            AutoActivate::Deny => {
                environment_subcommand_metric!("activate::deny", concrete_environment);
                ("denied", AutoActivationPreference::Deny)
            },
        };
        write_auto_activation_preference(&config.flox.config_dir, project_dir, preference)?;

        let description = if project_dir == &env_dir {
            environment_description(&concrete_environment)?
        } else {
            format!("'{}'", escape_control_chars(project_dir.display()))
        };
        message::updated(formatdoc! {"
            Auto-activation {verb} for {description}.
        "});

        // The decision is recorded, but auto-activation relies on the prompt
        // hook to act on it. Warn if the hook is disabled so the user isn't
        // surprised that nothing auto-activates.
        if config.flox.disable_hook.unwrap_or(false) {
            message::warning(formatdoc! {"
                The Flox prompt hook is disabled ('disable_hook = true'), so auto-activation will not run.
                Re-enable it with 'flox config --delete disable_hook'.
            "});
        }

        Ok(())
    }
}

impl ActivateOptions {
    /// This function contains the bulk of the implementation for
    /// Activate::handle,
    /// but it allows us to create an activation for use by `services start` or
    /// `services restart`.
    ///
    /// The `services_for_ephemeral_activation` parameter specifies services to start with an
    /// ephemeral activation. If non-empty, the activation runs ephemerally (waits for output
    /// rather than exec'ing). If empty and `self.start_services` is true, all services for the
    /// current system will be started with a non-ephemeral activation.
    ///
    /// `environment_select` is the environment the user selected, for an activation
    /// that notifies about available upgrades and starts a new upgrade check.
    /// `services` activations pass `None` and do neither.
    pub async fn activate(
        self,
        mut config: Config,
        flox: Flox,
        mut concrete_environment: ConcreteEnvironment,
        invocation_type: InvocationType,
        services_for_ephemeral_activation: Vec<String>,
        environment_select: Option<&EnvironmentSelect>,
    ) -> Result<()> {
        ensure_prompt_hook_version_compatible_for_activate()?;

        let now_active = UninitializedEnvironment::from_concrete_environment(&concrete_environment);

        // Several projects can share one environment, but it can occupy
        // only one layer of the activation stack.
        let mut flox_active_environments = activated_environments();
        let already_active = flox_active_environments.is_active(&now_active);
        if self.from_hook && already_active {
            return Ok(());
        }

        // Read before `lockfile()`, which may re-lock and overwrite them.
        let old_lockfile = concrete_environment.existing_lockfile(&flox)?;
        let former_default_systems_notice =
            message::FormerDefaultSystemsNotice::new(&concrete_environment, &flox);
        let lockfile = match concrete_environment.lockfile(&flox)? {
            LockResult::Changed(lockfile) => {
                message::print_overridden_manifest_fields(&lockfile);
                message::print_default_systems_changed(old_lockfile.as_ref(), &lockfile);
                lockfile
            },
            LockResult::Unchanged(lockfile) => lockfile,
        };
        // Activation execs into the shell, which would never drop it.
        drop(former_default_systems_notice);
        let manifest = &lockfile.migrated_manifest()?;

        // After locking, so the setting and the lockfile the notice compares
        // against both reflect the current manifest.
        if let Some(environment_select) = environment_select {
            if (invocation_type == InvocationType::Interactive
                || invocation_type == InvocationType::InPlace)
                && config.flox.upgrade_notifications.unwrap_or(true)
                && manifest
                    .as_latest_schema()
                    .options
                    .activate
                    .upgrade_notifications
                    .unwrap_or(true)
            {
                // Read the results of a previous upgrade check
                // and print a message if an upgrade is available.
                notify_upgrades_if_available(
                    &flox,
                    &concrete_environment,
                    &lockfile,
                    environment_select,
                )?;
            } else {
                debug!("Upgrade notification disabled");
            }

            // Spawn a detached process to check for upgrades in the background.
            // Spawned after the notice has read the previous results, which
            // the new check may overwrite.
            spawn_detached_check_for_upgrades_process(
                &now_active,
                None,
                &concrete_environment.log_path()?,
                None,
            )?;
        }

        // `manifest` is already the merged (composer-only) manifest, so an
        // included environment's description never surfaces here.
        //
        // Only the interactive shell prints it: `InPlace`
        // (`eval "$(flox activate)"`), `ExecCommand` and `ShellCommand` all
        // write to a stdout the caller parses or evals, where an extra
        // rendered block would corrupt that output.
        if matches!(invocation_type, InvocationType::Interactive)
            && let Some(description) = manifest.as_latest_schema().description.as_deref()
        {
            // glow renders onto stderr itself, where `message::` output
            // also goes. Every way it can fail is a problem with this
            // invocation or the installation -- a missing binary, a style
            // or width argument it rejects -- never anything about the
            // author's Markdown, which it renders as best it can. So a
            // failure is worth reporting rather than papering over by
            // dumping the raw source, which looks merely untidy and hides
            // the real fault.
            match render_markdown_to_stderr(description, message::terminal_width()) {
                // glow's render ends flush against its last line of text, so
                // without this the description runs straight into whatever
                // activation prints next.
                Ok(()) => eprintln!(),
                Err(err) => message::warning(format!(
                    "Could not render the environment description.\n{err}"
                )),
            }
        }

        if !self.trust
            && let Some(compose) = &lockfile.compose
        {
            for include in &compose.include {
                if let IncludeDescriptor::Remote { ref remote, .. } = include.descriptor {
                    ensure_environment_trust(
                        &mut config,
                        &flox,
                        remote,
                        true,
                        &render_composition_manifest(&include.manifest)?,
                    )
                    .await?;
                }
            }
        }

        // breadcrumb metric to estimate use of composition
        let has_includes = lockfile.compose.is_some();
        subcommand_metric!("activate", "has_includes" = has_includes);

        // Read env detail after locking so package_count reflects the packages
        // this activation locked — a never-locked path env has no lockfile until
        // now — and so a declined-trust or lock-error abort above performs no
        // lineage git I/O for an event that is never emitted.
        let v2_env_detail = env_detail_from_concrete(&flox, &concrete_environment);

        if let Err(err) = EventsHub::global().record_event(EventKind::CliEnvironmentActivate(
            CliEnvironmentActivatePayload::new(v2_env_detail.clone())
                .with_has_includes(has_includes),
        )) {
            debug!(error = %err, "Failed to record v2 event");
        }

        let rendered_env_path_result = concrete_environment.rendered_env_links(&flox);
        let rendered_env_path = match rendered_env_path_result {
            Err(EnvironmentError::Core(err)) if err.is_incompatible_system_error() => {
                let mut message = format!(
                    "This environment is not yet compatible with your system ({system}).",
                    system = flox.system
                );

                if let ConcreteEnvironment::Remote(remote) = &concrete_environment {
                    message.push_str("\n\n");
                    message.push_str(&format!(
                    "Use 'flox pull --force {}/{}' to update and verify this environment on your system.",
                    remote.owner(),
                    remote.name()));
                }

                bail!("{message}")
            },
            other => other?,
        };

        // Must not be evaluated inline with the macro or we'll leak TRACE logs
        // for reasons unknown.
        let lockfile_version = lockfile.version();
        subcommand_metric!("activate#version", lockfile_version = lockfile_version);

        // The new pipeline drops the legacy `activate#version` pseudo-
        // subcommand and rides `lockfile_version` on a real
        // `cli.environment.activate` event instead.
        if let Err(err) = EventsHub::global().record_event(EventKind::CliEnvironmentActivate(
            CliEnvironmentActivatePayload::new(v2_env_detail.clone())
                .with_lockfile_version(lockfile_version.to_string())
                .with_manifest_version(lockfile.manifest_schema_version().to_string()),
        )) {
            debug!(error = %err, "Failed to record v2 event");
        }

        let mode = self.mode.clone().unwrap_or(
            manifest
                .as_latest_schema()
                .options
                .activate
                .mode
                .clone()
                .unwrap_or_default(),
        );
        let mode_link_path = rendered_env_path.clone().for_mode(&mode);
        let store_path = fs::read_link(&mode_link_path).with_context(|| {
            format!(
                "a symlink at {} was just created and should still exist",
                mode_link_path.display()
            )
        })?;

        let interpreter_path = {
            let path = FLOX_INTERPRETER.clone();
            tracing::debug!(
                interpreter = "bundled",
                path = traceable_path(&path),
                "setting interpreter"
            );
            path
        };

        if already_active {
            debug!(
                "Environment is already active: environment={}. Not adding to active environments",
                now_active.bare_description()
            );
            if invocation_type == InvocationType::Interactive {
                return Err(anyhow!(
                    "Environment {} is already active",
                    uninitialized_environment_description(&now_active)?
                ));
            }
        } else {
            // Add to _FLOX_ACTIVE_ENVIRONMENTS so we can detect what environments are active.
            let layer = flox_active_environments.set_last_active(
                now_active.clone(),
                self.generation,
                mode.clone(),
            );
            if self.from_hook
                && let Some(EnvironmentSelect::Dir(dir)) = environment_select
                && layer.project_dir() != Some(dir)
            {
                // The hook supplies the canonical directory found during discovery.
                layer.auto_activation_dir = Some(dir.clone());
            }
        };

        // Determine values for `set_prompt` and `hide_default_prompt`, taking
        // deprecated `shell_prompt` into account
        let (set_prompt, hide_default_prompt) = match (
            config.flox.set_prompt,
            config.flox.hide_default_prompt,
            &config.flox.shell_prompt,
        ) {
            (None, None, Some(EnvironmentPromptConfig::ShowAll)) => (true, false),
            (None, None, Some(EnvironmentPromptConfig::HideDefault)) => (true, true),
            (None, None, Some(EnvironmentPromptConfig::HideAll)) => (false, false),
            (Some(_), _, Some(_)) | (_, Some(_), Some(_)) => bail!(indoc! {"
                'shell_prompt' has been deprecated and cannot be set when 'set_prompt' or
                'hide_default_prompt' is set.

                Remove 'shell_prompt' with 'flox config --delete shell_prompt'
            "}),
            (set_prompt, hide_default_prompt, _) => (
                set_prompt.unwrap_or(true),
                hide_default_prompt.unwrap_or(false),
            ),
        };

        // We don't have access to the current PS1 (it's not exported), so we
        // can't modify it. Instead set FLOX_PROMPT_ENVIRONMENTS and let the
        // activation script set PS1 based on that.
        let flox_prompt_environments =
            Self::make_prompt_environments(hide_default_prompt, &flox_active_environments);

        let prompt_color_1 = env::var("FLOX_PROMPT_COLOR_1")
            .unwrap_or(utils::colors::INDIGO_400.to_ansi256().to_string());
        let prompt_color_2 = env::var("FLOX_PROMPT_COLOR_2")
            .unwrap_or(utils::colors::INDIGO_300.to_ansi256().to_string());

        let socket_path = concrete_environment.services_socket_path(&flox)?;

        let flox_env_cuda_detection = match manifest.as_latest_schema().options.cuda_detection {
            Some(false) => "0", // manifest opts-out
            _ => "1",           // default to enabling CUDA
        };

        let add_sbin = self.add_sbin;

        // Determine services to start with a new process-compose
        let is_ephemeral = !services_for_ephemeral_activation.is_empty();
        let services_to_start = if is_ephemeral {
            services_for_ephemeral_activation
        } else {
            self.services_to_start(manifest, &flox.system, &socket_path)
        };
        debug!(
            is_ephemeral,
            ?services_to_start,
            "setting service variables"
        );

        let shell = if invocation_type == InvocationType::InPlace {
            detect_shell_for_in_place()?
        } else {
            detect_shell_for_subshell()
        };
        // `InvocationType`'s Display projects through `InvocationKind`, so the
        // command behind `-c` / `--` is dropped rather than reported.
        let invocation_kind = invocation_type.to_string();
        subcommand_metric!(
            "activate",
            "shell" = shell.to_string(),
            "invocation_type" = invocation_kind.clone()
        );

        // Runs before `command.exec()`, so the buffered event is flushed
        // synchronously by the pre-exec emit + flush block below
        // (spec AC #5).
        if let Err(err) = EventsHub::global().record_event(EventKind::CliEnvironmentActivate(
            CliEnvironmentActivatePayload::new(v2_env_detail.clone())
                .with_shell(shell.to_string())
                .with_invocation_type(invocation_kind),
        )) {
            debug!(error = %err, "Failed to record v2 event");
        }

        let core = AttachCtx {
            // Don't rely on FLOX_ENV in the environment when we explicitly know
            // what it should be. This is necessary for nested activations where an
            // outer export of FLOX_ENV would be inherited by the inner activation.
            env: mode_link_path.to_string_lossy().to_string(),
            env_cache: concrete_environment.cache_path()?.into_inner(),
            env_description: now_active.bare_description(),
            flox_active_environments: flox_active_environments.to_string(),
            prompt_color_1,
            prompt_color_2,
            flox_prompt_environments,
            set_prompt,
            flox_env_cuda_detection: flox_env_cuda_detection.to_string(),
            add_sbin,
            interpreter_path,
        };

        let dot_flox_path = concrete_environment.dot_flox_path().to_path_buf();

        let project = AttachProjectCtx {
            env_project: concrete_environment.project_path()?,
            dot_flox_path: dot_flox_path.clone(),
            flox_env_log_dir: concrete_environment.log_path()?.to_path_buf(),
            flox_services_socket: socket_path,
            process_compose_bin: PathBuf::from(&*PROCESS_COMPOSE_BIN),
            services_to_start,
        };

        let activation_state_dir = activation_state_dir_path(&flox.runtime_dir, &dot_flox_path);

        // Which modes announce.
        //
        // A subshell activation has always announced unconditionally, and
        // callers depend on that, so it keeps doing so.
        //
        // Every other mode is newly announcing here, and each of them can also
        // be driven by a program rather than a person: `eval "$(flox activate)"`
        // from a script, `flox activate -- <CMD>` from CI. Requiring a terminal
        // on stderr is what separates the two cases — a human watching, or a
        // program collecting output something else will parse.
        //
        // That condition is also what lets the most invisible path speak.
        // direnv's `use flox` activates via `flox activate -- direnv dump`, and
        // direnv leaves stderr attached to the user's terminal (which is why its
        // own `direnv: loading` lines are visible) while capturing only stdout.
        // It is the one path where the prompt can never speak for Flox: exec
        // mode renders no shell rc, so `set-prompt` never runs, and direnv
        // declines to export `PS1` at all.
        //
        // An environment that is already active is not announced again: the
        // shell is not transitioning anywhere, it is re-running an activation
        // it already has — a nested shell re-sourcing an rc file, or a second
        // in-place activation of the same environment.
        //
        // Environments named `default` are excluded for the same reason
        // `hide_default_prompt` exists: the default environment is ambient
        // rather than a place you arrived at, so its activation is not a
        // transition worth reporting — and an rc-file activation of it would
        // otherwise announce itself in every new shell.
        // `-q` is resolved here rather than in `flox-activations`, which has no
        // quiet mode of its own: the verbosity it receives below is clamped to
        // `max(0)`, so a negative (quieter) verbosity never reaches it. Deciding
        // here keeps the one place that knows the user's real verbosity as the
        // one place that decides, and makes `flox -q activate` silent.
        let mode_announces = match invocation_type {
            InvocationType::Interactive => true,
            InvocationType::InPlace
            | InvocationType::ShellCommand(_)
            | InvocationType::ExecCommand(_) => std::io::stderr().is_tty(),
        };
        let announce_activation = mode_announces
            && !already_active
            && flox.verbosity >= 0
            && now_active.name().as_ref() != DEFAULT_NAME;

        let flox_bin = flox_bin_for_hook(&shell);
        let activate_data = ActivateCtx {
            flox_activate_store_path: store_path.to_string_lossy().to_string(),
            attach_ctx: core,
            project_ctx: Some(project),
            activation_state_dir,
            mode,
            shell,
            invocation_type: Some(invocation_type),
            env_pointer: serde_json::to_string(&now_active)
                .context("could not serialize the environment pointer")?,
            remove_after_reading: true,
            metrics_uuid: flox.metrics_device_uuid,
            disable_hook: config.flox.disable_hook.unwrap_or(false),
            flox_bin,
            auto_activate_fish_mode: config.flox.auto_activate_fish_mode,
            announce_activation,
        };

        let tempfile = tempfile::NamedTempFile::new_in(flox.temp_dir)?;

        let writer = BufWriter::new(&tempfile);
        serde_json::to_writer_pretty(writer, &activate_data)?;
        let (_, tempfile) = tempfile.keep()?;

        // `flox-activations` doesn't really have a "quiet" mode, so it makes
        // more sense for 0 to be the default rather than 1.
        let verbosity_num = flox.verbosity.max(0) as u32;
        let mut command = std::process::Command::new(&*FLOX_ACTIVATIONS_BIN);
        // The activation, and the shell it starts, must not inherit the
        // certificate paths the TLS library may have written into this
        // process since startup.
        flox_core::util::restore_startup_tls_env(&mut command);
        command
            .env(FLOX_ACTIVATIONS_VERBOSITY_VAR, format!("{verbosity_num}"))
            .arg("activate")
            .arg("--activate-data")
            .arg(tempfile);

        if is_ephemeral {
            debug!("running ephemeral activation command: {:?}", command);
            let output = command
                .stderr(Stdio::piped())
                .stdout(Stdio::piped())
                .output()?;
            if !output.status.success() {
                // flox-activations formats its own errors
                // We might be able to just use Stdio::inherit above but I'm not
                // 100% flox-activations will only print in the error case
                eprint!("{}", String::from_utf8_lossy(&output.stderr));
                Err(Exit(1))?;
            }
            trace!(
                "ephemeral activation stderr:\n{}",
                String::from_utf8_lossy(&output.stderr)
            );
            Ok(())
        } else {
            debug!("running activation command: {:?}", command);
            // `command.exec()` replaces this process, so the dispatcher's
            // end-of-`cli_worker` `command_completed` emit will never run.
            // Sending is left to a detached child, which survives the exec.
            super::record_completed_and_spawn_if_due(&config, "activate");
            // exec should never return
            // TODO: did this break in-place metrics?
            Err(command.exec().into())
        }
    }

    /// Determine which services to start on activation.
    ///
    /// Services are started when `--start-services` is set or when the manifest
    /// has `[services] auto-start = true` and `--no-start-services` is not set.
    ///
    /// Returns an empty list (with a warning) if:
    /// - Neither flag nor manifest requests service startup
    /// - No services are defined in the manifest
    /// - No services are defined for the current system
    /// - Services are already running
    fn services_to_start(
        &self,
        manifest: &Manifest<MigratedTypedOnly>,
        system: &System,
        socket_path: &Path,
    ) -> Vec<String> {
        let manifest_services = &manifest.as_latest_schema().services;
        let auto_start = manifest_services.auto_start == Some(true);

        let should_start = self.start_services || (auto_start && !self.no_start_services);
        if !should_start {
            return Vec::new();
        }

        // Only emit warnings for conditions the user can act on when they
        // explicitly requested service startup via `--start-services`. When
        // auto-start triggers silently on every activation, these messages
        // would be noisy and surprising.
        let warn = self.start_services;

        if manifest_services.inner().is_empty() {
            message::warning(ServicesCommandsError::NoDefinedServices);
            return Vec::new();
        }

        let services_for_system = manifest_services.copy_for_system(system);
        if services_for_system.inner().is_empty() {
            if warn {
                message::warning(ServicesCommandsError::NoDefinedServicesForSystem {
                    system: system.clone(),
                });
            }
            return Vec::new();
        }

        let has_running_services = ProcessStates::read(socket_path)
            .map(|states| states.iter().any(|p| p.is_running))
            .unwrap_or(false);

        if has_running_services {
            if warn {
                message::warning("Skipped starting services, services are already running");
            }
            return Vec::new();
        }

        let names = services_for_system.inner().keys().cloned().collect();
        // Dependencies must be requested before their dependents so the
        // process manager defers on them; see `Services::start_order`.
        services_for_system.start_order(names)
    }

    /// Construct the environment list for the shell prompt
    ///
    /// [`None`] if the prompt is disabled, or filters removed all components.
    fn make_prompt_environments(
        hide_default_prompt: bool,
        flox_active_environments: &super::ActiveEnvironments,
    ) -> String {
        let prompt_envs: Vec<_> = flox_active_environments
            .iter()
            .filter_map(|env| {
                if hide_default_prompt && env.name().as_ref() == DEFAULT_NAME {
                    return None;
                }
                // Deliberately narrower than `bare_description()`, which
                // still backs the activation announcements and the exported
                // `FLOX_ENV_DESCRIPTION` variable with the full `owner/name`
                // form.
                Some(env.name().to_string())
            })
            .collect();

        prompt_envs.join(" ")
    }
}

/// Fail closed rather than run any activation from a different Flox version
/// in a shell that already carries `_FLOX_PROMPT_HOOK_VERSION`. The marker
/// versions the whole shell-side protocol, and every activation mode consumes
/// some of that inherited state — even a one-shot `flox activate -- cmd`
/// embeds the shell's `_FLOX_HOOK_DIFF` in the diff it computes and reads
/// `_FLOX_ACTIVE_ENVIRONMENTS` on deactivation — so this guard runs before
/// the invocation type is examined rather than only for activations that
/// persist a layer on the prompt hook.
///
/// An unset marker (fresh shell) or one whose version part matches are both
/// safe to proceed on; only a marker that is set with a different version
/// means this shell was set up by another version of Flox. The error lists
/// the environments active in this shell so the user knows which ones to
/// re-activate after restarting.
///
/// `flox-activations activate` has its own fail-closed check for invocations
/// that don't go through the flox binary (e.g. container entrypoints).
fn ensure_prompt_hook_version_compatible_for_activate() -> Result<()> {
    let prompt_hook_version = env::var(PROMPT_HOOK_VERSION_ENV).ok();
    if prompt_hook_version_mismatched(prompt_hook_version.as_deref()) {
        let active_environment_names = activated_environments()
            .iter()
            .map(|env| env.bare_description())
            .collect::<Vec<_>>()
            .join(", ");
        let active_environments_line = if active_environment_names.is_empty() {
            String::new()
        } else {
            format!("Active environments: {active_environment_names}\n")
        };
        bail!(formatdoc! {"
            This shell has activated environments from an incompatible version of Flox.
            {active_environments_line}Restart your shell, then activate again.
        "});
    }

    Ok(())
}

/// Notify the user of available upgrades
///
/// Upon activation flox will start a detached process to check for upgrades.
/// Future activations will be able to read the upgrade information from a file
/// and notify the user if there are any upgrades available using this function.
/// See [spawn_detached_check_for_upgrades_process] for more information
/// on the upgrade check process.
///
/// This function reads the upgrade information for a given environment,
/// and prints a message to the user if the upgrade information is still applicable
/// to the current environment -- based on `lockfile`, the lockfile being activated,
/// and indicating that upgrades are available -- and the environment isn't
/// already active, to prevent immediate duplications.
///
/// There is no refractory period for upgrade notifications,
/// i.e. we message _every_ time this function is called by `flox activate`.
/// The motivation for this is to provide deterministic behavior,
/// compared to comparatively random display of upgrade messages every hour or so.
/// For example, when a user activates an environment and sees a message,
/// but doesn't act on it, they should see the message again next time they activate,
/// so they are not wondering whether upgrades may have been applied automatically.
/// To make this less annoying, we tried to make the message as unobtrusive as possible.
fn notify_upgrades_if_available(
    flox: &Flox,
    environment: &ConcreteEnvironment,
    lockfile: &Lockfile,
    environment_select: &EnvironmentSelect,
) -> Result<()> {
    let current_environment = UninitializedEnvironment::from_concrete_environment(environment);
    let active_environments = activated_environments();
    if active_environments.is_active(&current_environment) {
        debug!("Not notifying user of upgrade, environment is already active");
        return Ok(());
    }

    // print a possible notification about environment upgrades first
    // (and avoid being skipped below because upgrade information is unavailable)
    notify_environment_upgrades(environment, environment_select)?;

    let upgrade_guard = UpgradeInformationGuard::read_in(environment.cache_path()?)?;

    let Some(info) = upgrade_guard.info() else {
        debug!("Not notifying user of upgrade, no upgrade information available");
        return Ok(());
    };

    let Some(upgrade_result) = info.upgrade_result() else {
        debug!("Not notifying user of upgrade, the last upgrade check failed");
        return Ok(());
    };

    notify_package_upgrades(
        flox,
        environment,
        lockfile,
        upgrade_result,
        environment_select,
    )?;

    Ok(())
}

fn notify_package_upgrades(
    flox: &Flox,
    environment: &ConcreteEnvironment,
    lockfile: &Lockfile,
    upgrade_result: &UpgradeResult,
    environment_select: &EnvironmentSelect,
) -> Result<()> {
    if upgrade_result.old_lockfile.as_ref() != Some(lockfile) {
        // todo: delete the info file?
        debug!("Not notifying user of upgrade, lockfile has changed since last check");
        return Ok(());
    }
    let diff = upgrade_result.diff();
    if diff.is_empty() {
        debug!("Not notifying user of upgrade, no changes in lockfile");
        return Ok(());
    }
    let description = environment_description(environment)?;
    let diff_for_system = upgrade_result.diff_for_system(&flox.system);
    if diff_for_system.is_empty() {
        message::verbose(formatdoc! {"
            Upgrades available for {description} on other systems.
            Use 'flox upgrade --dry-run' for details."});
        return Ok(());
    }
    // TODO: this doesn't capture the environment chosen by the user if we prompted
    let flags = environment_select
        .to_flags()
        .map(|flags| format!(" {}", flags.join(" ")))
        .unwrap_or("".to_string());
    let (version_changes, rebuilds) = count_upgrade_categories(&diff_for_system);
    let summary = format_upgrade_summary(version_changes, rebuilds);
    let message = formatdoc! {"
        {summary} available in {description}.
        Use 'flox upgrade --dry-run{flags}' for details.
    "};
    message::info(message);
    Ok(())
}

/// For remote environments only; check whether the environment state is equal
/// to our most recent view of the remote state on FloxHub.
/// This method itself **won't** query FloxHub but depends on side effects
/// of other operations (e.g. push, pull, * --upstream,
/// the async fetch of a previous activation) to avoid delays of activations,
/// or failures due to network disruptions.
fn notify_environment_upgrades(
    environment: &ConcreteEnvironment,
    environment_select: &EnvironmentSelect,
) -> Result<()> {
    if let ConcreteEnvironment::Path(_) = environment {
        debug!("Not notifying user of environment upgrades for local path environments");
        return Ok(());
    }

    let branch_ord = match environment {
        ConcreteEnvironment::Path(_) => unreachable!(),
        ConcreteEnvironment::Managed(managed_environment) => {
            managed_environment.compare_remote()?
        },
        ConcreteEnvironment::Remote(remote_environment) => remote_environment.compare_remote()?,
    };

    if branch_ord == BranchOrd::Equal {
        debug!("Not notifying user of environment upgrades, equal branches");
        return Ok(());
    }

    let (local_generations_metadata, remote_generations_metadata) = match environment {
        ConcreteEnvironment::Path(_) => unreachable!(),
        ConcreteEnvironment::Managed(managed_environment) => (
            managed_environment.generations_metadata(),
            managed_environment.remote_generations_metadata(),
        ),
        ConcreteEnvironment::Remote(remote_environment) => (
            remote_environment.generations_metadata(),
            remote_environment.remote_generations_metadata(),
        ),
    };

    let local_generations_metadata = match local_generations_metadata {
        Ok(metadata) => metadata.into_inner(),
        Err(error) => {
            warn!(%error, "Not notifying user of environment upgrades, could not get local state");
            return Ok(());
        },
    };

    let remote_generations_metadata = match remote_generations_metadata {
        Ok(metadata) => metadata.into_inner(),
        Err(error) => {
            warn!(%error, "Not notifying user of environment upgrades, could not get remote state");
            return Ok(());
        },
    };

    let branch_ord_description = match branch_ord {
        BranchOrd::Equal => unreachable!(),
        BranchOrd::Ahead => "ahead of",
        BranchOrd::Behind => "behind",
        BranchOrd::Diverged => "diverged from",
    };

    let history_peek = format_diverged_metadata(&DivergedMetadata {
        local: local_generations_metadata,
        remote: remote_generations_metadata.to_owned(),
    });

    // TODO: this doesn't capture the environment chosen by the user if we prompted
    let flags = environment_select
        .to_flags()
        .map(|flags| format!(" {}", flags.join(" ")))
        .unwrap_or("".to_string());

    let compensation_description = match branch_ord {
        BranchOrd::Equal => unreachable!(),
        BranchOrd::Ahead => format!("Use 'flox push{flags}' to update the environment on FloxHub."),
        BranchOrd::Behind => {
            format!("Use 'flox pull{flags}' to fetch updates from FloxHub.")
        },
        BranchOrd::Diverged => {
            format!(
                "Use 'flox pull|push --force{flags}' to fetch updates or update the environment on FloxHub."
            )
        },
    };

    let message = formatdoc! {"
        Local environment state is {branch_ord_description} FloxHub.

        {history_peek}

        {compensation_description}
    "};

    message::info(message);

    Ok(())
}

/// Write an auto-activation preference for a project directory (the directory
/// containing `.flox`) to the config under `auto_activate_environments`.
///
/// The directory is written as a single literal TOML key rather than spliced
/// into a dot-separated key string: a path can contain `.` (macOS temp dirs
/// live under paths like `/var/folders/...`, and project directories may have
/// names like `my.app`), which dotted-key parsing would shatter into several
/// nested tables.
///
/// `env_path` must be canonical so it matches the directories the prompt hook
/// discovers. Canonicalize the directory containing the `.flox` entry
/// before resolving that entry.
///
/// Refuses a directory whose path contains a glob character and writes
/// nothing. Lookup reads every key as a glob pattern, so such a key would also
/// apply to every other directory it matches, and escaping the key instead
/// would make it differ from the path that a hand-written key is compared to.
pub fn write_auto_activation_preference(
    config_dir: &Path,
    env_path: &Path,
    preference: AutoActivationPreference,
) -> Result<()> {
    if contains_glob_character(env_path) {
        let verb = match preference {
            AutoActivationPreference::Allow => "allow",
            AutoActivationPreference::Deny => "deny",
        };
        // The command quotes `'`, `"` and `\` itself, so only other characters
        // that `escape_control_chars` would escape make the path unprintable.
        let path = env_path.to_string_lossy();
        let without_quotes: String = path
            .chars()
            .filter(|c| !matches!(c, '\'' | '"' | '\\'))
            .collect();
        let quoted_dir = if escape_control_chars(&without_quotes) == without_quotes {
            path.replace('\\', "\\\\").replace('"', "\\\"")
        } else {
            "<PATH>".to_string()
        };
        let key = format!("auto_activate_environments.\"{quoted_dir}\"");
        let key = shell_escape::escape(Cow::Owned(key));
        bail!(
            "Can't store an auto-activation answer for '{}' because its path contains a glob character ('*', '?', '[' or ']').\n\
             A key for this path is read as a glob pattern, so it would also apply to every other directory that the pattern matches.\n\
             To store the answer for every directory that the pattern matches, run:\n  \
             $ flox config --set {key} {verb}",
            escape_control_chars(env_path.display()),
        );
    }
    let query = [
        Key::new("auto_activate_environments"),
        Key::new(env_path.to_string_lossy().into_owned()),
    ];
    update_config_with_query(config_dir, &query, Some(preference))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::sync::LazyLock;

    use flox_core::floxhub::{DEFAULT_FLOXHUB_URL, Floxhub};
    use flox_rust_sdk::models::environment::{
        DotFlox,
        EnvironmentPointer,
        ManagedPointer,
        PathPointer,
    };

    use super::*;
    use crate::commands::ActiveEnvironments;

    static DEFAULT_ENV: LazyLock<UninitializedEnvironment> = LazyLock::new(|| {
        UninitializedEnvironment::DotFlox(DotFlox {
            path: PathBuf::from(""),
            pointer: EnvironmentPointer::Path(PathPointer::new("default".parse().unwrap())),
        })
    });

    static NON_DEFAULT_ENV: LazyLock<UninitializedEnvironment> = LazyLock::new(|| {
        UninitializedEnvironment::DotFlox(DotFlox {
            path: PathBuf::from(""),
            pointer: EnvironmentPointer::Path(PathPointer::new("wichtig".parse().unwrap())),
        })
    });

    #[test]
    fn test_shell_prompt_empty_without_active_environments() {
        let active_environments = ActiveEnvironments::default();
        let prompt = ActivateOptions::make_prompt_environments(false, &active_environments);

        assert_eq!(prompt, "");
    }

    #[test]
    fn test_shell_prompt_default() {
        let mut active_environments = ActiveEnvironments::default();
        active_environments.set_last_active(DEFAULT_ENV.clone(), None, ActivateMode::Dev);

        // with `hide_default_prompt = false` we should see the default environment
        let prompt = ActivateOptions::make_prompt_environments(false, &active_environments);
        assert_eq!(prompt, "default".to_string());

        // with `hide_default_prompt = true` we should not see the default environment
        let prompt = ActivateOptions::make_prompt_environments(true, &active_environments);
        assert_eq!(prompt, "");
    }

    #[test]
    fn test_shell_prompt_mixed() {
        let mut active_environments = ActiveEnvironments::default();
        active_environments.set_last_active(DEFAULT_ENV.clone(), None, ActivateMode::Dev);
        active_environments.set_last_active(NON_DEFAULT_ENV.clone(), None, ActivateMode::Dev);

        // with `hide_default_prompt = false` we should see the default environment
        let prompt = ActivateOptions::make_prompt_environments(false, &active_environments);
        assert_eq!(prompt, "wichtig default".to_string());

        // with `hide_default_prompt = true` we should not see the default environment
        let prompt = ActivateOptions::make_prompt_environments(true, &active_environments);
        assert_eq!(prompt, "wichtig".to_string());
    }

    /// Remote environments only show the name, same as path environments.
    #[test]
    fn prompt_shows_only_the_environment_name_for_remote_environments() {
        let floxhub = Floxhub::new(DEFAULT_FLOXHUB_URL.clone(), None, None).unwrap();
        let remote_env = UninitializedEnvironment::Remote(ManagedPointer::new(
            "acme".parse().unwrap(),
            "core".parse().unwrap(),
            &floxhub,
        ));
        let mut active_environments = ActiveEnvironments::default();
        active_environments.set_last_active(remote_env, None, ActivateMode::Dev);

        let prompt = ActivateOptions::make_prompt_environments(true, &active_environments);
        assert_eq!(prompt, "core".to_string());
    }

    /// Build minimal ActivateOptions with only the service-related flags set.
    fn activate_options_with_flags(
        start_services: bool,
        no_start_services: bool,
    ) -> ActivateOptions {
        ActivateOptions {
            trust: false,
            print_script: false,
            start_services,
            no_start_services,
            add_sbin: false,
            mode: None,
            generation: None,
            from_hook: false,
            command: None,
        }
    }

    #[test]
    fn test_conflicting_service_flags_are_rejected() {
        let options = activate_options_with_flags(true, true);
        assert!(options.validate_service_flags().is_err());
    }

    #[test]
    fn write_refuses_directory_with_glob_character_and_writes_no_config() {
        let config_dir = tempfile::tempdir().unwrap();
        let err = write_auto_activation_preference(
            config_dir.path(),
            Path::new("/w/test-*"),
            AutoActivationPreference::Allow,
        )
        .unwrap_err();
        assert_eq!(err.to_string(), indoc! {r#"
            Can't store an auto-activation answer for '/w/test-*' because its path contains a glob character ('*', '?', '[' or ']').
            A key for this path is read as a glob pattern, so it would also apply to every other directory that the pattern matches.
            To store the answer for every directory that the pattern matches, run:
              $ flox config --set 'auto_activate_environments."/w/test-*"' allow"#});
        assert!(!config_dir.path().join("flox.toml").exists());
    }

    #[test]
    fn write_refusal_for_deny_names_deny_and_escapes_quoting() {
        let config_dir = tempfile::tempdir().unwrap();
        let err = write_auto_activation_preference(
            config_dir.path(),
            Path::new("/w/it's [1]"),
            AutoActivationPreference::Deny,
        )
        .unwrap_err();
        assert_eq!(err.to_string(), indoc! {r#"
            Can't store an auto-activation answer for '/w/it\'s [1]' because its path contains a glob character ('*', '?', '[' or ']').
            A key for this path is read as a glob pattern, so it would also apply to every other directory that the pattern matches.
            To store the answer for every directory that the pattern matches, run:
              $ flox config --set 'auto_activate_environments."/w/it'\''s [1]"' deny"#});
    }

    #[test]
    fn write_refusal_escapes_escape_character_and_prints_placeholder_command() {
        let config_dir = tempfile::tempdir().unwrap();
        let err = write_auto_activation_preference(
            config_dir.path(),
            Path::new("/w/evil\u{1b}[2Kfake-*"),
            AutoActivationPreference::Allow,
        )
        .unwrap_err();
        assert_eq!(err.to_string(), indoc! {r#"
            Can't store an auto-activation answer for '/w/evil\u{1b}[2Kfake-*' because its path contains a glob character ('*', '?', '[' or ']').
            A key for this path is read as a glob pattern, so it would also apply to every other directory that the pattern matches.
            To store the answer for every directory that the pattern matches, run:
              $ flox config --set 'auto_activate_environments."<PATH>"' allow"#});
    }

    #[test]
    fn write_refusal_escapes_right_to_left_override_and_prints_placeholder_command() {
        let config_dir = tempfile::tempdir().unwrap();
        let err = write_auto_activation_preference(
            config_dir.path(),
            Path::new("/w/gpj\u{202e}test-*"),
            AutoActivationPreference::Deny,
        )
        .unwrap_err();
        assert_eq!(err.to_string(), indoc! {r#"
            Can't store an auto-activation answer for '/w/gpj\u{202e}test-*' because its path contains a glob character ('*', '?', '[' or ']').
            A key for this path is read as a glob pattern, so it would also apply to every other directory that the pattern matches.
            To store the answer for every directory that the pattern matches, run:
              $ flox config --set 'auto_activate_environments."<PATH>"' deny"#});
    }

    #[test]
    fn write_stores_plain_directory_keyed_by_its_path() {
        let config_dir = tempfile::tempdir().unwrap();
        write_auto_activation_preference(
            config_dir.path(),
            Path::new("/w/test-a"),
            AutoActivationPreference::Allow,
        )
        .unwrap();
        assert_eq!(
            std::fs::read_to_string(config_dir.path().join("flox.toml")).unwrap(),
            indoc! {r#"
                [auto_activate_environments]
                "/w/test-a" = "allow"
            "#}
        );
    }
}

#[cfg(test)]
mod upgrade_notification_tests {
    use flox_core::activate::vars::FLOX_ACTIVE_ENVIRONMENTS_VAR;
    use flox_manifest::lockfile::{LockedPackage, Lockfile};
    use flox_rust_sdk::flox::test_helpers::flox_instance;
    use flox_rust_sdk::models::environment::UpgradeResult;
    use flox_rust_sdk::models::environment::path_environment::test_helpers::{
        new_named_path_environment_from_env_files,
        new_path_environment_from_env_files,
    };
    use flox_rust_sdk::providers::upgrade_checks::{UpgradeCheckOutcome, UpgradeInformation};
    use flox_rust_sdk::utils::logging::test_helpers::test_subscriber_message_only;
    use flox_test_utils::GENERATED_DATA;
    use time::OffsetDateTime;

    use super::*;
    use crate::commands::ActiveEnvironments;

    #[test]
    fn no_notification_printed_if_absent() {
        let (flox, _tempdir) = flox_instance();

        let (subscriber, writer) = test_subscriber_message_only();

        let environment =
            new_path_environment_from_env_files(&flox, GENERATED_DATA.join("envs/hello"));
        let mut environment = ConcreteEnvironment::Path(environment);

        let lockfile: Lockfile = environment.lockfile(&flox).unwrap().into();

        tracing::subscriber::with_default(subscriber, || {
            notify_upgrades_if_available(
                &flox,
                &environment,
                &lockfile,
                &EnvironmentSelect::Unspecified,
            )
            .unwrap();
        });

        let printed = writer.to_string();

        assert!(printed.is_empty(), "printed: {printed}");
    }

    fn write_upgrade_available(flox: &Flox, environment: &mut ConcreteEnvironment) {
        let upgrade_information =
            UpgradeInformationGuard::read_in(environment.cache_path().unwrap()).unwrap();
        let mut locked = upgrade_information.lock_if_unlocked().unwrap().unwrap();

        let mut new_lockfile: Lockfile = environment.lockfile(flox).unwrap().into();
        for locked_package in new_lockfile.packages.iter_mut() {
            match locked_package {
                LockedPackage::Catalog(locked_package_catalog) => {
                    locked_package_catalog.derivation = "upgraded".to_string()
                },
                LockedPackage::Flake(locked_package_flake) => {
                    locked_package_flake.locked_installable.derivation = "upgraded".to_string()
                },
                LockedPackage::StorePath(_) => {},
            }
        }

        let _ = locked.info_mut().insert(UpgradeInformation {
            last_checked: OffsetDateTime::now_utc(),
            outcome: UpgradeCheckOutcome::Succeeded(UpgradeResult {
                old_lockfile: Some(environment.lockfile(flox).unwrap().into()),
                new_lockfile,

                store_path: None,
            }),
        });

        locked.commit().unwrap();
    }

    #[test]
    fn no_notification_printed_if_already_active() {
        let (flox, _tempdir) = flox_instance();
        let (subscriber, writer) = test_subscriber_message_only();

        let environment =
            new_path_environment_from_env_files(&flox, GENERATED_DATA.join("envs/hello"));
        let mut environment = ConcreteEnvironment::Path(environment);

        let mut active = ActiveEnvironments::default();
        active.set_last_active(
            UninitializedEnvironment::from_concrete_environment(&environment),
            None,
            ActivateMode::Dev,
        );

        write_upgrade_available(&flox, &mut environment);

        let lockfile: Lockfile = environment.lockfile(&flox).unwrap().into();

        temp_env::with_var(
            FLOX_ACTIVE_ENVIRONMENTS_VAR,
            Some(active.to_string()),
            || {
                tracing::subscriber::with_default(subscriber, || {
                    notify_upgrades_if_available(
                        &flox,
                        &environment,
                        &lockfile,
                        &EnvironmentSelect::Unspecified,
                    )
                    .unwrap();
                });
            },
        );

        let printed = writer.to_string();

        assert!(printed.is_empty(), "printed: {printed}");
    }

    #[test]
    fn notification_printed_if_present() {
        let (flox, _tempdir) = flox_instance();
        let (subscriber, writer) = test_subscriber_message_only();

        let environment = new_named_path_environment_from_env_files(
            &flox,
            GENERATED_DATA.join("envs/hello"),
            "name",
        );
        let mut environment = ConcreteEnvironment::Path(environment);

        write_upgrade_available(&flox, &mut environment);

        let lockfile: Lockfile = environment.lockfile(&flox).unwrap().into();

        tracing::subscriber::with_default(subscriber, || {
            notify_upgrades_if_available(
                &flox,
                &environment,
                &lockfile,
                &EnvironmentSelect::Unspecified,
            )
            .unwrap();
        });

        let printed = writer.to_string();

        assert_eq!(printed, formatdoc! {"
            ℹ 1 rebuild available in 'name'.
            Use 'flox upgrade --dry-run' for details.

        "});
    }

    /// When the user specifies an environment via flags (e.g. `-d <path>` or
    /// `-r <env>`), the upgrade hint must include those flags so the suggested
    /// command actually targets the right environment.
    #[test]
    fn notification_printed_with_dir_flags() {
        let (flox, _tempdir) = flox_instance();
        let (subscriber, writer) = test_subscriber_message_only();

        let path_env = new_named_path_environment_from_env_files(
            &flox,
            GENERATED_DATA.join("envs/hello"),
            "name",
        );
        // Capture the parent of the .flox directory so we can construct a
        // matching EnvironmentSelect::Dir value.
        let dot_flox_parent = path_env.path.parent().unwrap().to_path_buf();
        let mut environment = ConcreteEnvironment::Path(path_env);

        write_upgrade_available(&flox, &mut environment);

        let env_select = EnvironmentSelect::Dir(dot_flox_parent.clone());

        let lockfile: Lockfile = environment.lockfile(&flox).unwrap().into();

        tracing::subscriber::with_default(subscriber, || {
            notify_upgrades_if_available(&flox, &environment, &lockfile, &env_select).unwrap();
        });

        let printed = writer.to_string();
        let expected_flags = format!("-d {}", dot_flox_parent.display());

        assert!(
            printed.contains(&format!("'flox upgrade --dry-run {expected_flags}'")),
            "expected upgrade hint to include env flags, got: {printed}"
        );
    }

    #[test]
    fn no_notification_printed_if_outdated() {
        let (flox, _tempdir) = flox_instance();
        let (subscriber, writer) = test_subscriber_message_only();

        let environment =
            new_path_environment_from_env_files(&flox, GENERATED_DATA.join("envs/hello"));
        let mut environment = ConcreteEnvironment::Path(environment);

        {
            let upgrade_information =
                UpgradeInformationGuard::read_in(environment.cache_path().unwrap()).unwrap();
            let mut locked = upgrade_information.lock_if_unlocked().unwrap().unwrap();

            // cause old_lockfile to evaluate as non-equal to the current lockfile
            let mut old_lockfile: Lockfile = environment.lockfile(&flox).unwrap().into();
            old_lockfile.packages.clear();

            let _ = locked.info_mut().insert(UpgradeInformation {
                last_checked: OffsetDateTime::now_utc(),
                outcome: UpgradeCheckOutcome::Succeeded(UpgradeResult {
                    old_lockfile: Some(old_lockfile),
                    new_lockfile: environment.lockfile(&flox).unwrap().into(),

                    store_path: None,
                }),
            });

            locked.commit().unwrap();
        }

        let lockfile: Lockfile = environment.lockfile(&flox).unwrap().into();

        tracing::subscriber::with_default(subscriber, || {
            notify_upgrades_if_available(
                &flox,
                &environment,
                &lockfile,
                &EnvironmentSelect::Unspecified,
            )
            .unwrap();
        });

        let printed = writer.to_string();
        assert!(printed.is_empty(), "printed: {printed}");
    }

    #[test]
    fn no_notification_printed_if_no_diff() {
        let (flox, _tempdir) = flox_instance();
        let (subscriber, writer) = test_subscriber_message_only();

        let environment =
            new_path_environment_from_env_files(&flox, GENERATED_DATA.join("envs/hello"));
        let mut environment = ConcreteEnvironment::Path(environment);

        {
            let upgrade_information =
                UpgradeInformationGuard::read_in(environment.cache_path().unwrap()).unwrap();

            let upgrade_result = UpgradeResult {
                old_lockfile: Some(environment.lockfile(&flox).unwrap().into()),
                new_lockfile: environment.lockfile(&flox).unwrap().into(),

                store_path: None,
            };

            assert!(upgrade_result.diff().is_empty());

            let mut locked = upgrade_information.lock_if_unlocked().unwrap().unwrap();

            let _ = locked.info_mut().insert(UpgradeInformation {
                last_checked: OffsetDateTime::now_utc(),
                outcome: UpgradeCheckOutcome::Succeeded(upgrade_result),
            });

            locked.commit().unwrap();
        }

        let lockfile: Lockfile = environment.lockfile(&flox).unwrap().into();

        tracing::subscriber::with_default(subscriber, || {
            notify_upgrades_if_available(
                &flox,
                &environment,
                &lockfile,
                &EnvironmentSelect::Unspecified,
            )
            .unwrap();
        });

        let printed = writer.to_string();
        assert!(printed.is_empty(), "printed: {printed}");
    }
}
