use std::fs;
use std::path::PathBuf;

use anyhow::{Context, Result, anyhow, bail};
use bpaf::Bpaf;
use flox_core::data::environment_ref::RemoteEnvironmentRef;
use flox_events::{CliEnvironmentPayload, EnvDetail, EventKind, EventsHub};
use flox_manifest::interfaces::{AsLatestSchema, AsWritableManifest, WriteManifest};
use flox_manifest::raw::SyncTypedToRaw;
use flox_manifest::{Manifest, Migrated};
use flox_rust_sdk::flox::{AuthFailure, Flox};
use flox_rust_sdk::models::environment::floxmeta_branch::FloxmetaBranchError;
use flox_rust_sdk::models::environment::generations::{GenerationId, GenerationsExt};
use flox_rust_sdk::models::environment::managed_environment::{
    ManagedEnvironment,
    ManagedEnvironmentError,
    PullResult,
};
use flox_rust_sdk::models::environment::remote_environment::RemoteEnvironment;
use flox_rust_sdk::models::environment::{
    CoreEnvironmentError,
    DOT_FLOX,
    ENVIRONMENT_POINTER_FILENAME,
    Environment,
    EnvironmentError,
    ManagedPointer,
    create_dot_flox_gitignore,
};
use flox_rust_sdk::providers::buildenv::BuildEnvError;
use indoc::{formatdoc, indoc};
use tracing::{debug, info_span, instrument};

use super::services::warn_manifest_changes_for_services;
use super::{ConcreteEnvironment, open_path};
use crate::commands::{EnvironmentSelect, environment_description, environment_select};
use crate::utils::dialog::{Dialog, Select};
use crate::utils::errors::{display_chain, format_core_error};
use crate::utils::events::env_detail_from_concrete;
use crate::utils::{local_environment_id, message};
use crate::{environment_subcommand_metric, subcommand_metric};

#[derive(Debug, Clone, Bpaf)]
enum PullSelect {
    RemoteUpdate {
        /// Create a copy of the upstream environment.
        #[bpaf(short, long)]
        copy: bool,

        #[bpaf(external(environment_select), fallback(Default::default()))]
        environment: EnvironmentSelect,
    },
    NewAbbreviated {
        #[bpaf(short, long, argument("path"))]
        dir: Option<PathBuf>,

        /// Create a copy of the upstream environment.
        #[bpaf(short, long)]
        copy: bool,

        /// Pull the specified generation instead of the live generation. Must be used with --copy
        #[bpaf(short, long)]
        generation: Option<GenerationId>,

        /// Reference of an environment to pull into a directory
        #[bpaf(positional("owner>/<name"))]
        remote: RemoteEnvironmentRef,
    },
}

// Pull environment from FloxHub
#[derive(Bpaf, Clone)]
pub struct Pull {
    /// Forcibly pull the environment
    /// When pulling a new environment, adds the system to the manifest if the lockfile is incompatible
    /// and ignores eval and build errors.
    /// When pulling an existing environment, overrides local changes.
    #[bpaf(long, short)]
    force: bool,

    #[bpaf(external(pull_select))]
    pull_select: PullSelect,
}

/// Functions that are used to prompt the user in handle_pull_result
///
/// These are passed to allow testing without prompting
struct QueryFunctions {
    query_add_system: fn(&str) -> Result<bool>,
    query_ignore_build_errors: fn() -> Result<bool>,
}

