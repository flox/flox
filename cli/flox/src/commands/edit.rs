use std::env;
use std::fs::File;
use std::io::stdin;
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context, Result, bail};
use bpaf::Bpaf;
use flox_core::data::environment_ref::EnvironmentName;
use flox_events::{CliEnvironmentEditPayload, EnvDetail, EventKind, EventsHub};
use flox_manifest::interfaces::{AsWritableManifest, WriteManifest};
use flox_rust_sdk::flox::Flox;
use flox_rust_sdk::models::environment::generations::{
    GenerationsEnvironment,
    GenerationsExt,
    SyncToGenerationResult,
};
use flox_rust_sdk::models::environment::managed_environment::ManagedEnvironmentError;
use flox_rust_sdk::models::environment::{
    ConcreteEnvironment,
    CoreEnvironmentError,
    EditResult,
    Environment,
    EnvironmentError,
};
use flox_rust_sdk::providers::buildenv::BuildEnvError;
use flox_rust_sdk::providers::services::process_compose::ServiceError;
use indoc::formatdoc;
use itertools::Itertools;
use tracing::{debug, instrument};

use super::services::warn_manifest_changes_for_services;
use super::{
    EnvironmentSelect,
    UninitializedEnvironment,
    activated_environments,
    environment_select,
};
use crate::commands::{EnvironmentSelectError, SHELL_COMPLETION_FILE, ensure_auth};
use crate::utils::dialog::{Confirm, Dialog};
use crate::utils::didyoumean::add_package_suggestions;
use crate::utils::errors::format_error;
use crate::utils::events::env_detail_from_concrete;
use crate::utils::message;
use crate::{environment_subcommand_metric, subcommand_metric};

// Edit declarative environment configuration
#[derive(Bpaf, Clone)]
pub struct Edit {
    #[bpaf(external(environment_select), fallback(Default::default()))]
    environment: EnvironmentSelect,

    #[bpaf(external(edit_action), fallback(EditAction::EditManifest{file: None}))]
    action: EditAction,
}
#[derive(Bpaf, Clone)]
pub enum EditAction {
    EditManifest {
        /// Replace environment manifest with that in <file>
        #[bpaf(long, short, argument("file"), complete_shell(SHELL_COMPLETION_FILE))]
        file: Option<PathBuf>,
    },

    Rename {
        /// Rename the environment to <name>
        #[bpaf(long, short, argument("name"))]
        name: EnvironmentName,
    },

    /// Commit local environment changes to a new generation
    ///
    /// (Only available for managed environments)
    #[bpaf(long, short)]
    Sync,

    /// Discard local changes and reset to the latest generation
    ///
    /// (Only available for managed environments)
    #[bpaf(long)]
    Reset,
}

impl Edit {
    #[instrument(name = "edit", skip_all)]
    pub async fn handle(self, mut flox: Flox) -> Result<()> {
        // Record subcommand metric prior to environment_subcommand_metric below
        // in case we error before then
        subcommand_metric!("edit");

        // Ensure the user is logged in for the following remote operations
        if let EnvironmentSelect::Remote(_) = self.environment {
            ensure_auth(&mut flox).await?;
        };

        let mut detected_environment = match self
            .environment
            .detect_concrete_environment(&mut flox, "Edit")
            .await
        {
            Ok(concrete_env) => concrete_env,
            Err(EnvironmentSelectError::Anyhow(e)) => Err(e)?,
            Err(e) => Err(e)?,
        };
        environment_subcommand_metric!("edit", detected_environment);
        // Capture the environment detail once, before the edit can create a new
        // generation, so both cli.environment.edit events for this invocation
        // report the generation the command started from (as `activate` does).
        let env_detail = env_detail_from_concrete(&flox, &detected_environment);
        if let Err(err) = EventsHub::global().record_event(EventKind::CliEnvironmentEdit(
            CliEnvironmentEditPayload::new(env_detail.clone()),
        )) {
            debug!(error = %err, "Failed to record v2 event");
        }

        match self.action {
            EditAction::EditManifest { file } => {
                // TODO: differentiate between interactive edits and replacement
                let span = tracing::info_span!("edit_file");
                let _guard = span.enter();

                let contents = Self::provided_manifest_contents(file)?;

                Self::edit_manifest(&flox, &mut detected_environment, contents, env_detail).await?
            },
            EditAction::Rename { name } => {
                let span = tracing::info_span!("rename");
                let _guard = span.enter();
                if let ConcreteEnvironment::Path(ref mut environment) = detected_environment {
                    let old_name = environment.name();
                    if name == old_name {
                        bail!("environment already named '{name}'");
                    }
                    environment.rename(name.clone())?;
                    message::updated(format!("renamed environment '{old_name}' to '{name}'"));
                } else {
                    // TODO: hit the endpoint to rename

                    // Extract pointer from either Managed or Remote environment
                    let pointer = match &detected_environment {
                        ConcreteEnvironment::Managed(env) => env.pointer(),
                        ConcreteEnvironment::Remote(env) => env.pointer(),
                        ConcreteEnvironment::Path(_) => unreachable!("Path case handled above"),
                    };

                    // Construct settings URL: {floxhub_url}/{owner}/{name}/settings
                    let settings_url = pointer.floxhub_url().ok().and_then(|mut url| {
                        // join() would treat last element of floxhub_url() as a file,
                        // so the last element would get removed
                        url.path_segments_mut()
                            .map(|mut segments| {
                                segments.push("settings");
                            })
                            .map(|_| url)
                            .ok()
                    });

                    if let Some(settings_url) = settings_url {
                        bail!(
                            formatdoc! {"FloxHub environments must currently be renamed on FloxHub.
                                         Rename this environment at {}
                                         Then pull the renamed environment.", settings_url}
                        );
                    } else {
                        bail!("FloxHub environments must currently be renamed on FloxHub.");
                    }
                }
            },

            EditAction::Sync => {
                let span = tracing::info_span!(
                    "sync",
                    progress = "Syncing environment to a new generation"
                );
                let _guard = span.enter();

                let mut generations_environment =
                    GenerationsEnvironment::try_from(detected_environment)?;

                let _former_default_systems_notice =
                    message::FormerDefaultSystemsNotice::new(&generations_environment, &flox);
                let sync_result =
                    generations_environment.create_generation_from_local_env(&flox)?;
                match sync_result {
                    SyncToGenerationResult::UpToDate => message::plain("No local changes to sync."),
                    SyncToGenerationResult::Synced => {
                        message::updated("Environment successfully synced to a new generation.")
                    },
                }
            },

            EditAction::Reset => {
                let span = tracing::info_span!(
                    "reset",
                    progress = "Resetting environment to current generation"
                );
                let _guard = span.enter();
                let mut generations_environment =
                    GenerationsEnvironment::try_from(detected_environment)?;

                generations_environment.reset_local_env_to_current_generation(&flox)?;

                // The current generation already has a lock,
                // so we can skip locking.
                generations_environment.build(&flox)?;

                message::updated("Environment changes reset to current generation.");
            },
        };

        Ok(())
    }

    async fn edit_manifest(
        flox: &Flox,
        environment: &mut ConcreteEnvironment,
        contents: Option<String>,
        env_detail: EnvDetail,
    ) -> Result<()> {
        if let ConcreteEnvironment::Managed(environment) = environment
            && environment.has_local_changes(flox)?
            && contents.is_none()
        {
            bail!(ManagedEnvironmentError::CheckoutOutOfSync)
        };

        let active_environment = UninitializedEnvironment::from_concrete_environment(environment);

        let result = match contents {
            // If provided with the contents of a manifest file, either via a path to a file or via
            // contents piped to stdin, use those contents to try building the environment.
            Some(new_manifest) => environment
                .edit(flox, new_manifest)
                .map_err(|err| add_package_suggestions(flox, err))?,
            // If not provided with new manifest contents, let the user edit the file directly
            // via $EDITOR or $VISUAL (as long as `flox edit` was invoked interactively).
            None => Self::interactive_edit(flox, environment).await?,
        };

        // outside the match to avoid rustfmt falling on its face
        let reactivate_required_note = indoc::indoc! {"
            Your manifest has changes that cannot be automatically applied.

            Please 'exit' the shell and run 'flox activate' to see these changes.
       "};

        match result {
            EditResult::Unchanged => {
                message::warning("No changes made to environment.");
            },
            EditResult::Changed {
                ref old_lockfile,
                ref new_lockfile,
                ref schema_bumped,
                former_default_systems_removed,
                ..
            } => {
                if let Some((from, to)) = schema_bumped {
                    let declared = from.toml_declaration();
                    if from.upgrade_may_change_outputs() {
                        message::warning(formatdoc! {"
                            Manifest declared {declared}, but its contents use fields from a newer schema.
                            Upgraded it to schema-version = \"{to}\" to apply your edit.
                            Package output defaults may have changed for packages that did not set 'outputs'.
                        "});
                    } else {
                        message::warning(formatdoc! {"
                            Manifest declared {declared}, but its contents use fields from a newer schema.
                            Upgraded it to schema-version = \"{to}\" to apply your edit.
                        "});
                    }
                }

                if result.reactivate_required()?
                    && activated_environments().is_active(&active_environment)
                {
                    message::warning(reactivate_required_note);
                } else {
                    message::updated("Environment successfully updated.")
                }

                warn_manifest_changes_for_services(flox, environment);

                message::print_default_systems_changed(
                    old_lockfile.as_ref().as_ref(),
                    new_lockfile,
                );
                if former_default_systems_removed {
                    message::print_former_default_systems_removed();
                }
                message::print_unused_pkg_groups(new_lockfile);

                if new_lockfile.compose.is_some() {
                    message::print_overridden_manifest_fields(new_lockfile);
                    message::info("Run 'flox list -c' to see merged manifest.");
                }

                // breadcrumb metric to estimate use of composition
                let old_includes = old_lockfile
                    .as_ref()
                    .as_ref()
                    .and_then(|lf| lf.compose.as_ref())
                    .map(|compose| &compose.include);
                let new_includes = new_lockfile
                    .compose
                    .as_ref()
                    .map(|compose| &compose.include);
                let edited_includes = old_includes != new_includes;
                subcommand_metric!("edit", "edited_includes" = edited_includes);
                if let Err(err) = EventsHub::global().record_event(EventKind::CliEnvironmentEdit(
                    CliEnvironmentEditPayload::new(env_detail)
                        .with_edited_includes(edited_includes)
                        .with_manifest_version(new_lockfile.manifest_schema_version().to_string()),
                )) {
                    debug!(error = %err, "Failed to record v2 event");
                }
            },
        }

        Ok(())
    }

    /// Interactively edit the manifest file
    async fn interactive_edit(
        flox: &Flox,
        environment: &mut dyn Environment,
    ) -> Result<EditResult> {
        if !Dialog::can_prompt() {
            bail!("Can't edit interactively in non-interactive context")
        }

        let (editor, args) = Self::determine_editor()?;

        Self::interactive_edit_with(
            flox,
            environment,
            |path| Self::edited_manifest_contents(path, &editor, &args),
            || async {
                if !Dialog::can_prompt() {
                    bail!("Can't prompt to continue editing in non-interactive context");
                }
                let dialog = Dialog {
                    message: "Continue editing?",
                    help_message: Default::default(),
                    typed: Confirm {
                        default: Some(true),
                    },
                };
                Ok(dialog.prompt().await?)
            },
        )
        .await
    }

    /// Run the interactive edit loop with injected editor and prompt hooks so
    /// temporary-file preservation and recovery paths can be tested without a TTY.
    async fn interactive_edit_with<PromptFut>(
        flox: &Flox,
        environment: &mut dyn Environment,
        mut edit_manifest_file: impl FnMut(&Path) -> Result<String>,
        mut should_continue: impl FnMut() -> PromptFut,
    ) -> Result<EditResult>
    where
        PromptFut: Future<Output = Result<bool>>,
    {
        // Make a copy of the manifest for the user to edit so failed edits aren't left in
        // the original manifest. You can't put creation/cleanup inside the `edited_manifest_contents`
        // method because the temporary manifest needs to stick around in case the user wants
        // or needs to make successive edits without starting over each time.
        let tmp_manifest = tempfile::Builder::new()
            .prefix("manifest.")
            .suffix(".toml")
            .tempfile_in(&flox.temp_dir)?;
        std::fs::write(
            &tmp_manifest,
            environment
                .manifest_without_migrating(flox)?
                .as_writable()
                .to_string(),
        )?;

        // Let the user keep editing the file until the build succeeds or the user
        // decides to stop.
        loop {
            let new_manifest = edit_manifest_file(tmp_manifest.path())?;
            let result = environment
                .edit(flox, new_manifest)
                .map_err(|err| add_package_suggestions(flox, err));
            let err = match Self::make_interactively_recoverable(result)? {
                Ok(result) => return Ok(result),
                Err(err) => err,
            };

            message::error(format_error(&err));

            if !should_continue().await? {
                bail!("Environment editing canceled");
            }
        }
    }

    /// Returns `Ok` if the edit result is successful or recoverable, `Err` otherwise
    fn make_interactively_recoverable(
        result: Result<EditResult, EnvironmentError>,
    ) -> Result<Result<EditResult, EnvironmentError>, EnvironmentError> {
        match result {
            Err(e @ EnvironmentError::Core(CoreEnvironmentError::Resolve(_)))
            | Err(e @ EnvironmentError::Core(CoreEnvironmentError::DeserializeManifest(_)))
            | Err(
                e @ EnvironmentError::Core(CoreEnvironmentError::BuildEnv(
                    BuildEnvError::Realise2 { .. }
                    | BuildEnvError::Build(_)
                    | BuildEnvError::VarsCycle { .. }
                    | BuildEnvError::LockfileIncompatible { .. }
                    | BuildEnvError::LockfileMissingCurrentSystem { .. },
                )),
            )
            | Err(
                e @ EnvironmentError::Core(CoreEnvironmentError::Services(
                    ServiceError::Passthrough(_),
                )),
            )
            | Err(e @ EnvironmentError::Recoverable(_))
            | Err(e @ EnvironmentError::ManifestError(_))
            | Err(e @ EnvironmentError::EditWithUnsupportedFeature(_)) => Ok(Err(e)),
            Err(e) => Err(e),
            Ok(result) => Ok(Ok(result)),
        }
    }

    /// Determines the editor to use for interactive editing, based on the environment
    /// Returns the editor and a list of args to pass to the editor
    ///
    /// If $VISUAL or $EDITOR is set, use that.
    /// The editor cannot be an empty string or one that consists of fully Unicode whitespace.
    /// Arguments can be passed and will be split on whitespace.
    /// Otherwise, try to find a known editor in $PATH.
    /// The known editor selected is the first one found in $PATH from the following list:
    ///
    ///   vim, vi, nano, emacs.
    fn determine_editor() -> Result<(PathBuf, Vec<String>)> {
        Self::determine_editor_from_vars(
            env::var("VISUAL").unwrap_or_default(),
            env::var("EDITOR").unwrap_or_default(),
            env::var("PATH").context("$PATH not set")?,
        )
    }

    /// Determines the editor to use for interactive editing, based on passed values
    /// Returns the editor and a list of args to pass to the editor
    fn determine_editor_from_vars(
        visual_var: String,
        editor_var: String,
        path_var: String,
    ) -> Result<(PathBuf, Vec<String>)> {
        let var = if !visual_var.trim().is_empty() {
            visual_var
        } else {
            editor_var
        };
        let mut command = var.split_whitespace();

        let editor = command.next().unwrap_or_default().to_owned();
        let args = command.map(|s| s.to_owned()).collect();

        if !editor.is_empty() {
            debug!("Using configured editor {:?} with args {:?}", editor, args);
            return Ok((PathBuf::from(editor), args));
        }

        let path_entries = env::split_paths(&path_var).collect::<Vec<_>>();

        let (editor, path) = ["nano", "vim", "vi", "emacs"]
            .iter()
            .cartesian_product(path_entries)
            .find(|(editor, path)| path.join(editor).is_file())
            .context("no known editor found in $PATH")?;

        debug!("Using default editor {:?} from {:?}", editor, path);

        Ok((path.join(editor), vec![]))
    }

    /// Retrieves the new manifest file contents if a new manifest file was provided
    fn provided_manifest_contents(file: Option<PathBuf>) -> Result<Option<String>> {
        if let Some(ref file) = file {
            let mut file: Box<dyn std::io::Read + Send> = if file == Path::new("-") {
                Box::new(stdin())
            } else {
                Box::new(File::open(file)?)
            };

            let mut contents = String::new();
            file.read_to_string(&mut contents)?;
            Ok(Some(contents))
        } else {
            Ok(None)
        }
    }

    /// Gets a new set of manifest contents after a user edits the file
    fn edited_manifest_contents(
        path: impl AsRef<Path>,
        editor: impl AsRef<Path>,
        args: impl AsRef<Vec<String>>,
    ) -> Result<String> {
        let mut command = Command::new(editor.as_ref());
        if !args.as_ref().is_empty() {
            command.args(args.as_ref());
        }
        command.arg(path.as_ref());

        let status = command.status().context("editor command failed")?;
        if !status.success() {
            bail!("Editor failed with {status}");
        }

        let contents = std::fs::read_to_string(path)?;
        Ok(contents)
    }
}

#[cfg(test)]
mod tests {
    use std::fs;

    use flox_manifest::lockfile::LockfileError;
    use flox_rust_sdk::flox::test_helpers::{flox_instance, flox_instance_with_optional_floxhub};
    use flox_rust_sdk::models::environment::managed_environment::ManagedEnvironmentError;
    use flox_rust_sdk::models::environment::managed_environment::test_helpers::mock_managed_environment_unlocked;
    use flox_rust_sdk::models::environment::path_environment::test_helpers::{
        new_path_environment,
        new_path_environment_in,
    };
    use flox_rust_sdk::models::environment::test_helpers::manifest_contents_with_latest_schema_and_incompatible_system;
    use flox_rust_sdk::providers::lock_manifest::{
        ResolutionFailure,
        ResolutionFailures,
        ResolveError,
    };
    use flox_rust_sdk::utils::logging::test_helpers::test_subscriber_message_only;
    use floxhub_client::{MessageLevel, MsgAttrPathNotFoundNotFoundForAllSystems};
    use indoc::{formatdoc, indoc};
    use pretty_assertions::assert_eq;
    use serde::de::Error;
    use tempfile::tempdir;
    use tracing::instrument::WithSubscriber;

    use super::*;

    #[test]
    fn failed_editor_does_not_return_its_edits() {
        let dir = tempdir().unwrap();
        let manifest = dir.path().join("manifest.toml");
        let args = vec![
            "-c".to_string(),
            r#"echo 'version = 1' > "$1"; exit 23"#.to_string(),
            "editor".to_string(),
        ];

        let err = Edit::edited_manifest_contents(&manifest, "sh", args).unwrap_err();
        assert_eq!(fs::read_to_string(manifest).unwrap(), "version = 1\n");
        assert!(err.to_string().contains("exit status: 23"), "{err}");
    }

    /// successful edit returns value that will end the loop
    #[test]
    fn test_recover_edit_loop_result_success() {
        let result = Ok(EditResult::Unchanged);

        Edit::make_interactively_recoverable(result)
            .expect("should return Ok")
            .expect("should return Ok");
    }

    /// errors parsing the manifest are recoverable
    #[test]
    fn test_recover_edit_loop_result_bad_manifest() {
        let result = Err(EnvironmentError::Core(
            CoreEnvironmentError::DeserializeManifest(toml::de::Error::custom("msg")),
        ));

        Edit::make_interactively_recoverable(result)
            .expect("should be recoverable")
            .expect_err("should return recoverable Err");
    }

    /// errors locking the manifest are recoverable
    #[test]
    fn test_recover_edit_loop_result_locking() {
        let result = Err(EnvironmentError::Core(CoreEnvironmentError::Resolve(
            ResolveError::ResolutionFailed(ResolutionFailures(vec![])),
        )));

        Edit::make_interactively_recoverable(result)
            .expect("should be recoverable")
            .expect_err("should return recoverable err");
    }

    /// a `[vars]` reference cycle is recoverable, so editing drops back into the editor
    #[test]
    fn test_recover_edit_loop_result_vars_cycle() {
        let result = Err(EnvironmentError::Core(CoreEnvironmentError::BuildEnv(
            BuildEnvError::VarsCycle {
                cycle: "foo → bar → foo".to_string(),
            },
        )));

        Edit::make_interactively_recoverable(result)
            .expect("should be recoverable")
            .expect_err("should return recoverable err");
    }

    /// Error due to empty vars and no editor in PATH
    #[test]
    fn test_determine_editor_from_vars_not_found() {
        let visual_var = "".to_owned();
        let editor_var = "".to_owned();

        let tmp1 = tempdir().expect("should create tempdir");
        let tmp2 = tempdir().expect("should create tempdir");
        let tmp3 = tempdir().expect("should create tempdir");

        let path_var = std::env::join_paths([&tmp1, &tmp2, &tmp3].map(|d| d.path()))
            .expect("should path-join tmpdirs")
            .into_string()
            .expect("should convert paths from OsString to String");

        Edit::determine_editor_from_vars(visual_var, editor_var, path_var)
            .expect_err("should error with editor not found");

        // ensure tempdir lifetimes do not drop -- require tempdir to exist on fs through the end of the test
        assert!(tmp1.path().is_dir());
        assert!(tmp2.path().is_dir());
        assert!(tmp3.path().is_dir());
    }

    /// Default to the first of any editor while traversing PATH
    #[test]
    fn test_determine_editor_from_vars_first_default_editor() {
        let visual_var = "".to_owned();
        let editor_var = "".to_owned();

        let tmp1 = tempdir().expect("should create tempdir");
        let tmp2 = tempdir().expect("should create tempdir");
        let tmp3 = tempdir().expect("should create tempdir");

        let path_var = std::env::join_paths([&tmp1, &tmp2, &tmp3].map(|d| d.path().to_owned()))
            .expect("should path-join tmpdirs")
            .into_string()
            .expect("should convert paths from OsString to String");

        let nano = tmp1.path().join("nano");
        let vim = tmp2.path().join("vim");
        let vi = tmp2.path().join("vi");
        let emacs = tmp3.path().join("emacs");
        File::create(&nano).expect("should create file");
        File::create(vim).expect("should create file");
        File::create(vi).expect("should create file");
        File::create(emacs).expect("should create file");

        assert_eq!(
            Edit::determine_editor_from_vars(visual_var, editor_var, path_var)
                .expect("should determine default editor"),
            (nano, Vec::<String>::new())
        );

        // ensure tempdir lifetimes do not drop -- require tempdir to exist on fs through the end of the test
        assert!(tmp1.path().is_dir());
        assert!(tmp2.path().is_dir());
        assert!(tmp3.path().is_dir());
    }

    /// Do not default to directories
    #[test]
    fn test_determine_editor_from_vars_no_directory() {
        let visual_var = "".to_owned();
        let editor_var = "".to_owned();

        let tmp1 = tempdir().expect("should create tempdir");
        let tmp2 = tempdir().expect("should create tempdir");
        let tmp3 = tempdir().expect("should create tempdir");

        let path_var = std::env::join_paths([&tmp1, &tmp2, &tmp3].map(|d| d.path().to_owned()))
            .expect("should path-join tmpdirs")
            .into_string()
            .expect("should convert paths from OsString to String");

        let nano = tmp1.path().join("nano");
        let vim = tmp2.path().join("vim");
        let vi = tmp2.path().join("vi");
        let emacs = tmp3.path().join("emacs");

        fs::create_dir(nano).expect("should create directory");

        File::create(&vim).expect("should create file");
        File::create(vi).expect("should create file");
        File::create(emacs).expect("should create file");

        assert_eq!(
            Edit::determine_editor_from_vars(visual_var, editor_var, path_var)
                .expect("should determine default editor"),
            (vim, Vec::<String>::new())
        );

        // ensure tempdir lifetimes do not drop -- require tempdir to exist on fs through the end of the test
        assert!(tmp1.path().is_dir());
        assert!(tmp2.path().is_dir());
        assert!(tmp3.path().is_dir());
    }

    /// Return VISUAL before EDITOR, do not default to PATH
    #[test]
    fn test_determine_editor_from_vars_visual() {
        let visual_var = "micro".to_owned();
        let editor_var = "hx".to_owned();

        let tmp1 = tempdir().expect("should create tempdir");
        let tmp2 = tempdir().expect("should create tempdir");
        let tmp3 = tempdir().expect("should create tempdir");

        let path_var = std::env::join_paths([&tmp1, &tmp2, &tmp3].map(|d| d.path().to_owned()))
            .expect("should path-join tmpdirs")
            .into_string()
            .expect("should convert paths from OsString to String");

        let nano = tmp1.path().join("nano");
        let vim = tmp2.path().join("vim");
        let vi = tmp2.path().join("vi");
        let emacs = tmp3.path().join("emacs");
        File::create(nano).expect("should create file");
        File::create(vim).expect("should create file");
        File::create(vi).expect("should create file");
        File::create(emacs).expect("should create file");

        assert_eq!(
            Edit::determine_editor_from_vars(visual_var, editor_var, path_var)
                .expect("should determine default editor"),
            (PathBuf::from("micro"), Vec::<String>::new())
        );

        // ensure tempdir lifetimes do not drop -- require tempdir to exist on fs through the end of the test
        assert!(tmp1.path().is_dir());
        assert!(tmp2.path().is_dir());
        assert!(tmp3.path().is_dir());
    }

    /// Fallback to EDITOR, no default editor available in PATH
    #[test]
    fn test_determine_editor_from_vars_editor() {
        let visual_var = "".to_owned();
        let editor_var = "hx".to_owned();

        let tmp1 = tempdir().expect("should create tempdir");
        let tmp2 = tempdir().expect("should create tempdir");
        let tmp3 = tempdir().expect("should create tempdir");

        let path_var = std::env::join_paths([&tmp1, &tmp2, &tmp3].map(|d| d.path().to_owned()))
            .expect("should path-join tmpdirs")
            .into_string()
            .expect("should convert paths from OsString to String");

        assert_eq!(
            Edit::determine_editor_from_vars(visual_var, editor_var, path_var)
                .expect("should determine default editor"),
            (PathBuf::from("hx"), Vec::<String>::new())
        );

        // ensure tempdir lifetimes do not drop -- require tempdir to exist on fs through the end of the test
        assert!(tmp1.path().is_dir());
        assert!(tmp2.path().is_dir());
        assert!(tmp3.path().is_dir());
    }

    /// Split VISUAL into editor and args
    #[test]
    fn test_determine_editor_from_vars_visual_with_args() {
        let visual_var = "  code -w --reuse-window   --userdata-dir /home/user/code  ".to_owned();
        let editor_var = "hx".to_owned();

        let path_var = "".to_owned();

        assert_eq!(
            Edit::determine_editor_from_vars(visual_var, editor_var, path_var)
                .expect("should determine default editor"),
            (
                PathBuf::from("code"),
                vec!["-w", "--reuse-window", "--userdata-dir", "/home/user/code"]
                    .into_iter()
                    .map(String::from)
                    .collect()
            )
        );
    }

    /// Split EDITOR into editor and args
    #[test]
    fn test_determine_editor_from_vars_editor_with_args() {
        let visual_var = "".to_owned();
        let editor_var = "code -w".to_owned();

        let path_var = "".to_owned();

        assert_eq!(
            Edit::determine_editor_from_vars(visual_var, editor_var, path_var)
                .expect("should determine default editor"),
            (
                PathBuf::from("code"),
                vec!["-w"].into_iter().map(String::from).collect()
            )
        );
    }

    /// VISUAL whitespace only defaults to EDITOR before PATH
    #[test]
    fn test_determine_editor_from_vars_visual_whitespace() {
        let visual_var = "       ".to_owned();
        let editor_var = "code -w".to_owned();

        let tmp1 = tempdir().expect("should create tempdir");
        let tmp2 = tempdir().expect("should create tempdir");
        let tmp3 = tempdir().expect("should create tempdir");

        let path_var = std::env::join_paths([&tmp1, &tmp2, &tmp3].map(|d| d.path().to_owned()))
            .expect("should path-join tmpdirs")
            .into_string()
            .expect("should convert paths from OsString to String");

        let nano = tmp1.path().join("nano");
        let vim = tmp2.path().join("vim");
        File::create(nano).expect("should create file");
        File::create(vim).expect("should create file");

        assert_eq!(
            Edit::determine_editor_from_vars(visual_var, editor_var, path_var)
                .expect("should determine default editor"),
            (
                PathBuf::from("code"),
                vec!["-w"].into_iter().map(String::from).collect()
            )
        );

        // ensure tempdir lifetimes do not drop -- require tempdir to exist on fs through the end of the test
        assert!(tmp1.path().is_dir());
        assert!(tmp2.path().is_dir());
        assert!(tmp3.path().is_dir());
    }

    /// EDITOR whitespace only defaults to editors on PATH
    #[test]
    fn test_determine_editor_from_vars_editor_whitespace() {
        let visual_var = "".to_owned();
        let editor_var = "       ".to_owned();

        let tmp1 = tempdir().expect("should create tempdir");
        let tmp2 = tempdir().expect("should create tempdir");
        let tmp3 = tempdir().expect("should create tempdir");

        let path_var = std::env::join_paths([&tmp1, &tmp2, &tmp3].map(|d| d.path().to_owned()))
            .expect("should path-join tmpdirs")
            .into_string()
            .expect("should convert paths from OsString to String");

        let nano = tmp1.path().join("nano");
        let vim = tmp2.path().join("vim");
        File::create(&nano).expect("should create file");
        File::create(vim).expect("should create file");

        assert_eq!(
            Edit::determine_editor_from_vars(visual_var, editor_var, path_var)
                .expect("should determine default editor"),
            (nano, Vec::new())
        );

        // ensure tempdir lifetimes do not drop -- require tempdir to exist on fs through the end of the test
        assert!(tmp1.path().is_dir());
        assert!(tmp2.path().is_dir());
        assert!(tmp3.path().is_dir());
    }

    /// VISUAL and EDITOR whitespace only defaults to editors on PATH
    #[test]
    fn test_determine_editor_from_vars_whitespace() {
        let visual_var = "       ".to_owned();
        let editor_var = "       ".to_owned();

        let tmp1 = tempdir().expect("should create tempdir");
        let tmp2 = tempdir().expect("should create tempdir");
        let tmp3 = tempdir().expect("should create tempdir");

        let path_var = std::env::join_paths([&tmp1, &tmp2, &tmp3].map(|d| d.path().to_owned()))
            .expect("should path-join tmpdirs")
            .into_string()
            .expect("should convert paths from OsString to String");

        let nano = tmp1.path().join("nano");
        let vim = tmp2.path().join("vim");
        File::create(&nano).expect("should create file");
        File::create(vim).expect("should create file");

        assert_eq!(
            Edit::determine_editor_from_vars(visual_var, editor_var, path_var)
                .expect("should determine default editor"),
            (nano, Vec::<String>::new())
        );

        // ensure tempdir lifetimes do not drop -- require tempdir to exist on fs through the end of the test
        assert!(tmp1.path().is_dir());
        assert!(tmp2.path().is_dir());
        assert!(tmp3.path().is_dir());
    }

    /// If no no manifest file or contents are provided,
    /// edits should be blocked if the local checkout is out of sync.
    #[tokio::test]
    async fn edit_requires_sync_checkout() {
        let owner = "owner".parse().unwrap();
        let (flox, _temp_dir_handle) = flox_instance_with_optional_floxhub(Some(&owner));
        let old_contents = indoc! {r#"
            version = 1
        "#};

        let new_contents = indoc! {r#"
            version = 1

            [vars]
            foo = "bar"
        "#};

        let environment = mock_managed_environment_unlocked(&flox, old_contents, owner);

        // edit the local manifest
        fs::write(environment.manifest_path(&flox).unwrap(), new_contents).unwrap();

        let mut concrete = ConcreteEnvironment::Managed(environment);
        let env_detail = env_detail_from_concrete(&flox, &concrete);
        let err = Edit::edit_manifest(&flox, &mut concrete, None, env_detail)
            .await
            .expect_err("edit should fail");

        let err = err
            .downcast::<ManagedEnvironmentError>()
            .expect("should be a ManagedEnvironmentError");

        assert!(matches!(err, ManagedEnvironmentError::CheckoutOutOfSync));
    }

    /// If a manifest file or contents are provided, edit succeeds despite local changes.
    #[tokio::test]
    async fn edit_with_file_ignores_local_changes() {
        let owner = "owner".parse().unwrap();
        let (flox, _temp_dir_handle) = flox_instance_with_optional_floxhub(Some(&owner));
        let old_contents = indoc! {r#"
            version = 1
        "#};

        let new_contents = indoc! {r#"
            version = 1

            [vars]
            foo = "bar"
        "#};

        let environment = mock_managed_environment_unlocked(&flox, old_contents, owner);

        // edit the local manifest
        fs::write(environment.manifest_path(&flox).unwrap(), new_contents).unwrap();

        let mut concrete = ConcreteEnvironment::Managed(environment);
        let env_detail = env_detail_from_concrete(&flox, &concrete);
        Edit::edit_manifest(
            &flox,
            &mut concrete,
            Some(new_contents.to_string()),
            env_detail,
        )
        .await
        .expect("edit should succeed");
    }

    /// When the [include] section is modified, a warning is printed
    #[tokio::test]
    async fn edit_warns_when_include_changed() {
        let (flox, tempdir) = flox_instance();
        let (subscriber, writer) = test_subscriber_message_only();

        // Create composer environment
        let composer_path = tempdir.path().join("composer");
        let mut composer_manifest_contents = indoc! {r#"
        version = 1
        "#};
        fs::create_dir(&composer_path).unwrap();
        let composer = new_path_environment_in(&flox, composer_manifest_contents, &composer_path);

        // Create dep environment
        let dep_path = tempdir.path().join("dep");
        let dep_manifest_contents = indoc! {r#"
        version = 1

        [vars]
        foo = "dep"
        "#};

        fs::create_dir(&dep_path).unwrap();
        let mut dep = new_path_environment_in(&flox, dep_manifest_contents, &dep_path);
        dep.lockfile(&flox).unwrap();

        composer_manifest_contents = indoc! {r#"
        version = 1

        [include]
        environments = [
          { dir = "../dep" }
        ]
        "#};
        let composer_new_manifest_path = tempdir.path().join("temporary-manifest.toml");
        fs::write(&composer_new_manifest_path, composer_manifest_contents).unwrap();

        Edit {
            environment: EnvironmentSelect::Dir(composer.parent_path().unwrap()),
            action: EditAction::EditManifest {
                file: Some(composer_new_manifest_path),
            },
        }
        .handle(flox)
        .with_subscriber(subscriber)
        .await
        .unwrap();

        assert_eq!(writer.to_string(), indoc! {"
            ✔ Environment successfully updated.
            ℹ Run 'flox list -c' to see merged manifest.
            "});
    }

    #[tokio::test]
    async fn edit_warns_when_fields_overridden() {
        let (flox, tempdir) = flox_instance();
        let (subscriber, writer) = test_subscriber_message_only();

        let mut dep = new_path_environment(&flox, indoc! {r#"
            version = 1

            [vars]
            foo = "dep1"
        "#});
        dep.lockfile(&flox).unwrap();

        // Lock with includes but no top-level overrides yet.
        let composer_original_manifest = formatdoc! {r#"
            version = 1

            [include]
            environments = [
                {{ dir = "{dir}", name = "dep" }},
            ]"#,
            dir = dep.parent_path().unwrap().to_string_lossy(),
        };
        let mut composer = new_path_environment(&flox, &composer_original_manifest);
        composer.lockfile(&flox).unwrap();

        // Edit with top-level overrides.
        let composer_new_manifest = formatdoc! {r#"
            {composer_original_manifest}

            [vars]
            foo = "composer"
        "#};
        let composer_new_manifest_path = tempdir.path().join("temporary-manifest.toml");
        fs::write(&composer_new_manifest_path, composer_new_manifest).unwrap();

        Edit {
            environment: EnvironmentSelect::Dir(composer.parent_path().unwrap()),
            action: EditAction::EditManifest {
                file: Some(composer_new_manifest_path),
            },
        }
        .handle(flox)
        .with_subscriber(subscriber)
        .await
        .unwrap();

        // - overrides are shown even if `includes` didn't change.
        // - hint to see the merged manifest is shown.
        assert_eq!(writer.to_string(), indoc! {"
            ✔ Environment successfully updated.
            ℹ The following manifest fields were overridden during merging:
            - This environment set:
              - vars.foo
            ℹ Run 'flox list -c' to see merged manifest.
            "});
    }

    #[test]
    fn recover_edit_loop_result_lockfile_incompatible() {
        let expected_systems = vec!["aarch64-linux".to_string(), "x86_64-linux".to_string()];
        let result = Err(EnvironmentError::Core(CoreEnvironmentError::BuildEnv(
            BuildEnvError::LockfileIncompatible {
                systems: expected_systems.clone(),
            },
        )));

        let Ok(Err(EnvironmentError::Core(CoreEnvironmentError::BuildEnv(
            BuildEnvError::LockfileIncompatible { systems },
        )))) = Edit::make_interactively_recoverable(result)
        else {
            panic!("expected recoverable LockfileIncompatible error");
        };

        assert_eq!(systems, expected_systems);
    }

    #[test]
    fn recover_edit_loop_result_lockfile_missing_current_system() {
        let current_system = env!("NIX_TARGET_SYSTEM").to_string();
        let expected_locked = vec!["x86_64-linux".to_string()];
        let result = Err(EnvironmentError::Core(CoreEnvironmentError::BuildEnv(
            BuildEnvError::LockfileMissingCurrentSystem {
                system: current_system.clone(),
                locked_systems: expected_locked.clone(),
            },
        )));

        let Ok(Err(EnvironmentError::Core(CoreEnvironmentError::BuildEnv(
            BuildEnvError::LockfileMissingCurrentSystem {
                system,
                locked_systems,
            },
        )))) = Edit::make_interactively_recoverable(result)
        else {
            panic!("expected recoverable LockfileMissingCurrentSystem error");
        };

        assert_eq!((system, locked_systems), (current_system, expected_locked));
    }

    #[test]
    fn recover_edit_loop_result_incompatible_system_resolution_variants() {
        let current_system = env!("NIX_TARGET_SYSTEM").to_string();
        let cases = vec![
            EnvironmentError::Core(CoreEnvironmentError::Resolve(
                ResolveError::UnrecognizedSystem("bogus-system".to_string()),
            )),
            EnvironmentError::Core(CoreEnvironmentError::Resolve(
                ResolveError::SystemUnavailableInManifest {
                    install_id: "hello".to_string(),
                    system: "x86_64-linux".to_string(),
                    enabled_systems: vec![current_system.clone()],
                },
            )),
            EnvironmentError::Core(CoreEnvironmentError::Resolve(
                ResolveError::ResolutionFailed(ResolutionFailures(vec![
                    ResolutionFailure::PackageUnavailableOnSomeSystems {
                        catalog_message: MsgAttrPathNotFoundNotFoundForAllSystems {
                            level: MessageLevel::Error,
                            msg: "unavailable".to_string(),
                            attr_path: "hello".to_string(),
                            install_id: "hello".to_string(),
                            valid_systems: vec!["x86_64-linux".to_string()],
                        },
                        invalid_systems: vec![current_system],
                    },
                ])),
            )),
        ];

        for err in cases {
            let expected_msg = err.to_string();
            let recovered = Edit::make_interactively_recoverable(Err(err))
                .expect("incompatible-system resolution error should be recoverable")
                .expect_err("should preserve inner error");
            assert_eq!(recovered.to_string(), expected_msg);
        }
    }

    #[test]
    fn recover_edit_loop_result_rejects_unrecoverable_errors() {
        let corrupt_json_err = serde_json::from_str::<serde_json::Value>("{").unwrap_err();
        let cases: Vec<(&str, EnvironmentError)> = vec![
            (
                "corrupt lockfile",
                EnvironmentError::Core(CoreEnvironmentError::Lockfile(LockfileError::ParseJson(
                    corrupt_json_err,
                ))),
            ),
            (
                "prior transaction",
                EnvironmentError::Core(CoreEnvironmentError::PriorTransaction(PathBuf::from(
                    ".flox/env.tmp",
                ))),
            ),
            (
                "call nix build",
                EnvironmentError::Core(CoreEnvironmentError::BuildEnv(
                    BuildEnvError::CallNixBuild(std::io::Error::other("missing nix")),
                )),
            ),
            (
                "link error",
                EnvironmentError::Core(CoreEnvironmentError::BuildEnv(BuildEnvError::Link(
                    "link failed".to_string(),
                ))),
            ),
            (
                "service write config",
                EnvironmentError::Core(CoreEnvironmentError::Services(ServiceError::WriteConfig(
                    std::io::Error::other("disk full"),
                ))),
            ),
            (
                "managed checkout out of sync",
                EnvironmentError::ManagedEnvironment(ManagedEnvironmentError::CheckoutOutOfSync),
            ),
        ];

        for (label, err) in cases {
            let expected_msg = err.to_string();
            let Err(actual) = Edit::make_interactively_recoverable(Err(err)) else {
                panic!("{label}: expected unrecoverable error");
            };
            assert_eq!(actual.to_string(), expected_msg, "{label}");
        }
    }

    #[tokio::test]
    async fn interactive_edit_preserves_edits_across_incompatible_system_retries() {
        let (flox, _temp_dir_handle) = flox_instance();
        let initial_manifest = "version = 1\n";
        let mut env = new_path_environment(&flox, initial_manifest);
        env.lockfile(&flox).unwrap();

        let incompatible_base = manifest_contents_with_latest_schema_and_incompatible_system();
        let first_edit = formatdoc! {"
            {incompatible_base}
            [vars]
            kept = \"first\"
        "};
        let second_addition = "extra = \"second\"\n";

        let mut edit_attempt = 0usize;
        let mut prompt_count = 0usize;
        let result = Edit::interactive_edit_with(
            &flox,
            &mut env,
            |tmp_path| {
                edit_attempt += 1;
                match edit_attempt {
                    1 => {
                        assert_eq!(fs::read_to_string(tmp_path).unwrap(), initial_manifest);
                        fs::write(tmp_path, &first_edit).unwrap();
                        Ok(first_edit.clone())
                    },
                    2 => {
                        let preserved = fs::read_to_string(tmp_path).unwrap();
                        assert_eq!(preserved, first_edit);
                        let second_edit = format!("{preserved}{second_addition}");
                        fs::write(tmp_path, &second_edit).unwrap();
                        Ok(second_edit)
                    },
                    3 => {
                        let preserved = fs::read_to_string(tmp_path).unwrap();
                        assert_eq!(preserved, format!("{first_edit}{second_addition}"));
                        fs::write(tmp_path, initial_manifest).unwrap();
                        Ok(initial_manifest.to_string())
                    },
                    other => panic!("unexpected edit attempt {other}"),
                }
            },
            || {
                prompt_count += 1;
                async { Ok(true) }
            },
        )
        .await
        .expect("edit should succeed once manifest is restored");

        assert_eq!(result, EditResult::Unchanged);
        assert_eq!((edit_attempt, prompt_count), (3, 2));
        assert_eq!(
            fs::read_to_string(env.manifest_path(&flox).unwrap()).unwrap(),
            initial_manifest
        );
    }

    #[tokio::test]
    async fn interactive_edit_cancel_after_incompatible_system_keeps_original_manifest() {
        let (flox, _temp_dir_handle) = flox_instance();
        let initial_manifest = "version = 1\n";
        let mut env = new_path_environment(&flox, initial_manifest);
        let incompatible_edit = formatdoc! {"
            {}
            [vars]
            kept = \"unsaved\"
        ", manifest_contents_with_latest_schema_and_incompatible_system()};

        let mut prompt_count = 0usize;
        let err = Edit::interactive_edit_with(
            &flox,
            &mut env,
            |tmp_path| {
                fs::write(tmp_path, &incompatible_edit).unwrap();
                Ok(incompatible_edit.clone())
            },
            || {
                prompt_count += 1;
                async { Ok(false) }
            },
        )
        .await
        .expect_err("declining to continue should cancel the edit");

        assert_eq!(prompt_count, 1);
        assert_eq!(err.to_string(), "Environment editing canceled");
        assert_eq!(
            fs::read_to_string(env.manifest_path(&flox).unwrap()).unwrap(),
            initial_manifest
        );
    }

    #[tokio::test]
    async fn interactive_edit_preserves_edits_for_incompatible_managed_environment() {
        let owner = "owner".parse().unwrap();
        let (flox, _temp_dir_handle) = flox_instance_with_optional_floxhub(Some(&owner));
        let incompatible_manifest = manifest_contents_with_latest_schema_and_incompatible_system();
        let mut env = mock_managed_environment_unlocked(&flox, &incompatible_manifest, owner);
        let edited_manifest = formatdoc! {"
            {incompatible_manifest}
            [vars]
            foo = \"bar\"
        "};

        let mut edit_attempt = 0usize;
        let mut prompt_count = 0usize;
        let err = Edit::interactive_edit_with(
            &flox,
            &mut env,
            |tmp_path| {
                edit_attempt += 1;
                match edit_attempt {
                    1 => {
                        fs::write(tmp_path, &edited_manifest).unwrap();
                        Ok(edited_manifest.clone())
                    },
                    2 => {
                        let preserved = fs::read_to_string(tmp_path).unwrap();
                        assert_eq!(preserved, edited_manifest);
                        Ok(preserved)
                    },
                    other => panic!("unexpected edit attempt {other}"),
                }
            },
            || {
                prompt_count += 1;
                let keep_editing = prompt_count == 1;
                async move { Ok(keep_editing) }
            },
        )
        .await
        .expect_err("declining on second prompt should cancel the edit");

        assert_eq!((edit_attempt, prompt_count), (2, 2));
        assert_eq!(err.to_string(), "Environment editing canceled");
        assert_eq!(
            fs::read_to_string(env.manifest_path(&flox).unwrap()).unwrap(),
            incompatible_manifest
        );
    }

    #[tokio::test]
    async fn interactive_edit_aborts_without_prompt_on_corrupt_lockfile() {
        let (flox, _temp_dir_handle) = flox_instance();
        let initial_manifest = "version = 1\n";
        let mut env = new_path_environment(&flox, initial_manifest);
        fs::write(env.lockfile_path(&flox).unwrap(), "{not valid json").unwrap();

        let edited_manifest = formatdoc! {"
            {initial_manifest}
            [vars]
            foo = \"bar\"
        "};

        let mut prompt_count = 0usize;
        let err = Edit::interactive_edit_with(
            &flox,
            &mut env,
            |tmp_path| {
                fs::write(tmp_path, &edited_manifest).unwrap();
                Ok(edited_manifest.clone())
            },
            || {
                prompt_count += 1;
                async { Ok(true) }
            },
        )
        .await
        .expect_err("corrupt lockfile should abort without entering recovery loop");

        assert_eq!(prompt_count, 0);
        let err = err
            .downcast::<EnvironmentError>()
            .expect("should be an EnvironmentError");
        assert!(
            matches!(
                err,
                EnvironmentError::Core(CoreEnvironmentError::Lockfile(LockfileError::ParseJson(_)))
            ),
            "unexpected error: {err:?}"
        );
        assert_eq!(
            fs::read_to_string(env.manifest_path(&flox).unwrap()).unwrap(),
            initial_manifest
        );
    }

    #[tokio::test]
    async fn edit_with_incompatible_system_file_fails_without_modifying_manifest() {
        let (flox, _temp_dir_handle) = flox_instance();
        let initial_manifest = "version = 1\n";
        let env = new_path_environment(&flox, initial_manifest);
        let manifest_path = env.manifest_path(&flox).unwrap();
        let incompatible_manifest = manifest_contents_with_latest_schema_and_incompatible_system();

        let mut concrete = ConcreteEnvironment::Path(env);
        let env_detail = env_detail_from_concrete(&flox, &concrete);
        let err = Edit::edit_manifest(
            &flox,
            &mut concrete,
            Some(incompatible_manifest),
            env_detail,
        )
        .await
        .expect_err("non-interactive edit -f should fail on incompatible system");

        let err = err
            .downcast::<EnvironmentError>()
            .expect("should be an EnvironmentError");
        assert!(
            matches!(
                err,
                EnvironmentError::Core(CoreEnvironmentError::BuildEnv(
                    BuildEnvError::LockfileIncompatible { .. }
                ))
            ),
            "unexpected error: {err:?}"
        );
        assert_eq!(fs::read_to_string(manifest_path).unwrap(), initial_manifest);
    }
}