impl Pull {
    #[instrument(name = "pull", skip_all)]
    pub async fn handle(self, mut flox: Flox) -> Result<()> {
        match self.pull_select {
            PullSelect::NewAbbreviated {
                remote,
                dir,
                copy,
                generation,
            } => {
                // This could be a `--copy` to `PathEnvironment`, rather than
                // `ManagedEnvironment`, but we want to keep the remote name.
                subcommand_metric!("pull", managed_environment = remote.to_string());

                // No `ConcreteEnvironment` is materialized here yet, so
                // the shared helper does not apply — construct the env
                // detail directly from the `RemoteRef` to match the
                // legacy `managed_environment = remote.to_string()`
                // extra above (spec AC #2).
                let env_detail = EnvDetail::managed(remote.to_string(), None);
                if let Err(err) = EventsHub::global().record_event(EventKind::CliEnvironmentPull(
                    CliEnvironmentPayload::new(env_detail),
                )) {
                    debug!(error = %err, "Failed to record v2 event");
                }

                let (dir_message, dir) = match dir {
                    Some(dir) => (format!("{}", dir.display()), dir),
                    None => (
                        "the current directory".to_string(),
                        std::env::current_dir().context("could not get current directory")?,
                    ),
                };

                if generation.is_some() && !copy {
                    bail!("The --generation option can only be used when pulling with --copy");
                };

                let start_message = format!(
                    "Pulling {env_ref} from {host} into {into_dir}",
                    env_ref = &remote,
                    host = flox.floxhub.base_url(),
                    into_dir = dir_message,
                );

                debug!("Resolved user intent: pull {remote:?} into {dir:?}");
                let span = tracing::info_span!(
                        "pull new",
                        remote = %remote,
                        dir = %dir.display(),
                        progress = start_message.as_str());
                let _guard = span.entered();

                Self::pull_new_environment(&flox, dir, remote, copy, self.force, generation)
                    .await?;
            },
            PullSelect::RemoteUpdate { environment, copy } => {
                let environment = environment
                    .detect_concrete_environment(&mut flox, "Pull")
                    .await?;
                environment_subcommand_metric!("pull", environment);

                // Dispatch-time emit at the same point as the legacy
                // `environment_subcommand_metric!` above — before the
                // path-environment bail below — mirroring it 1:1 (parity
                // contract). Outcome rides on `cli.command_completed`
                // (exit_code), so emitting before the bail is intentional.
                if let Err(err) = EventsHub::global().record_event(EventKind::CliEnvironmentPull(
                    CliEnvironmentPayload::new(env_detail_from_concrete(&flox, &environment)),
                )) {
                    debug!(error = %err, "Failed to record v2 event");
                }

                if let ConcreteEnvironment::Path(environment) = environment {
                    bail!(
                        "Environment in {} is not connected to FloxHub",
                        environment
                            .parent_path()
                            .expect(".flox is not '/'")
                            .display()
                    );
                }

                debug!(
                    "Resolved user intent: pull updates for existing environment {env_ref:?}",
                    env_ref = environment_description(&environment)
                );

                if copy {
                    debug!("`--copy` provided. converting to path environment, skipping pull");

                    let ConcreteEnvironment::Managed(managed_environment) = environment else {
                        bail!("Can only convert FloxHub environments in local directories");
                    };

                    let pointer = managed_environment.pointer().clone();
                    let path_env = managed_environment.into_path_environment(&flox)?;
                    let origin = local_environment_id::ensure(&path_env.dot_flox_path());

                    let path_env = ConcreteEnvironment::Path(path_env);
                    if origin == local_environment_id::Origin::Minted
                        && let Err(err) = EventsHub::global().record_event(
                            EventKind::CliEnvironmentCreate(CliEnvironmentPayload::new(
                                env_detail_from_concrete(&flox, &path_env),
                            )),
                        )
                    {
                        debug!(error = %err, "Failed to record v2 event");
                    }

                    message::created(formatdoc! {"
                        Created path environment from {owner}/{name}.
                    ", owner = pointer.owner, name = pointer.name});

                    return Ok(());
                };

                match environment {
                    ConcreteEnvironment::Path(_) => {
                        unreachable!("patch environments should be filtered out")
                    },
                    ConcreteEnvironment::Managed(managed_environment) => {
                        Self::pull_managed_environment_updates(
                            &flox,
                            managed_environment,
                            self.force,
                        )?
                    },
                    ConcreteEnvironment::Remote(remote_environment) => {
                        Self::pull_remote_environment_updates(
                            &flox,
                            remote_environment,
                            self.force,
                        )?
                    },
                }
            },
        }

        Ok(())
    }

    /// Update an existing environment with the latest version from FloxHub
    ///
    /// Opens the environment and calls [ManagedEnvironment::pull] on it,
    /// which will update the lockfile.
    fn pull_managed_environment_updates(
        flox: &Flox,
        mut env: ManagedEnvironment,
        force: bool,
    ) -> Result<(), EnvironmentError> {
        let state = env.pull(flox, force)?;

        match state {
            PullResult::Updated => {
                message::updated(formatdoc! {"
                    Pulled {env_ref} from {floxhub_host}{suffix}

                    You can activate this environment with 'flox activate'
                    ",
                    env_ref = env.env_ref(),
                    floxhub_host = flox.floxhub.base_url(),
                    suffix = if force { " (forced)" } else { "" }
                });

                warn_manifest_changes_for_services(flox, &env);
            },
            PullResult::UpToDate => {
                message::warning(formatdoc! {"
                    {env_ref} is already up to date.
                ", env_ref=env.env_ref()});
            },
        }

        Ok(())
    }

    /// Pull updates for a cached remote environment
    ///
    /// Opens a cached remote environment and pulls the latest changes from FloxHub.
    fn pull_remote_environment_updates(
        flox: &Flox,
        mut env: RemoteEnvironment,
        force: bool,
    ) -> Result<()> {
        // Open the remote environment and pull updates
        let env_ref = env.env_ref();

        let pull_result = env.pull(flox, force)?;

        match pull_result {
            PullResult::Updated => {
                // Note: RemoteEnvironment::pull() already updates the out links via update_out_link()

                message::updated(formatdoc! {"
                    Pulled {env_ref} from {floxhub_host}{suffix}

                    You can activate this environment with 'flox activate -r {env_ref}'
                    ",
                    floxhub_host = flox.floxhub.base_url(),
                    suffix = if force { " (forced)" } else { "" }
                });

                warn_manifest_changes_for_services(flox, &env);
            },
            PullResult::UpToDate => {
                message::info(formatdoc! {"
                    {env_ref} is already up to date.
                "});
            },
        }

        Ok(())
    }

    /// Pull a new environment from FloxHub into the given directory
    ///
    /// This will create a new environment in the given directory.
    /// Uses [ManagedEnvironment::open] which will try to clone the environment.
    ///
    /// If the directory already contains an environment, this will fail early
    /// unless `force` is set. With `force`, an existing checkout of `env_ref` is
    /// updated in place and any other environment is deleted first.
    /// If opening the environment fails, the .flox/ directory will be cleaned up.
    async fn pull_new_environment(
        flox: &Flox,
        env_path: PathBuf,
        env_ref: RemoteEnvironmentRef,
        copy: bool,
        force: bool,
        generation: Option<GenerationId>,
    ) -> Result<()> {
        let dot_flox_path = env_path.join(DOT_FLOX);
        let pointer = ManagedPointer::new(
            env_ref.owner().clone(),
            env_ref.name().clone(),
            &flox.floxhub,
        );

        if dot_flox_path.exists() {
            if force {
                match open_path(flox, &env_path, None) {
                    // The requested environment is already in the directory,
                    // so update it in place like `flox pull --force` does.
                    Ok(ConcreteEnvironment::Managed(env)) if !copy && *env.pointer() == pointer => {
                        Self::pull_managed_environment_updates(flox, env, force)?;
                        return Ok(());
                    },
                    Ok(concrete_env) => match concrete_env {
                        ConcreteEnvironment::Path(env) => {
                            env.delete(flox)
                                .context("Failed to delete existing environment")?;
                        },
                        ConcreteEnvironment::Managed(env) => {
                            env.delete(flox)
                                .context("Failed to delete existing environment")?;
                        },
                        ConcreteEnvironment::Remote(_) => {},
                    },
                    Err(_) => {
                        fs::remove_dir_all(&dot_flox_path).context(format!(
                            "Failed to remove existing .flox directory at {dot_flox_path:?}"
                        ))?;
                    },
                }
            } else {
                bail!(
                    "An environment already exists at {:?}. Use --force to overwrite.",
                    dot_flox_path
                );
            }
        }

        // region: write pointer
        let mut pointer_content =
            serde_json::to_string_pretty(&pointer).context("Could not serialize pointer")?;
        pointer_content.push('\n');

        fs::create_dir_all(&dot_flox_path).context("Could not create .flox/ directory")?;
        let pointer_path = dot_flox_path.join(ENVIRONMENT_POINTER_FILENAME);
        fs::write(pointer_path, pointer_content).context("Could not write pointer")?;

        let mut env = {
            let result = match ManagedEnvironment::open(flox, pointer, &dot_flox_path, None) {
                Ok(env) => Ok(env),
                Err(err) => Err(Self::handle_open_error_during_pull_new(flox, err).await),
            };
            match result {
                Err(err) => {
                    fs::remove_dir_all(&dot_flox_path)
                        .context("Could not clean up .flox/ directory")?;
                    Err(err)?
                },
                Ok(env) => env,
            }
        };
        // endregion

        let result = if let Some(generation) = generation
            && env.generations_metadata()?.current_gen() != Some(generation)
        {
            debug!(%generation, "switching to generation");
            // TODO: would be slightly faster to have
            // into_path_environment(generation) rather than doing
            // switch_generation and into_path_environment() below
            env.switch_generation(flox, generation)
        } else {
            // The pulled generation already has a lock,
            // so we can skip locking.
            env.build(flox).map(|_| ())
        };

        let resolution = Self::handle_pull_result(
            flox,
            result,
            &dot_flox_path,
            force,
            &mut env,
            Dialog::can_prompt().then_some(QueryFunctions {
                query_add_system: Self::query_add_system,
                query_ignore_build_errors: Self::query_ignore_build_errors,
            }),
        )?;

        if copy {
            debug!("Converting environment to path environment");
            match env.into_path_environment(flox) {
                Err(e) => {
                    fs::remove_dir_all(&dot_flox_path)
                        .context("Could not clean up .flox/ directory")?;
                    bail!(e);
                },
                Ok(env) => {
                    create_dot_flox_gitignore(env.dot_flox_path())?;
                    let origin = local_environment_id::ensure(&env.dot_flox_path());

                    let env = ConcreteEnvironment::Path(env);
                    if origin == local_environment_id::Origin::Minted
                        && let Err(err) =
                            EventsHub::global().record_event(EventKind::CliEnvironmentCreate(
                                CliEnvironmentPayload::new(env_detail_from_concrete(flox, &env)),
                            ))
                    {
                        debug!(error = %err, "Failed to record v2 event");
                    }
                },
            }
        }

        let message_lead = if copy {
            format!("Created path environment from {env_ref}.")
        } else {
            format!(
                "Pulled {env_ref} from {floxhub_host}.",
                floxhub_host = flox.floxhub.base_url()
            )
        };

        match resolution {
            PullResultResolutionContext::Success(completed) => {
                message::created(formatdoc! {"
                    {message_lead}

                    {completed}
                "});
            },
            PullResultResolutionContext::Warning(warning) => {
                message::warning(formatdoc! {"
                    {message_lead}

                    {warning}
                "});
            },
        }

        Ok(())
    }

    /// Helper function for [Self::pull_new_environment] that can be unit tested.
    ///
    /// A value of [None] for query_functions represents when the user cannot be prompted.
    /// [Some] represents when the user should be prompted with the provided functions.
    fn handle_pull_result<T>(
        flox: &Flox,
        result: Result<T, EnvironmentError>,
        dot_flox_path: &PathBuf,
        force: bool,
        env: &mut ManagedEnvironment,
        query_functions: Option<QueryFunctions>,
    ) -> Result<PullResultResolutionContext> {
        let completed = indoc! {"
           You can activate this environment with 'flox activate'\
        "};

        let Err(err) = result else {
            return Ok(PullResultResolutionContext::Success(completed));
        };

        match err {
            // Environment is not compatible with the current system
            EnvironmentError::Core(e) if e.is_incompatible_system_error() => {
                let hint = formatdoc! {"
                    Use 'flox pull --force' to add your system to the manifest.
                    For more on managing systems for your environment, visit the documentation:
                    https://flox.dev/docs/tutorials/multi-arch-environments
                "};

                if !force && query_functions.is_none() {
                    fs::remove_dir_all(dot_flox_path)
                        .context("Could not clean up .flox/ directory")?;
                    bail!(formatdoc! {"
                        This environment is not yet compatible with your system ({system}).

                        {hint}",
                        system = flox.system
                    });
                }

                // Query functions will return `Ok(false)` if the user chose to abort the pull.
                // The unwrap() is only reached if !force,
                // and we return above if !force and query_functions.is_none()
                let stop = !force && !(query_functions.unwrap().query_add_system)(&flox.system)?;

                if stop {
                    // prompt available, user chose to abort
                    fs::remove_dir_all(dot_flox_path)
                        .context("Could not clean up .flox/ directory")?;
                    bail!(formatdoc! {"
                        Did not pull the environment.

                        {hint}
                    "});
                }

                let manifest_with_current_system = Self::amend_current_system(env, flox)?;
                let rebuild_with_current_system = info_span!(
                    "rebuild_with_current_system",
                    progress = "Adding your system to the manifest and validating the environment"
                )
                .in_scope(|| {
                    env.edit_unsafe(flox, manifest_with_current_system.as_writable().to_string())
                })?;

                match rebuild_with_current_system {
                    Err(broken_error) => {
                        message::warning(format!("{err:#}", err = anyhow!(broken_error)));

                        let message_with_warning = indoc! {"
                            Modified the manifest to include your system but could not build.
                            Use 'flox edit' to address issues before activating.\
                        "};

                        Ok(PullResultResolutionContext::Warning(message_with_warning))
                    },
                    Ok(_) => Ok(PullResultResolutionContext::Success(completed)),
                }
            },

            // Failed to _build_ the environment, e.g. due to an incompatible
            // package or a `[vars]` reference cycle
            EnvironmentError::Core(
                ref core_err @ CoreEnvironmentError::BuildEnv(
                    BuildEnvError::Realise2 { .. } | BuildEnvError::VarsCycle { .. },
                ),
            ) => {
                debug!(
                    "Failed to build environment: {err}",
                    err = display_chain(core_err)
                );

                let build_error = format_core_error(core_err);

                if !force && query_functions.is_none() {
                    fs::remove_dir_all(dot_flox_path)
                        .context("Could not clean up .flox/ directory")?;
                    bail!("{build_error}");
                }

                message::error(build_error);

                // The unwrap() is only reached if !force,
                // and we return above if !force and query_functions.is_none()
                if force || (query_functions.unwrap().query_ignore_build_errors)()? {
                    let message_with_warning = indoc! {"
                        Could not build environment.
                        Use 'flox edit' to address issues before activating.\
                    "};
                    Ok(PullResultResolutionContext::Warning(message_with_warning))
                } else {
                    fs::remove_dir_all(dot_flox_path)
                        .context("Could not clean up .flox/ directory")?;
                    bail!("Did not pull the environment.");
                }
            },

            e => {
                fs::remove_dir_all(dot_flox_path).context("Could not clean up .flox/ directory")?;
                bail!(e)
            },
        }
    }

    /// prompt the user whether to automatically add their system to the manifest
    ///
    /// returns `[Ok(bool)]` depending on the users choice
    /// returns `[Err]` if the prompt failed or was cancelled
    fn query_add_system(system: &str) -> Result<bool> {
        let message = format!(
            "The environment you are trying to pull is not yet compatible with your system ({system})."
        );

        let help = "Use 'flox pull --force' to automatically add your system to the list of compatible systems";

        let reject_choice = "Don't pull this environment.";
        let confirm_choice = format!(
            "Pull this environment anyway and add '{system}' to the supported systems list."
        );

        let dialog = Dialog {
            message: &message,
            help_message: Some(help),
            typed: Select {
                options: [reject_choice, &confirm_choice].to_vec(),
            },
        };

        let (choice, _) = dialog.raw_prompt()?;

        Ok(choice == 1)
    }

    /// add the current system to the manifest of the given environment
    fn amend_current_system(
        env: &impl Environment,
        flox: &Flox,
    ) -> Result<Manifest<Migrated>, anyhow::Error> {
        let lockfile = env.existing_lockfile(flox)?;
        let mut manifest = env
            .manifest_without_migrating(flox)?
            .migrate(lockfile.as_ref())?;
        let maybe_systems = manifest.as_latest_schema_mut().options.systems.as_mut();
        if let Some(systems) = maybe_systems {
            if systems.contains(&flox.system) {
                return Ok(manifest);
            }
            systems.push(flox.system.clone());
        }
        manifest.update_toml()?;
        Ok(manifest)
    }

    /// Ask the user if they want to ignore build errors and pull a broken environment
    fn query_ignore_build_errors() -> Result<bool> {
        if !Dialog::can_prompt() {
            return Ok(false);
        }

        let message = "The environment you are trying to pull could not be built locally.";
        let help_message = Some("Use 'flox pull --force' to pull the environment anyway.");

        let reject_choice = "Don't pull this environment.";
        let confirm_choice = "Pull this environment anyway, 'flox edit' to address issues.";

        let dialog = Dialog {
            message,
            help_message,
            typed: Select {
                options: [reject_choice, confirm_choice].to_vec(),
            },
        };

        let (choice, _) = dialog.raw_prompt()?;

        Ok(choice == 1)
    }

    // TODO: consider removing this function.
    // 1. Its only used by [Self::pull_new_environment]
    // 2. The access denied variant is not handled much different than its generic counter part
    //    in errors.rs.
    // 3. [UpstreamNotFound] is slightly different but could be folded into a generic message as well,
    //    inlined into the caller.
    async fn handle_open_error_during_pull_new(
        flox: &Flox,
        err: EnvironmentError,
    ) -> anyhow::Error {
        if let EnvironmentError::ManagedEnvironment(managed_err) = err {
            match managed_err {
                ManagedEnvironmentError::AccessDenied => {
                    let message = "You do not have permission to pull this environment";
                    anyhow::Error::msg(message)
                },
                ManagedEnvironmentError::FloxmetaBranch(
                    FloxmetaBranchError::UpstreamNotFound {
                        env_ref,
                        upstream: _,
                        user,
                    },
                ) => Self::format_upstream_not_found_error(flox, &env_ref, user.as_deref()).await,
                ManagedEnvironmentError::UpstreamNotFound {
                    env_ref,
                    upstream: _,
                    user,
                } => Self::format_upstream_not_found_error(flox, &env_ref, user.as_deref()).await,
                _ => managed_err.into(),
            }
        } else {
            err.into()
        }
    }

    /// Format an UpstreamNotFound error with appropriate context.
    ///
    /// When the user is pulling their own environment with an expired token,
    /// suggests re-authentication since the "not found" error is likely due
    /// to authentication failure, not because the environment doesn't exist.
    async fn format_upstream_not_found_error(
        flox: &Flox,
        env_ref: &RemoteEnvironmentRef,
        user: Option<&str>,
    ) -> anyhow::Error {
        let by_current_user = user
            .map(|u| u == env_ref.owner().as_str())
            .unwrap_or_default();

        // Check if the token is expired (resolving a personal access token's
        // identity if needed) - this might be why authentication failed.
        let token_expired = match flox.auth_context.identity(&flox.floxhub_client).await {
            Ok(Some(identity)) => identity.is_expired(),
            // An unknown identity is not "expired".
            Ok(None) => false,
            // A server-rejected token counts as expired.
            Err(failure) => matches!(failure, AuthFailure::TokenExpired),
        };

        let message = format!("The environment {env_ref} does not exist.");

        if by_current_user && token_expired {
            // The user is pulling their own environment with an expired token.
            // The "not found" error is likely due to authentication failure,
            // not because the environment doesn't exist.
            anyhow!(formatdoc! {"
                Could not access the environment {env_ref}.

                Try `flox pull` again after re-authenticating.
            "})
        } else if by_current_user {
            anyhow!(formatdoc! {"
                {message}

                Double check the name or create it with:

                    $ flox init --name {name}
                    $ flox push
            ", name = env_ref.name()})
        } else {
            anyhow!(message)
        }
    }
}

/// Additional (user facing) context for the result of [Pull::handle_pull_result].
///
/// This is used to construct the message to show to the user
/// upon completion of the pull operation.
///
/// Resolving pull errors can succeed, fail,
/// or fail where the error is eventually resolved by the user.
/// The latter case is represents errors that happen
/// when migrating or adding missing systems to the manifest.
#[derive(Debug, Clone, Copy, PartialEq, Eq, derive_more::Display)]
enum PullResultResolutionContext {
    /// The pull operation was successful and the environment is ready to use
    Success(&'static str),
    /// The pull operation was successful
    /// but the environment might require manual intervention before it can be used
    Warning(&'static str),
}

#[cfg(test)]
mod tests {
    use flox_manifest::test_helpers::with_latest_schema;
    use flox_rust_sdk::flox::test_helpers::{flox_instance, flox_instance_with_optional_floxhub};
    use flox_rust_sdk::models::env_registry::{env_registry_path, read_environment_registry};
    use flox_rust_sdk::models::environment::managed_environment::test_helpers::{
        mock_managed_environment_unlocked,
        unusable_mock_managed_environment,
    };
    use flox_rust_sdk::models::environment::test_helpers::manifest_contents_with_latest_schema_and_incompatible_system;
    use flox_rust_sdk::providers::buildenv::BuildEnvError;
    use tempfile::tempdir_in;

    use super::*;

    fn incompatible_system_result() -> Result<(), EnvironmentError> {
        Err(EnvironmentError::Core(CoreEnvironmentError::BuildEnv(
            BuildEnvError::LockfileIncompatible { systems: vec![] },
        )))
    }

    fn incompatible_package_result() -> Result<(), EnvironmentError> {
        Err(EnvironmentError::Core(CoreEnvironmentError::BuildEnv(
            BuildEnvError::Realise2 {
                install_id: "install_id".to_string(),
                message: "message".to_string(),
            },
        )))
    }

    fn vars_cycle_result() -> Result<(), EnvironmentError> {
        Err(EnvironmentError::Core(CoreEnvironmentError::BuildEnv(
            BuildEnvError::VarsCycle {
                cycle: "foo → bar → foo".to_string(),
            },
        )))
    }

    #[test]
    fn ensure_valid_mock_incompatible_system_result() {
        match incompatible_system_result() {
            Err(EnvironmentError::Core(core_err)) if core_err.is_incompatible_system_error() => {},
            _ => panic!(),
        }
    }

    // Pulling an environment without packages for the current platform should
    // fail with an error and remove the pulled environment
    #[test]
    fn test_handle_pull_result_1() {
        let (flox, _temp_dir_handle) = flox_instance();

        let dot_flox_path = tempdir_in(&flox.temp_dir).unwrap().keep();

        assert!(
            Pull::handle_pull_result(
                &flox,
                incompatible_system_result(),
                &dot_flox_path,
                false,
                &mut unusable_mock_managed_environment(),
                None
            )
            .unwrap_err()
            .to_string()
            .contains("This environment is not yet compatible with your system")
        );

        assert!(!dot_flox_path.exists());
    }

    /// Pulling an environment without packages for the current platform should
    /// succeed if force is passed
    // handle_pull_result() calls spin() which depends on tokio
    #[tokio::test]
    async fn test_handle_pull_result_2() {
        let owner = "owner".parse().unwrap();
        let (flox, _temp_dir_handle) = flox_instance_with_optional_floxhub(Some(&owner));

        let dot_flox_path = tempdir_in(&flox.temp_dir).unwrap().keep();

        Pull::handle_pull_result(
            &flox,
            incompatible_system_result(),
            &dot_flox_path,
            true,
            &mut mock_managed_environment_unlocked(
                &flox,
                &manifest_contents_with_latest_schema_and_incompatible_system(),
                owner,
            ),
            None,
        )
        .unwrap();

        assert!(dot_flox_path.exists());
    }

    /// Pulling an environment without packages for the current platform should
    /// prompt about adding system
    /// When the user does not confirm, the environment should be removed
    #[test]
    fn test_handle_pull_result_3() {
        let owner = "owner".parse().unwrap();
        let (flox, _temp_dir_handle) = flox_instance_with_optional_floxhub(Some(&owner));

        let dot_flox_path = tempdir_in(&flox.temp_dir).unwrap().keep();

        assert!(
            Pull::handle_pull_result(
                &flox,
                incompatible_system_result(),
                &dot_flox_path,
                false,
                &mut mock_managed_environment_unlocked(
                    &flox,
                    &manifest_contents_with_latest_schema_and_incompatible_system(),
                    owner
                ),
                Some(QueryFunctions {
                    query_add_system: |_| Ok(false),
                    query_ignore_build_errors: || panic!(),
                })
            )
            .unwrap_err()
            .to_string()
            .contains("Did not pull the environment")
        );

        assert!(!dot_flox_path.exists());
    }

    /// Pulling an environment without packages for the current platform should
    /// prompt about adding system
    /// When the user confirms, the environment should not be removed
    // handle_pull_result() calls spin() which depends on tokio
    #[tokio::test]
    async fn test_handle_pull_result_4() {
        let owner = "owner".parse().unwrap();
        let (flox, _temp_dir_handle) = flox_instance_with_optional_floxhub(Some(&owner));

        let dot_flox_path = tempdir_in(&flox.temp_dir).unwrap().keep();

        Pull::handle_pull_result(
            &flox,
            incompatible_system_result(),
            &dot_flox_path,
            false,
            &mut mock_managed_environment_unlocked(
                &flox,
                &manifest_contents_with_latest_schema_and_incompatible_system(),
                owner,
            ),
            Some(QueryFunctions {
                query_add_system: |_| Ok(true),
                query_ignore_build_errors: || panic!(),
            }),
        )
        .unwrap();

        assert!(dot_flox_path.exists());
    }

    /// Pulling an environment with a package that is not available for the
    /// current platform should prompt to ignore the error.
    /// When answering no, an error should be shown and the environment should be removed.
    #[test]
    fn test_handle_pull_result_5() {
        let (flox, _temp_dir_handle) = flox_instance();

        let dot_flox_path = tempdir_in(&flox.temp_dir).unwrap().keep();

        assert!(
            Pull::handle_pull_result(
                &flox,
                incompatible_package_result(),
                &dot_flox_path,
                false,
                &mut unusable_mock_managed_environment(),
                Some(QueryFunctions {
                    query_add_system: |_| panic!(),
                    query_ignore_build_errors: || Ok(false),
                })
            )
            .unwrap_err()
            .to_string()
            .contains("Did not pull the environment")
        );

        assert!(!dot_flox_path.exists());
    }

    /// Pulling an environment with a package that is not available for the
    /// current platform should prompt to ignore the error.
    /// When answering yes, the environment should not be removed.
    #[test]
    fn test_handle_pull_result_6() {
        let (flox, _temp_dir_handle) = flox_instance();

        let dot_flox_path = tempdir_in(&flox.temp_dir).unwrap().keep();

        Pull::handle_pull_result(
            &flox,
            incompatible_package_result(),
            &dot_flox_path,
            false,
            &mut unusable_mock_managed_environment(),
            Some(QueryFunctions {
                query_add_system: |_| panic!(),
                query_ignore_build_errors: || Ok(true),
            }),
        )
        .unwrap();

        assert!(dot_flox_path.exists());
    }

    /// Pulling an environment with a `[vars]` reference cycle should prompt to
    /// ignore the build error like any other build failure.
    /// When answering yes, the environment should not be removed.
    #[test]
    fn handle_pull_result_vars_cycle_is_recoverable() {
        let (flox, _temp_dir_handle) = flox_instance();

        let dot_flox_path = tempdir_in(&flox.temp_dir).unwrap().keep();

        Pull::handle_pull_result(
            &flox,
            vars_cycle_result(),
            &dot_flox_path,
            false,
            &mut unusable_mock_managed_environment(),
            Some(QueryFunctions {
                query_add_system: |_| panic!(),
                query_ignore_build_errors: || Ok(true),
            }),
        )
        .unwrap();

        assert!(dot_flox_path.exists());
    }

    /// Check out `owner/name` in a new directory, with a file in `.flox/cache`
    /// like the ones hooks and services leave there.
    ///
    /// Returns the directory and the path to that file.
    fn checkout_with_cache_file(flox: &Flox) -> (PathBuf, PathBuf) {
        let pointer = mock_managed_environment_unlocked(
            flox,
            &with_latest_schema(""),
            "owner".parse().unwrap(),
        )
        .pointer()
        .clone();

        let project_dir = tempdir_in(&flox.temp_dir).unwrap().keep();
        let dot_flox_path = project_dir.join(DOT_FLOX);
        let cache_file = dot_flox_path.join("cache").join("file");
        fs::create_dir_all(dot_flox_path.join("cache")).unwrap();
        fs::write(&cache_file, "").unwrap();
        fs::write(
            dot_flox_path.join(ENVIRONMENT_POINTER_FILENAME),
            serde_json::to_string(&pointer).unwrap(),
        )
        .unwrap();
        ManagedEnvironment::open(flox, pointer, &dot_flox_path, None).unwrap();

        (project_dir, cache_file)
    }

    #[tokio::test]
    async fn pull_new_force_updates_same_ref_in_place() {
        let (flox, _temp_dir_handle) =
            flox_instance_with_optional_floxhub(Some(&"owner".parse().unwrap()));
        let (project_dir, cache_file) = checkout_with_cache_file(&flox);
        let env_ref = "owner/name".parse().unwrap();

        let result =
            Pull::pull_new_environment(&flox, project_dir, env_ref, false, true, None).await;

        assert!(cache_file.exists(), ".flox was deleted: {result:?}");
        result.unwrap();
    }

    #[tokio::test]
    async fn pull_new_force_deletes_different_ref() {
        let (flox, _temp_dir_handle) =
            flox_instance_with_optional_floxhub(Some(&"owner".parse().unwrap()));
        let (project_dir, cache_file) = checkout_with_cache_file(&flox);
        let registered_paths = || {
            read_environment_registry(env_registry_path(&flox))
                .unwrap()
                .unwrap()
                .entries
                .into_iter()
                .map(|entry| entry.path)
                .collect::<Vec<_>>()
        };
        let dot_flox_path = project_dir.join(DOT_FLOX).canonicalize().unwrap();
        assert!(registered_paths().contains(&dot_flox_path));

        // `owner/other` doesn't exist, so nothing is registered in its place.
        let env_ref = "owner/other".parse().unwrap();
        Pull::pull_new_environment(&flox, project_dir, env_ref, false, true, None)
            .await
            .unwrap_err();

        assert!(!cache_file.exists());
        assert!(!registered_paths().contains(&dot_flox_path));
    }

    #[tokio::test]
    async fn pull_new_force_copy_replaces_same_ref() {
        let (flox, _temp_dir_handle) =
            flox_instance_with_optional_floxhub(Some(&"owner".parse().unwrap()));
        let (project_dir, cache_file) = checkout_with_cache_file(&flox);
        let env_ref = "owner/name".parse().unwrap();

        // Building the new environment needs Nix, only check what was replaced.
        let _ = Pull::pull_new_environment(&flox, project_dir, env_ref, true, true, None).await;

        assert!(!cache_file.exists());
    }
}
