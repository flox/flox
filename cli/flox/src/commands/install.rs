use std::collections::{HashMap, HashSet};
use std::io::Write;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, anyhow, bail};
use bpaf::Bpaf;
use chrono::{DateTime, TimeDelta, Utc};
use flox_core::data::environment_ref::DEFAULT_NAME;
use flox_events::{CliEnvironmentPayload, CliPackagePayload, EventKind, EventsHub, Outcome};
use flox_manifest::compose::{
    COMPOSER_MANIFEST_ID,
    new_package_overrides,
    package_overrides_for_manifest_id,
};
use flox_manifest::lockfile::{LockedPackage, LockedPackageCatalog};
use flox_manifest::parsed::latest::SelectedOutputs;
use flox_manifest::raw::{
    CatalogPackage,
    PackageModification,
    PackageToInstall,
    PackageToModify,
    catalog_packages_to_install,
};
use flox_rust_sdk::flox::Flox;
use flox_rust_sdk::models::environment::managed_environment::ManagedEnvironmentError;
use flox_rust_sdk::models::environment::remote_environment::{
    RemoteEnvironment,
    RemoteEnvironmentError,
};
use flox_rust_sdk::models::environment::{
    CoreEnvironmentError,
    Environment,
    EnvironmentError,
    InstallationAttempt,
    ManagedPointer,
    diff_lockfiles_for_system,
};
use flox_rust_sdk::models::user_state::{
    lock_and_read_user_state_file,
    user_state_path,
    write_user_state_file,
};
use flox_rust_sdk::providers::lock_manifest::{
    ResolutionFailure,
    ResolutionFailures,
    ResolveError,
};
use floxhub_client::MsgAttrPathNotFoundNotFoundForAllSystems;
use indoc::formatdoc;
use itertools::Itertools;
use shell_gen::ShellWithPath;
use tracing::{debug, info_span, instrument, span, warn};

use super::services::warn_manifest_changes_for_services;
use super::{EnvironmentSelect, environment_select};
use crate::commands::{
    ConcreteEnvironment,
    EnvironmentSelectError,
    NoEnvironmentError,
    ensure_auth,
    environment_description,
};
use crate::utils::detect_shell::detect_shell_for_in_place;
use crate::utils::dialog::{Dialog, Select};
use crate::utils::didyoumean::add_package_suggestions;
use crate::utils::errors::format_error;
use crate::utils::events::env_detail_from_concrete;
use crate::utils::message::{self};
use crate::utils::tracing::sentry_set_tag;
use crate::{Exit, environment_subcommand_metric, subcommand_metric};

/// Snapshot age threshold beyond which installing an unpinned catalog package emits a warning.
const OLD_SNAPSHOT_THRESHOLD: TimeDelta = TimeDelta::days(365);

// Install a package into an environment
#[derive(Bpaf, Clone)]
pub struct Install {
    #[bpaf(external(environment_select), fallback(Default::default()))]
    environment: EnvironmentSelect,

    /// Option to specify a package ID
    #[bpaf(external(pkg_with_id_option), many)]
    id: Vec<PkgWithIdOption>,

    /// Packages specified without explicit ids
    #[bpaf(positional("packages"))]
    packages: Vec<String>,
}

#[derive(Debug, Bpaf, Clone)]
#[bpaf(adjacent)]
#[allow(clippy::manual_non_exhaustive)]
pub struct PkgWithIdOption {
    /// Install a package and assign an explicit ID
    #[bpaf(long("id"), short('i'))]
    _option: (),

    /// ID of the package to install
    #[bpaf(positional("id"))]
    pub id: String,

    /// The pkg-path of the package to install as shown by 'flox search'
    ///
    /// Append `@<version>` to specify a version requirement
    #[bpaf(positional("package"))]
    pub pkg: String,
}

/// A container for packages during a retry attempt.
///
/// If some packages fail to resolve because they lack all of the requested
/// systems, we retry the installation with only the available systems. In that
/// case we warn about those packages, but install the other packages as usual.
/// This container allows us to record whether we should warn or not during
/// this second installation attempt.
#[derive(Debug, Clone)]
struct PackageToInstallRetry {
    system_subset: bool,
    pkg: PackageToInstall,
}

/// A container for the packages that a user attempted to install.
#[derive(Debug, Clone)]
struct PartitionedPackages {
    successes: Vec<PackageToInstall>,
    system_subsets: Vec<PackageToInstall>,
    already_installed: Vec<PackageToInstall>,
    outputs_updated: Vec<(PackageToInstall, SelectedOutputs)>,
}

impl Install {
    #[instrument(name = "install", skip_all)]
    pub async fn handle(self, mut flox: Flox) -> Result<()> {
        subcommand_metric!("install");

        debug!(
            "attempting to install packages [{}] to {:?}",
            self.packages.as_slice().join(", "),
            self.environment
        );

        // Ensure the user is logged in for the following remote operations
        if let EnvironmentSelect::Remote(_) = self.environment {
            ensure_auth(&mut flox).await?;
        }

        let mut packages_to_install = self
            .packages
            .iter()
            .map(|p| PackageToInstall::parse(&flox.system, p))
            .collect::<Result<Vec<_>, _>>()?;
        let pkgs_with_ids = self
            .id
            .iter()
            .map(|p| {
                let mut pkg = PackageToInstall::parse(&flox.system, &p.pkg);
                if let Ok(ref mut pkg) = pkg {
                    pkg.set_id(&p.id);
                }
                pkg
            })
            .collect::<Result<Vec<_>, _>>()?;
        packages_to_install.extend(pkgs_with_ids.into_iter());
        if packages_to_install.is_empty() {
            bail!("Must specify at least one package");
        }

        let mut concrete_environment = match self
            .environment
            .detect_concrete_environment(&mut flox, "Install to")
            .await
        {
            Ok(concrete_environment) => concrete_environment,
            Err(EnvironmentSelectError::EnvironmentError(EnvironmentError::DotFloxNotFound(
                ref dir,
            ))) => {
                let parent = dir.parent().unwrap_or(dir).display().to_string();
                Err(NoEnvironmentError::Directory(parent))?
            },
            Err(e @ EnvironmentSelectError::EnvNotFoundInCurrentDirectory) => {
                try_create_default_environment_interactive(
                    &mut flox,
                    e,
                    &self.packages,
                    &packages_to_install,
                )
                .await?
            },
            Err(EnvironmentSelectError::Anyhow(e)) => Err(e)?,
            Err(e) => Err(e)?,
        };
        environment_subcommand_metric!("install", concrete_environment);
        if let Err(err) = EventsHub::global().record_event(EventKind::CliEnvironmentInstall(
            CliEnvironmentPayload::new(env_detail_from_concrete(&flox, &concrete_environment)),
        )) {
            debug!(error = %err, "Failed to record v2 event");
        }

        let description = environment_description(&concrete_environment)?;

        // Get a list of the packages that this environment is already overriding via composition.
        let old_lockfile = concrete_environment.existing_lockfile(&flox)?;
        let former_default_systems_notice =
            message::FormerDefaultSystemsNotice::new(&concrete_environment, &flox);
        let existing_composer_package_overrides = old_lockfile
            .as_ref()
            .and_then(|lockfile| lockfile.compose.as_ref())
            .map(|compose| {
                package_overrides_for_manifest_id(&compose.warnings, COMPOSER_MANIFEST_ID)
            })
            .unwrap_or_default();

        // We don't know the contents of the packages field when the span is created
        sentry_set_tag(
            "packages",
            Install::format_packages_for_tracing(&packages_to_install),
        );

        let span = info_span!(
            "install",
            progress = format!(
                "Installing {} package(s) to environment {description}...",
                packages_to_install.len()
            )
        );
        let installation =
            span.in_scope(|| concrete_environment.install(&packages_to_install, &flox));

        let (packages_retried, installation) = match installation {
            Ok(installation) => (None, installation),
            Err(err) => {
                if let Some((failures, packages_retry)) =
                    Self::need_retry_with_valid_systems(&err, &packages_to_install)
                {
                    let res = Self::retry_install_for_valid_systems(
                        &flox,
                        &mut concrete_environment,
                        failures,
                        &packages_retry,
                    );
                    match res {
                        Ok(installation) => (Some(packages_retry), installation),
                        Err(err) => (None, Self::handle_error(err, &flox, &packages_to_install)?),
                    }
                } else {
                    (None, Self::handle_error(err, &flox, &packages_to_install)?)
                }
            },
        };

        let lockfile = concrete_environment
            .existing_lockfile(&flox)?
            .ok_or(anyhow!(
                "Expected lockfile to exist after successful install"
            ))?;

        // Get the new set of composer overrides
        let new_composer_package_overrides = lockfile
            .clone()
            .compose
            .map(|c| c.warnings)
            .map(|warnings| package_overrides_for_manifest_id(&warnings, COMPOSER_MANIFEST_ID))
            .unwrap_or_default();
        let new_package_overrides = new_package_overrides(
            &existing_composer_package_overrides,
            &new_composer_package_overrides,
        );

        let installed = if let Some(packages_retried) = packages_retried {
            packages_retried
        } else {
            packages_to_install
                .iter()
                .map(|p| PackageToInstallRetry {
                    system_subset: false,
                    pkg: p.clone(),
                })
                .collect::<Vec<_>>()
        };
        let partitioned = Self::partition_installed_packages(&installed, &installation);

        // Print status messages for the installation attempt
        message::packages_successfully_installed(&partitioned.successes, &description);
        message::packages_with_additional_outputs(&partitioned.successes, &lockfile, &flox.system);
        message::packages_installed_with_system_subsets(&partitioned.system_subsets);
        message::packages_already_installed(&partitioned.already_installed, &description);
        message::packages_outputs_updated(&partitioned.outputs_updated, &description);
        message::packages_newly_overridden_by_composer(&new_package_overrides);
        message::print_default_systems_changed(old_lockfile.as_ref(), &lockfile);
        drop(former_default_systems_notice);
        // Packages in a group share one resolution point, so adding one can
        // move the others. The diff only covers packages that were locked
        // before, which leaves out the ones just installed.
        message::packages_changed_by_install(
            &diff_lockfiles_for_system(old_lockfile.as_ref(), &lockfile, &flox.system),
            &description,
        );

        if !installation.modifications.is_empty() {
            for warning in Self::check_old_rev_dates(
                &lockfile.packages,
                &installation.modifications,
                &flox.system,
                Utc::now(),
            ) {
                message::warning(warning);
            }
            for warning in Self::generate_unfree_and_broken_warnings(
                &lockfile.packages,
                &catalog_packages_to_install(&packages_to_install),
            ) {
                message::warning(warning);
            }
            warn_manifest_changes_for_services(&flox, &concrete_environment);
        }

        // Both telemetry stacks emit in parallel through the dormant
        // phase; the new-pipeline per-package mirrors in this PR are
        // no-ops in production until the cutover installs an
        // `EventsHub` client. Net-new on this branch: legacy emits
        // nothing per-package on success.
        let hub = EventsHub::global();
        for package in &packages_to_install {
            if let Err(err) = hub.record_event(EventKind::CliPackageInstall(
                CliPackagePayload::new(Install::package_identifier(package), Outcome::Success),
            )) {
                debug!(error = %err, "Failed to record v2 event");
            }
        }

        Ok(())
    }

    fn format_packages_for_tracing(packages: &[PackageToInstall]) -> String {
        packages.iter().map(Install::package_identifier).join(",")
    }

    /// Per-package identifier emitted on `cli.package.install` events.
    /// Same source values as [`Install::format_packages_for_tracing`]
    /// joins into the legacy `failed_packages` string.
    fn package_identifier(p: &PackageToInstall) -> String {
        match p {
            PackageToInstall::Catalog(pkg) => pkg.pkg_path.clone(),
            PackageToInstall::Flake(pkg) => pkg.url.to_string(),
            PackageToInstall::StorePath(pkg) => pkg.store_path.display().to_string(),
        }
    }

    fn partition_installed_packages(
        pkgs: &[PackageToInstallRetry],
        installation: &InstallationAttempt,
    ) -> PartitionedPackages {
        let (partials, maybe_successes): (Vec<_>, Vec<_>) =
            pkgs.iter().partition(|p| p.system_subset);
        let partials = partials
            .into_iter()
            .cloned()
            .map(|p| p.pkg)
            .collect::<Vec<_>>();
        let maybe_successes = maybe_successes
            .into_iter()
            .cloned()
            .map(|p| p.pkg)
            .collect::<Vec<_>>();

        let mut successes = Vec::new();
        let mut already_installed = Vec::new();
        let mut outputs_updated = Vec::new();

        for pkg in maybe_successes {
            let id = pkg.id();
            if let Some(m) = installation
                .modifications
                .iter()
                .find(|m| m.install_id == id)
            {
                match &m.modification {
                    PackageModification::Add(_) => successes.push(pkg),
                    PackageModification::UpdateOutputs(outputs) => {
                        outputs_updated.push((pkg, outputs.clone()))
                    },
                    PackageModification::Remove => unreachable!(),
                }
            } else {
                already_installed.push(pkg);
            }
        }

        PartitionedPackages {
            successes,
            system_subsets: partials,
            already_installed,
            outputs_updated,
        }
    }

    fn need_retry_with_valid_systems(
        err: &EnvironmentError,
        requested_packages: &[PackageToInstall],
    ) -> Option<(ResolutionFailures, Vec<PackageToInstallRetry>)> {
        match err {
            EnvironmentError::Core(CoreEnvironmentError::Resolve(
                ResolveError::ResolutionFailed(failures),
            )) if failures.0.iter().all(|f| {
                matches!(f, ResolutionFailure::PackageUnavailableOnSomeSystems { .. })
            }) =>
            {
                let mut packages = requested_packages
                    .iter()
                    .cloned()
                    .map(|p| {
                        (p.id().to_string(), PackageToInstallRetry {
                            system_subset: false,
                            pkg: p,
                        })
                    })
                    .collect::<HashMap<_, _>>();

                for failure in &failures.0 {
                    let ResolutionFailure::PackageUnavailableOnSomeSystems {
                        catalog_message:
                            MsgAttrPathNotFoundNotFoundForAllSystems {
                                install_id,
                                valid_systems,
                                ..
                            },
                        invalid_systems: _,
                    }: &ResolutionFailure = failure
                    else {
                        unreachable!(
                            "already checked that these failures are 'package unavailable on some systems'"
                        )
                    };

                    let Some(pkg_retry) = packages.get_mut(install_id) else {
                        warn!(install_id, "resolution failure for nonexistent package");
                        continue;
                    };

                    let PackageToInstall::Catalog(CatalogPackage {
                        ref mut systems, ..
                    }) = pkg_retry.pkg
                    else {
                        warn!(
                            install_id,
                            ?pkg_retry.pkg,
                            "resolution failure for non-catalog package"
                        );
                        continue;
                    };

                    // Update this package retry
                    *systems = Some(valid_systems.clone());
                    pkg_retry.system_subset = true;
                }

                let packages = packages.into_values().collect::<Vec<_>>();
                Some((failures.clone(), packages))
            },
            _ => None,
        }
    }

    fn retry_install_for_valid_systems(
        flox: &Flox,
        environment: &mut dyn Environment,
        failures: ResolutionFailures,
        packages_to_retry: &[PackageToInstallRetry],
    ) -> Result<InstallationAttempt, EnvironmentError> {
        let span = span!(
            tracing::Level::INFO,
            "install",
            progress = "Installing packages for available systems"
        );
        let packages_installable = packages_to_retry
            .iter()
            .cloned()
            .map(|p| p.pkg)
            .collect::<Vec<_>>();
        let install_result = span.in_scope(|| environment.install(&packages_installable, flox));

        match install_result {
            Ok(install_attempt) => Ok(install_attempt),
            Err(err) => {
                debug!("install error: {:?}", err);
                let mut failures = failures;
                let msg = formatdoc! {"
                    While attempting to install for available systems, the following error occurred:
                    {err}
                    ", err = format_error(&err).trim()
                };
                failures.0.push(ResolutionFailure::FallbackMessage { msg });
                Err(EnvironmentError::Core(CoreEnvironmentError::Resolve(
                    ResolveError::ResolutionFailed(failures),
                )))
            },
        }
    }

    /// Handle an error that occurred during installation.
    /// Some errors are recoverable and will return with [Ok].
    fn handle_error(
        err: EnvironmentError,
        flox: &Flox,
        packages: &[PackageToInstall],
    ) -> Result<InstallationAttempt> {
        debug!("install error: {:?}", err);

        subcommand_metric!(
            "install",
            "failed_packages" = Install::format_packages_for_tracing(packages)
        );

        let hub = EventsHub::global();
        for package in packages {
            if let Err(err) = hub.record_event(EventKind::CliPackageInstall(
                CliPackagePayload::new(Install::package_identifier(package), Outcome::Failure),
            )) {
                debug!(error = %err, "Failed to record v2 event");
            }
        }

        Err(add_package_suggestions(flox, err).into())
    }

    /// Generate warnings to print to the user about unfree and broken packages.
    fn generate_unfree_and_broken_warnings(
        locked_packages: &[LockedPackage],
        packages_to_install: &[CatalogPackage],
    ) -> Vec<String> {
        let mut warnings = vec![];

        // There could be multiple packages with the same install_id but different systems.
        // A package could be broken on one system but not another.
        // So just keep track of which install_ids we've warned for.
        // TODO: does the warning need to take system into account?
        let mut warned_unfree = HashSet::new();
        let mut warned_broken = HashSet::new();
        for locked_package in locked_packages.iter() {
            // If unfree && just installed && we haven't already warned for this install_id,
            // warn that this package is unfree
            if locked_package.unfree() == Some(true)
                && packages_to_install
                    .iter()
                    .any(|p| locked_package.install_id() == p.id)
                && !warned_unfree.contains(&locked_package.install_id())
            {
                warnings.push(format!("The package '{}' has an unfree license, please verify the licensing terms of use", locked_package.install_id()));
                warned_unfree.insert(locked_package.install_id());
            }

            // If broken && just installed && we haven't already warned for this install_id,
            // warn that this package is broken
            if locked_package.broken() == Some(true)
                && packages_to_install
                    .iter()
                    .any(|p| locked_package.install_id() == p.id)
                && !warned_broken.contains(&locked_package.install_id())
            {
                warnings.push(format!("The package '{}' is marked as broken, it may not behave as expected during runtime.", locked_package.install_id()));
                warned_broken.insert(locked_package.install_id());
            }
        }
        warnings
    }

    /// Generate warnings when a newly installed catalog package without a
    /// version specifier resolved to a snapshot older than [OLD_SNAPSHOT_THRESHOLD].
    ///
    /// Inspects `modifications` rather than `packages_to_install` so already-installed
    /// or output-updated packages are not warned about. For multi-system packages,
    /// checks `current_system` first and falls back to the newest locked revision so
    /// system-subset installs still surface old snapshots without duplicate warnings.
    fn check_old_rev_dates(
        locked_packages: &[LockedPackage],
        modifications: &[PackageToModify],
        current_system: &str,
        now: DateTime<Utc>,
    ) -> Vec<String> {
        let mut warned = HashSet::new();
        let mut warnings = Vec::new();

        for modification in modifications {
            let PackageModification::Add(PackageToInstall::Catalog(pkg)) =
                &modification.modification
            else {
                continue;
            };
            // Pinned packages intentionally select a historical revision.
            if pkg.version.is_some() {
                continue;
            }
            if !warned.insert(pkg.id.as_str()) {
                continue;
            }

            let Some(rev_date) =
                Self::locked_catalog_rev_date(locked_packages, &pkg.id, current_system)
            else {
                continue;
            };

            if now.signed_duration_since(rev_date) > OLD_SNAPSHOT_THRESHOLD {
                warnings.push(formatdoc! {"
                    To meet requirements, '{install_id}' was installed from {rev_date}.
                    Run 'flox show {pkg_path}' to see available versions.
                    Set a separate 'pkg-group' with 'flox edit' if another package holds it back.",
                    install_id = pkg.id,
                    pkg_path = pkg.pkg_path,
                    rev_date = rev_date.format("%Y-%m-%d"),
                });
            }
        }

        warnings
    }

    /// Return the locked catalog `rev_date` for `install_id`, preferring
    /// `current_system` and falling back to the newest revision across other
    /// locked systems (e.g. when a package is only available on a subset of systems).
    fn locked_catalog_rev_date(
        locked_packages: &[LockedPackage],
        install_id: &str,
        current_system: &str,
    ) -> Option<DateTime<Utc>> {
        let catalog_entries: Vec<&LockedPackageCatalog> = locked_packages
            .iter()
            .filter_map(LockedPackage::as_catalog_package_ref)
            .filter(|locked| locked.install_id == install_id)
            .collect();

        catalog_entries
            .iter()
            .filter(|locked| locked.system == current_system)
            .map(|locked| locked.rev_date)
            .max()
            .or_else(|| catalog_entries.iter().map(|locked| locked.rev_date).max())
    }
}

/// Manifest description written into the `default` environment on first creation.
/// Helps new users discover how to activate the environment from their shell RC files.
const DEFAULT_ENV_DESCRIPTION: &str =
    "This is your default environment. Activate it in your shell RC files to use it.";

async fn try_create_default_environment_interactive(
    flox: &mut Flox,
    e: EnvironmentSelectError,
    packages_arguments: &[String],
    packages_to_install: &[PackageToInstall],
) -> Result<ConcreteEnvironment> {
    let bail_message = formatdoc! {"
        {e}

        Create an environment with 'flox init' or install to an environment found elsewhere with 'flox install {} --dir <PATH>'",
        packages_arguments.join(" ")
    };
    if !Dialog::can_prompt() {
        bail!(bail_message);
    }

    let user_state_path = user_state_path(flox);
    let (lock, mut user_state) = lock_and_read_user_state_file(&user_state_path)?;

    // bail if user previously reacted to the onboarding dialog (positive or negative)
    if user_state.confirmed_create_default_env.is_some() {
        bail!(bail_message);
    }

    // prompt user to install to default env
    let should_install_to_default_env = {
        let msg = formatdoc! {"
            Packages must be installed into a Flox environment.
            A default environment on FloxHub will sync across all your machines.
        "};
        message::plain(msg);
        let package_list = package_list_for_prompt(packages_to_install)
            .context("must specify at least one package to install")?;
        let (choice_idx, _) = Dialog {
            message: &format!(
                "Would you like to pull or create your 'default' environment and install {package_list} to it?"
            ),
            help_message: None,
            typed: Select {
                options: vec!["Yes", "No"],
            },
        }
        .raw_prompt()?;

        choice_idx == 0
    };

    if !should_install_to_default_env {
        // record that user denied to install to (new) default env
        user_state.confirmed_create_default_env = Some(false);
        write_user_state_file(&user_state, &user_state_path, lock)
            .context("failed to save default environment choice")?;
        let msg = format!(
            "Create an environment with 'flox init' or install to an environment found elsewhere with 'flox install {} --dir <PATH>'",
            packages_arguments.join(" ")
        );
        message::plain(msg);
        return Err(Exit(1).into());
    }

    // Creates a default environment for the user, skipping checks for init
    // customizations and skipping the normal `init` output.
    let env = {
        // ensure user is logged in
        let handle = ensure_auth(flox).await?;
        let owner = handle
            .parse()
            .context("Auth handle refers to invalid user")?;
        let name = DEFAULT_NAME
            .parse()
            .expect("'default' is a known accepted name");

        let pointer = ManagedPointer::new(owner, name, &flox.floxhub);

        match RemoteEnvironment::new(flox, pointer, None) {
            Ok(existing_env) => {
                debug!("environment already exists -- will not init again");
                ConcreteEnvironment::Remote(existing_env)
            },
            Err(RemoteEnvironmentError::OpenManagedEnvironment(
                ManagedEnvironmentError::UpstreamNotFound { env_ref, .. },
            )) => {
                let env = ConcreteEnvironment::Remote(
                    RemoteEnvironment::init_floxhub_environment(
                        flox,
                        env_ref.clone(),
                        false,
                        Some(DEFAULT_ENV_DESCRIPTION.to_string()),
                    )
                    .with_context(|| {
                        format!("Failed to initialize FloxHub environment '{env_ref}'")
                    })?,
                );
                if let Err(err) = EventsHub::global().record_event(EventKind::CliEnvironmentCreate(
                    CliEnvironmentPayload::new(env_detail_from_concrete(flox, &env)),
                )) {
                    debug!(error = %err, "Failed to record v2 event");
                }
                env
            },
            Err(e) => Err(e)?,
        }
    };

    // record that we created default env
    // Note: we record this _after_ attempting to create the default env,
    // to allow a future attempt if the creation failed.
    user_state.confirmed_create_default_env = Some(should_install_to_default_env);
    write_user_state_file(&user_state, &user_state_path, lock)
        .context("failed to save default environment choice")?;

    prompt_to_modify_rc_file()?;

    Ok(env)
}
/// Returns a formatted string representing a possibly truncated list of
/// packages to install.
fn package_list_for_prompt(packages: &[PackageToInstall]) -> Option<String> {
    match packages {
        [] => None,
        [p] => Some(format!("'{}'", p.id())),
        [first, second] => Some(format!("'{}, {}'", first.id(), second.id())),
        [first, second, ..] => Some(format!("'{}, {}, ...'", first.id(), second.id())),
    }
}

fn prompt_to_modify_rc_file() -> Result<bool, anyhow::Error> {
    let shell = detect_shell_for_in_place()?;
    let shell_cmd = match shell {
        // TODO: should we use source <(flox activate --default) for bash?
        // There are unicode quoting issues with the current form
        // We can't use <() for zsh because it blocks input which can make it
        // impossible to Ctrl-C
        ShellWithPath::Bash(_) | ShellWithPath::Zsh(_) => {
            r#"eval "$(flox activate --default -m run)""#.to_string()
        },
        ShellWithPath::Tcsh(_) => r#"eval "`flox activate --default -m run`""#.to_string(),
        ShellWithPath::Fish(_) => "flox activate --default -m run | source".to_string(),
    };
    let rc_file_names = match shell {
        ShellWithPath::Bash(_) => vec![".bashrc", ".profile"],
        ShellWithPath::Zsh(_) => vec![".zshrc", ".zprofile"],
        ShellWithPath::Tcsh(_) => vec![".tcshrc"],
        ShellWithPath::Fish(_) => vec!["config.fish"],
    };
    let joined = rc_file_names.join(" and ");
    let msg = |files: &[&str]| {
        let file_or_files = if files.len() > 1 { "files" } else { "file" };
        formatdoc! {"
            The 'default' environment can be activated automatically for every new shell
            by adding one line to your {joined} {file_or_files}:
            {shell_cmd}
        "}
    };

    message::plain(msg(&rc_file_names));
    let prompt = format!("Would you like Flox to add this configuration to {joined} now?");
    let (choice_idx, _) = Dialog {
        message: &prompt,
        help_message: None,
        typed: Select {
            options: vec!["Yes", "No"],
        },
    }
    .raw_prompt()?;
    let should_modify_rc_file = choice_idx == 0;

    let read_more_msg = formatdoc! {"
        -> Read more about the 'default' environment at:
           https://flox.dev/docs/tutorials/default-environment/"};
    let restart_msg = formatdoc! {"
        The 'default' environment will be activated for every new shell.
        -> Restart your shell to continue using the default environment."};
    if !should_modify_rc_file {
        message::plain(&read_more_msg);
        return Ok(false);
    }
    for rc_file_name in rc_file_names.iter() {
        let rc_file_path = locate_rc_file(&shell, rc_file_name)?;
        ensure_rc_file_exists(&rc_file_path)?;
        add_activation_to_rc_file(&rc_file_path, &shell_cmd)?;
        message::updated(format!("Configuration added to your {rc_file_name} file."));
    }
    message::plain(&restart_msg);
    message::plain(&read_more_msg);
    message::plain(""); // need a blank line before package installation result
    Ok(true)
}

fn locate_rc_file(shell: &ShellWithPath, name: impl AsRef<str>) -> Result<PathBuf, anyhow::Error> {
    use ShellWithPath::*;
    let home = dirs::home_dir().context("failed to locate home directory")?;
    let rc_file = match shell {
        Bash(_) => home.join(name.as_ref()),
        Zsh(_) => home.join(name.as_ref()),
        Tcsh(_) => home.join(name.as_ref()),
        // Note, this `.config` is _not_ what you get from `dirs::config_dir`,
        // which points at `Application Support`
        Fish(_) => home.join(".config/fish").join(name.as_ref()),
    };
    Ok(rc_file)
}

fn ensure_rc_file_exists(path: impl AsRef<Path>) -> Result<(), anyhow::Error> {
    let path = path.as_ref();
    if !path.exists() {
        std::fs::create_dir_all(path.parent().context("RC file had no parent")?)
            .context("failed to create parent directory for RC file")?;
        std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(path)
            .context("failed to create empty RC file")?;
    }
    Ok(())
}

fn add_activation_to_rc_file(
    path: impl AsRef<Path>,
    cmd: impl AsRef<str>,
) -> Result<(), anyhow::Error> {
    let backup = path.as_ref().with_extension(".pre_flox");
    if backup.exists() {
        std::fs::remove_file(&backup).context("failed to remove old backup of RC file")?;
    }
    std::fs::copy(&path, backup).context("failed to make backup of RC file")?;
    let mut file = std::fs::OpenOptions::new()
        .append(true)
        .open(&path)
        .context("failed to open RC file")?;
    file.write(format!("{}\n", cmd.as_ref()).as_bytes())
        .context("failed to write to RC file")?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use chrono::{TimeDelta, TimeZone as _, Utc};
    use flox_manifest::lockfile::test_helpers::fake_catalog_package_lock;
    use flox_manifest::lockfile::{LockedPackage, LockedPackageCatalog, Lockfile};
    use flox_manifest::parsed::latest::SelectedOutputs;
    use flox_manifest::raw::{
        CatalogPackage,
        PackageModification,
        PackageToInstall,
        PackageToModify,
        RawSelectedOutputs,
    };
    use flox_rust_sdk::flox::test_helpers::flox_instance;
    use flox_rust_sdk::models::environment::path_environment::test_helpers::{
        new_named_path_environment_from_env_files,
        new_path_environment_in,
    };
    use flox_rust_sdk::models::environment::{Environment, diff_lockfiles_for_system};
    use flox_rust_sdk::providers::catalog::SystemEnum;
    use flox_rust_sdk::providers::catalog::test_helpers::catalog_replay_client;
    use flox_rust_sdk::utils::logging::test_helpers::test_subscriber_message_only;
    use flox_test_utils::{GENERATED_DATA, MANUALLY_GENERATED};
    use indoc::formatdoc;
    use tracing::instrument::WithSubscriber;

    use super::{add_activation_to_rc_file, ensure_rc_file_exists};
    use crate::commands::EnvironmentSelect;
    use crate::commands::install::{Install, package_list_for_prompt};
    use crate::utils::message;

    const ENV: &str = "'env'";
    const SYSTEM: &str = "aarch64-darwin";

    /// A locked package on [SYSTEM]; `derivation` stands in for the build.
    fn locked(install_id: &str, version: &str, derivation: &str) -> LockedPackage {
        locked_at(install_id, version, derivation, (2021, 8, 31))
    }

    fn locked_at(
        install_id: &str,
        version: &str,
        derivation: &str,
        (y, m, d): (i32, u32, u32),
    ) -> LockedPackage {
        let (_, _, mut pkg) = fake_catalog_package_lock(install_id, None);
        pkg.install_id = install_id.to_string();
        pkg.version = version.to_string();
        pkg.derivation = derivation.to_string();
        pkg.system = SYSTEM.to_string();
        pkg.rev_date = Utc.with_ymd_and_hms(y, m, d, 12, 0, 0).unwrap();
        pkg.into()
    }

    fn lockfile(packages: Vec<LockedPackage>) -> Lockfile {
        Lockfile {
            packages,
            ..Lockfile::default()
        }
    }

    /// What `flox install` prints about previously locked packages that changed.
    fn changed_packages_output(old: Option<&Lockfile>, new: &Lockfile) -> String {
        let (subscriber, writer) = test_subscriber_message_only();
        tracing::subscriber::with_default(subscriber, || {
            message::packages_changed_by_install(&diff_lockfiles_for_system(old, new, SYSTEM), ENV);
        });
        writer.to_string()
    }

    #[test]
    fn nothing_printed_when_only_the_new_package_was_added() {
        let old = lockfile(vec![locked("dotnet-sdk", "6.0.422", "dotnet-a")]);
        let new = lockfile(vec![
            locked("dotnet-sdk", "6.0.422", "dotnet-a"),
            locked("nodejs", "16.15.0", "nodejs-a"),
        ]);
        assert_eq!(changed_packages_output(Some(&old), &new), "");
    }

    #[test]
    fn nothing_printed_when_there_was_no_lockfile() {
        let new = lockfile(vec![locked("nodejs", "16.15.0", "nodejs-a")]);
        assert_eq!(changed_packages_output(None, &new), "");
    }

    #[test]
    fn package_moved_to_older_revision_is_listed_and_marked() {
        let old = lockfile(vec![locked_at(
            "dotnet-sdk",
            "6.0.422",
            "dotnet-a",
            (2025, 3, 1),
        )]);
        let new = lockfile(vec![
            locked_at("dotnet-sdk", "6.0.202", "dotnet-b", (2024, 11, 2)),
            locked("nodejs", "16.15.0", "nodejs-a"),
        ]);
        assert_eq!(changed_packages_output(Some(&old), &new), formatdoc! {"
                ℹ Other packages in environment 'env' changed:
                - dotnet-sdk: 6.0.422 -> 6.0.202 (older rev, 2025-03-01 -> 2024-11-02)
            "});
    }

    #[test]
    fn upgrade_of_another_package_is_listed_without_a_mark() {
        let old = lockfile(vec![locked_at(
            "dotnet-sdk",
            "6.0.202",
            "dotnet-a",
            (2024, 11, 2),
        )]);
        let new = lockfile(vec![
            locked_at("dotnet-sdk", "6.0.422", "dotnet-b", (2025, 3, 1)),
            locked("nodejs", "16.15.0", "nodejs-a"),
        ]);
        assert_eq!(changed_packages_output(Some(&old), &new), formatdoc! {"
                ℹ Other packages in environment 'env' changed:
                - dotnet-sdk: 6.0.202 -> 6.0.422
            "});
    }

    /// Several packages installed together are left out of the list, while a
    /// package that only rebuilt, or whose version has no numeric order, is
    /// listed without a mark.
    #[test]
    fn several_installed_packages_are_excluded_and_other_changes_listed() {
        let old = lockfile(vec![
            locked("curl", "8.9.0", "curl-a"),
            locked("gocode", "unstable-2020-04-06", "gocode-a"),
            locked("jq", "1.7.1", "jq-a"),
            locked("untouched", "1.0", "untouched-a"),
        ]);
        let new = lockfile(vec![
            locked("curl", "8.10.1", "curl-b"),
            locked("gocode", "unstable-2019-01-01", "gocode-b"),
            locked("jq", "1.7.1", "jq-b"),
            locked("untouched", "1.0", "untouched-a"),
            locked("nodejs", "16.15.0", "nodejs-a"),
            locked("python3", "3.12.1", "python3-a"),
        ]);
        assert_eq!(changed_packages_output(Some(&old), &new), formatdoc! {"
                ℹ Other packages in environment 'env' changed:
                - curl: 8.9.0 -> 8.10.1
                - gocode: unstable-2020-04-06 -> unstable-2019-01-01
                - jq: 1.7.1 (rebuild)
            "});
    }

    #[test]
    fn changes_on_other_systems_are_not_listed() {
        let on_other_system = |version: &str, derivation: &str| {
            let mut pkg = locked("dotnet-sdk", version, derivation);
            if let LockedPackage::Catalog(pkg) = &mut pkg {
                pkg.system = "x86_64-linux".to_string();
            }
            pkg
        };
        let old = lockfile(vec![
            locked("dotnet-sdk", "6.0.422", "dotnet-a"),
            on_other_system("6.0.422", "dotnet-a"),
        ]);
        let new = lockfile(vec![
            locked("dotnet-sdk", "6.0.422", "dotnet-a"),
            on_other_system("6.0.202", "dotnet-b"),
        ]);
        assert_eq!(changed_packages_output(Some(&old), &new), "");
    }

    /// [Install::generate_warnings] shouldn't warn for packages not in packages_to_install
    #[test]
    fn generate_warnings_empty() {
        let locked_packages = vec![];
        let packages_to_install = vec![];
        assert_eq!(
            Install::generate_unfree_and_broken_warnings(&locked_packages, &packages_to_install),
            Vec::<String>::new()
        );
    }

    /// [Install::generate_warnings] should warn for an unfree package
    #[test]
    fn generate_warnings_unfree() {
        let (foo_iid, _, mut foo_locked) = fake_catalog_package_lock("foo", None);
        foo_locked.unfree = Some(true);
        let locked_packages = vec![foo_locked.into()];
        let packages_to_install = vec![CatalogPackage {
            id: foo_iid.clone(),
            pkg_path: "foo".to_string(),
            version: None,
            systems: None,
            outputs: None,
        }];
        assert_eq!(
            Install::generate_unfree_and_broken_warnings(
                &locked_packages,
                packages_to_install.as_slice()
            ),
            vec![format!(
                "The package '{foo_iid}' has an unfree license, please verify the licensing terms of use"
            )]
        );
    }

    /// [Install::generate_warnings] should only warn for an unfree package once
    /// even if it's installed on multiple systems
    #[test]
    fn generate_warnings_unfree_multi_system() {
        let (foo_iid, _, mut foo_locked) = fake_catalog_package_lock("foo", None);
        foo_locked.unfree = Some(true);

        // TODO: fake_package shouldn't hardcode system?
        let foo_locked_second_system = LockedPackageCatalog {
            system: SystemEnum::Aarch64Linux.to_string(),
            ..foo_locked.clone()
        };

        let locked_packages = vec![foo_locked.into(), foo_locked_second_system.into()];
        let packages_to_install = vec![CatalogPackage {
            id: foo_iid.clone(),
            pkg_path: "foo".to_string(),
            version: None,
            systems: None,
            outputs: None,
        }];
        assert_eq!(
            Install::generate_unfree_and_broken_warnings(
                &locked_packages,
                packages_to_install.as_slice()
            ),
            vec![format!(
                "The package '{foo_iid}' has an unfree license, please verify the licensing terms of use"
            )]
        );
    }

    /// [Install::generate_warnings] should warn for a broken package
    #[test]
    fn generate_warnings_broken() {
        let (foo_iid, _, mut foo_locked) = fake_catalog_package_lock("foo", None);
        foo_locked.broken = Some(true);
        let locked_packages = vec![foo_locked.into()];
        let packages_to_install = vec![CatalogPackage {
            id: foo_iid.clone(),
            pkg_path: "foo".to_string(),
            version: None,
            systems: None,
            outputs: None,
        }];
        assert_eq!(
            Install::generate_unfree_and_broken_warnings(
                &locked_packages,
                packages_to_install.as_slice()
            ),
            vec![format!(
                "The package '{foo_iid}' is marked as broken, it may not behave as expected during runtime."
            )]
        );
    }

    /// [Install::generate_warnings] should only warn for a broken package once
    /// even if it's installed on multiple systems
    #[test]
    fn generate_warnings_broken_multi_system() {
        let (foo_iid, _, mut foo_locked) = fake_catalog_package_lock("foo", None);
        foo_locked.broken = Some(true);

        // TODO: fake_package shouldn't hardcode system?
        let foo_locked_second_system = LockedPackageCatalog {
            system: SystemEnum::Aarch64Linux.to_string(),
            ..foo_locked.clone()
        };

        let locked_packages = vec![foo_locked.into(), foo_locked_second_system.into()];
        let packages_to_install = vec![CatalogPackage {
            id: foo_iid.clone(),
            pkg_path: "foo".to_string(),
            version: None,
            systems: None,
            outputs: None,
        }];
        assert_eq!(
            Install::generate_unfree_and_broken_warnings(
                &locked_packages,
                packages_to_install.as_slice()
            ),
            vec![format!(
                "The package '{foo_iid}' is marked as broken, it may not behave as expected during runtime."
            )]
        );
    }

    #[test]
    fn package_list_for_prompt_is_formatted_correctly() {
        let packages = vec![
            PackageToInstall::parse(&"dummy-system".to_string(), "hello").unwrap(),
            PackageToInstall::parse(&"dummy-system".to_string(), "ripgrep").unwrap(),
            PackageToInstall::parse(&"dummy-system".to_string(), "bpftrace").unwrap(),
        ];
        assert_eq!(
            format!("'hello'"),
            package_list_for_prompt(&packages[0..1]).unwrap()
        );
        assert_eq!(
            format!("'hello, ripgrep'"),
            package_list_for_prompt(&packages[0..2]).unwrap()
        );
        assert_eq!(
            format!("'hello, ripgrep, ...'"),
            package_list_for_prompt(&packages).unwrap()
        );
    }

    #[test]
    fn creates_rc_file_if_parent_doesnt_exist() {
        let tmpdir = tempfile::tempdir().unwrap();
        let parent = tmpdir.path().join("foo");
        let rc_file_path = parent.join(".bashrc");
        ensure_rc_file_exists(&rc_file_path).unwrap();
        assert!(rc_file_path.exists());
    }

    #[test]
    fn creates_rc_file_if_doesnt_exist() {
        let tmpdir = tempfile::tempdir().unwrap();
        let rc_file_path = tmpdir.path().join(".bashrc");
        ensure_rc_file_exists(&rc_file_path).unwrap();
        assert!(rc_file_path.exists());
    }

    #[test]
    fn creates_rc_file_backup() {
        let tmpdir = tempfile::tempdir().unwrap();
        let rc_file_path = tmpdir.path().join(".bashrc");
        ensure_rc_file_exists(&rc_file_path).unwrap();
        let backup = rc_file_path.with_extension(".pre_flox");
        add_activation_to_rc_file(&rc_file_path, "be activated").unwrap();
        assert!(backup.exists());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn warns_about_incomplete_system_availability() {
        let (mut flox, tempdir) = flox_instance();
        let (subscriber, writer) = test_subscriber_message_only();

        let is_linux = flox.system.ends_with("linux");
        let response_path = if is_linux {
            GENERATED_DATA.join("resolve/darwin_ps_all.yaml")
        } else {
            GENERATED_DATA.join("resolve/bpftrace.yaml")
        };
        let pkg_path = if is_linux { "darwin.ps" } else { "bpftrace" };
        let install_id = if is_linux { "ps" } else { "bpftrace" };
        let installed_systems = if is_linux {
            "aarch64-darwin"
        } else {
            "aarch64-linux, x86_64-linux"
        };
        flox.floxhub_client = catalog_replay_client(response_path).await;

        let _env = new_path_environment_in(&flox, "version = 1", tempdir.path());
        let install_cmd = Install {
            environment: EnvironmentSelect::Dir(tempdir.path().to_path_buf()),
            id: vec![],
            packages: vec![pkg_path.to_string()],
        };
        install_cmd
            .handle(flox)
            .with_subscriber(subscriber)
            .await
            .expect("installation failed");
        let expected = formatdoc! {"
             ! '{install_id}' installed only for the following systems: {installed_systems}
        "};
        assert_eq!(writer.to_string(), expected);
    }

    /// Re-locking an environment locked by a Flox version with a different
    /// implicit default systems set warns about the change.
    #[tokio::test(flavor = "multi_thread")]
    async fn warns_when_default_systems_changed_on_relock() {
        let (mut flox, _tempdir) = flox_instance();
        // The relock leaves nothing locked for an x86_64-darwin host, so the
        // build that completes the install fails there.
        if flox.system == "x86_64-darwin" {
            return;
        }
        let (subscriber, writer) = test_subscriber_message_only();

        // The fixture was locked with the old 4-system implicit default set
        // and has no `options.systems`.
        let environment = new_named_path_environment_from_env_files(
            &flox,
            MANUALLY_GENERATED.join("hello_before_three_system_relock"),
            "name",
        );
        flox.floxhub_client = catalog_replay_client(
            GENERATED_DATA.join("resolve/curl_three_systems_after_hello.yaml"),
        )
        .await;

        Install {
            environment: EnvironmentSelect::Dir(environment.parent_path().unwrap()),
            id: vec![],
            packages: vec!["curl".to_string()],
        }
        .handle(flox)
        .with_subscriber(subscriber)
        .await
        .expect("installation failed");

        assert_eq!(writer.to_string(), formatdoc! {"
            ✔ 'curl' installed to environment 'name'
            ℹ 'curl' has additional outputs, use 'flox list -a' to see more
            ! packages have been removed from lockfile for 'x86_64-darwin'
            Flox no longer supports 'x86_64-darwin'
        "});
    }

    /// Installing `fd@8.3.1` next to `hello` forces their group onto an older
    /// catalog revision, so `hello` is moved backwards.
    #[tokio::test(flavor = "multi_thread")]
    async fn lists_other_package_moved_to_older_revision() {
        let (mut flox, _tempdir) = flox_instance();
        // The recordings were made without x86_64-darwin, which is no longer
        // an implicit default system.
        if flox.system == "x86_64-darwin" {
            return;
        }
        let (subscriber, writer) = test_subscriber_message_only();

        let environment = new_named_path_environment_from_env_files(
            &flox,
            MANUALLY_GENERATED.join("hello_before_three_system_relock"),
            "name",
        );
        flox.floxhub_client =
            catalog_replay_client(GENERATED_DATA.join("resolve/fd_8_3_1_after_hello.yaml")).await;

        Install {
            environment: EnvironmentSelect::Dir(environment.parent_path().unwrap()),
            id: vec![],
            packages: vec!["fd@8.3.1".to_string()],
        }
        .handle(flox)
        .with_subscriber(subscriber)
        .await
        .expect("installation failed");

        assert_eq!(writer.to_string(), formatdoc! {"
            ✔ 'fd' installed to environment 'name'
            ! packages have been removed from lockfile for 'x86_64-darwin'
            Flox no longer supports 'x86_64-darwin'
            ℹ Other packages in environment 'name' changed:
            - hello: 2.12.3 -> 2.10 (older rev, 2026-07-05 -> 2022-01-25)
        "});
    }

    /// `bash` has more outputs available than its default set, so installing it
    /// should produce an informational message about additional outputs.
    #[tokio::test]
    async fn additional_outputs_message_shown_when_defaults_are_subset() {
        let lockfile_contents =
            std::fs::read_to_string(GENERATED_DATA.join("envs/bash/manifest.lock")).unwrap();
        let lockfile: flox_manifest::lockfile::Lockfile = lockfile_contents.parse().unwrap();
        // Pick the first system present in the lockfile for the check.
        let system = lockfile.packages[0].system().to_string();

        let pkgs = [PackageToInstall::Catalog(CatalogPackage {
            id: "bash".to_string(),
            pkg_path: "bashNonInteractive".to_string(),
            version: None,
            systems: None,
            outputs: None,
        })];
        let (subscriber, writer) = test_subscriber_message_only();
        async {
            message::packages_with_additional_outputs(&pkgs, &lockfile, &system);
        }
        .with_subscriber(subscriber)
        .await;

        let output = writer.to_string();
        assert!(
            output.contains("additional outputs"),
            "expected additional outputs message for bash, got: {output:?}"
        );
    }

    /// `hello` only has the `out` output, and its default set is also `out`,
    /// so no additional outputs message should be shown.
    #[tokio::test]
    async fn no_additional_outputs_message_when_defaults_equal_all() {
        let lockfile_contents =
            std::fs::read_to_string(GENERATED_DATA.join("envs/hello/manifest.lock")).unwrap();
        let lockfile: flox_manifest::lockfile::Lockfile = lockfile_contents.parse().unwrap();
        let system = lockfile.packages[0].system().to_string();

        let pkgs = [PackageToInstall::Catalog(CatalogPackage {
            id: "hello".to_string(),
            pkg_path: "hello".to_string(),
            version: None,
            systems: None,
            outputs: None,
        })];
        let (subscriber, writer) = test_subscriber_message_only();
        async {
            message::packages_with_additional_outputs(&pkgs, &lockfile, &system);
        }
        .with_subscriber(subscriber)
        .await;

        let output = writer.to_string();
        assert!(
            output.is_empty(),
            "expected no message for hello, got: {output:?}"
        );
    }

    /// `hello` only has the `out` output, and its default set is also `out`,
    /// so no additional outputs message should be shown.
    #[tokio::test]
    async fn no_additional_outputs_message_when_outputs_to_install_is_none() {
        let lockfile_contents =
            std::fs::read_to_string(GENERATED_DATA.join("envs/hello/manifest.lock")).unwrap();
        let mut lockfile: Lockfile = lockfile_contents.parse().unwrap();
        let system = lockfile.packages[0].system().to_string();
        lockfile
            .packages
            .iter_mut()
            .for_each(|locked_pkg| match locked_pkg {
                LockedPackage::Catalog(inner) => inner.outputs_to_install = None,
                LockedPackage::Flake(inner) => inner.locked_installable.outputs_to_install = None,
                LockedPackage::StorePath(_) => {},
            });

        let pkgs = [PackageToInstall::Catalog(CatalogPackage {
            id: "hello".to_string(),
            pkg_path: "hello".to_string(),
            version: None,
            systems: None,
            outputs: None,
        })];
        let (subscriber, writer) = test_subscriber_message_only();
        async {
            message::packages_with_additional_outputs(&pkgs, &lockfile, &system);
        }
        .with_subscriber(subscriber)
        .await;

        let output = writer.to_string();
        assert!(
            output.is_empty(),
            "expected no message for hello, got: {output:?}"
        );
    }

    /// When a package was installed with `^..` (all outputs), no additional-outputs
    /// hint should be shown — the user already opted in to everything.
    #[tokio::test]
    async fn no_additional_outputs_message_when_user_requested_all() {
        // bash has additional outputs (default is a subset of all), so it normally
        // triggers the hint. Use it to verify the All-outputs suppression path.
        let lockfile_contents =
            std::fs::read_to_string(GENERATED_DATA.join("envs/bash/manifest.lock")).unwrap();
        let lockfile: flox_manifest::lockfile::Lockfile = lockfile_contents.parse().unwrap();
        let system = lockfile.packages[0].system().to_string();

        // Package requested with outputs = All (^..)
        let pkgs = [PackageToInstall::Catalog(CatalogPackage {
            id: "bash".to_string(),
            pkg_path: "bashNonInteractive".to_string(),
            version: None,
            systems: None,
            outputs: Some(RawSelectedOutputs::All),
        })];
        let (subscriber, writer) = test_subscriber_message_only();
        async {
            message::packages_with_additional_outputs(&pkgs, &lockfile, &system);
        }
        .with_subscriber(subscriber)
        .await;

        let output = writer.to_string();
        assert!(
            output.is_empty(),
            "expected no additional-outputs message when user requested all outputs, got: {output:?}"
        );
    }

    /// When a package was installed with an explicit output selection
    /// (`^out,man`), no additional-outputs hint should be shown — the user
    /// already knows what they are and aren't selecting.
    #[tokio::test]
    async fn no_additional_outputs_message_when_user_requested_specific() {
        // bash has additional outputs (default is a subset of all), so it normally
        // triggers the hint. Use it to verify the explicit-selection suppression path.
        let lockfile_contents =
            std::fs::read_to_string(GENERATED_DATA.join("envs/bash/manifest.lock")).unwrap();
        let lockfile: flox_manifest::lockfile::Lockfile = lockfile_contents.parse().unwrap();
        let system = lockfile.packages[0].system().to_string();

        // Package requested with an explicit output selection (^out)
        let pkgs = [PackageToInstall::Catalog(CatalogPackage {
            id: "bash".to_string(),
            pkg_path: "bashNonInteractive".to_string(),
            version: None,
            systems: None,
            outputs: Some(RawSelectedOutputs::Specific(vec!["out".to_string()])),
        })];
        let (subscriber, writer) = test_subscriber_message_only();
        async {
            message::packages_with_additional_outputs(&pkgs, &lockfile, &system);
        }
        .with_subscriber(subscriber)
        .await;

        let output = writer.to_string();
        assert!(
            output.is_empty(),
            "expected no additional-outputs message when user selected outputs explicitly, got: {output:?}"
        );
    }

    fn add_catalog_modification(
        install_id: &str,
        pkg_path: &str,
        version: Option<&str>,
    ) -> PackageToModify {
        PackageToModify {
            install_id: install_id.to_string(),
            modification: PackageModification::Add(PackageToInstall::Catalog(CatalogPackage {
                id: install_id.to_string(),
                pkg_path: pkg_path.to_string(),
                version: version.map(str::to_string),
                systems: None,
                outputs: None,
            })),
        }
    }

    #[test]
    fn old_rev_date_warns_for_unpinned_newly_installed_package() {
        let now = Utc.with_ymd_and_hms(2026, 12, 28, 12, 0, 0).unwrap();
        let locked_packages = vec![locked_at("pip", "24.0", "pip-a", (2025, 12, 27))];
        let modifications = vec![add_catalog_modification(
            "pip",
            "python311Packages.pip",
            None,
        )];

        assert_eq!(
            Install::check_old_rev_dates(&locked_packages, &modifications, SYSTEM, now),
            vec![formatdoc! {"
                To meet requirements, 'pip' was installed from 2025-12-27.
                Run 'flox show python311Packages.pip' to see available versions.
                Set a separate 'pkg-group' with 'flox edit' if another package holds it back."
            }]
        );
    }

    #[test]
    fn old_rev_date_does_not_warn_when_within_one_year() {
        let now = Utc.with_ymd_and_hms(2026, 12, 28, 12, 0, 0).unwrap();
        // Exactly 365 days old is not over a year old, and 180 days old is recent.
        let locked_packages = vec![
            locked_at("exact", "1.0", "exact-a", (2025, 12, 28)),
            locked_at("recent", "2.0", "recent-a", (2026, 7, 1)),
        ];
        let modifications = vec![
            add_catalog_modification("exact", "exact", None),
            add_catalog_modification("recent", "recent", None),
        ];

        assert_eq!(
            Install::check_old_rev_dates(&locked_packages, &modifications, SYSTEM, now),
            Vec::<String>::new()
        );
    }

    #[test]
    fn old_rev_date_skips_pinned_version_package() {
        let now = Utc.with_ymd_and_hms(2026, 12, 28, 12, 0, 0).unwrap();
        let locked_packages = vec![
            locked_at("fd", "8.3.1", "fd-a", (2022, 1, 25)),
            locked_at("ruby", "2.7.5", "ruby-a", (2022, 1, 25)),
        ];
        let modifications = vec![
            add_catalog_modification("fd", "fd", Some("8.3.1")),
            add_catalog_modification("ruby", "ruby", None),
        ];

        assert_eq!(
            Install::check_old_rev_dates(&locked_packages, &modifications, SYSTEM, now),
            vec![formatdoc! {"
                To meet requirements, 'ruby' was installed from 2022-01-25.
                Run 'flox show ruby' to see available versions.
                Set a separate 'pkg-group' with 'flox edit' if another package holds it back."
            }]
        );
    }

    #[test]
    fn old_rev_date_skips_untouched_output_updated_and_non_catalog_packages() {
        let now = Utc.with_ymd_and_hms(2026, 12, 28, 12, 0, 0).unwrap();
        let locked_packages = vec![
            locked_at("untouched", "1.0", "untouched-a", (2022, 1, 25)),
            locked_at("bash", "5.2", "bash-a", (2022, 1, 25)),
        ];
        let modifications = vec![
            PackageToModify {
                install_id: "bash".to_string(),
                modification: PackageModification::UpdateOutputs(SelectedOutputs::Specific(vec![
                    "out".to_string(),
                    "man".to_string(),
                ])),
            },
            PackageToModify {
                install_id: "hello".to_string(),
                modification: PackageModification::Add(
                    PackageToInstall::parse(&SYSTEM.to_string(), "github:nixos/nixpkgs#hello")
                        .unwrap(),
                ),
            },
            PackageToModify {
                install_id: "local".to_string(),
                modification: PackageModification::Add(
                    PackageToInstall::parse(
                        &SYSTEM.to_string(),
                        "/nix/store/00000000000000000000000000000000-local",
                    )
                    .unwrap(),
                ),
            },
        ];

        assert_eq!(
            Install::check_old_rev_dates(&locked_packages, &modifications, SYSTEM, now),
            Vec::<String>::new()
        );
    }

    #[test]
    fn old_rev_date_multi_system_warns_once_and_handles_system_subsets() {
        let now = Utc.with_ymd_and_hms(2026, 12, 28, 12, 0, 0).unwrap();
        let on_system = |install_id: &str, system: &str, date: (i32, u32, u32)| {
            let mut pkg = locked_at(install_id, "1.0", "drv", date);
            if let LockedPackage::Catalog(catalog) = &mut pkg {
                catalog.system = system.to_string();
            }
            pkg
        };
        let locked_packages = vec![
            // Same old rev_date on multiple systems -> warn once.
            on_system("ruby", "aarch64-darwin", (2024, 1, 15)),
            on_system("ruby", "x86_64-linux", (2024, 1, 15)),
            // Only locked on Linux systems -> still warns when running on macOS.
            on_system("bpftrace", "aarch64-linux", (2024, 1, 15)),
            on_system("bpftrace", "x86_64-linux", (2024, 1, 15)),
            // Current system is recent even though another system has an older date -> no warning.
            on_system("mixed", "aarch64-darwin", (2026, 12, 1)),
            on_system("mixed", "x86_64-linux", (2024, 1, 15)),
        ];
        let modifications = vec![
            add_catalog_modification("ruby", "ruby", None),
            add_catalog_modification("bpftrace", "bpftrace", None),
            add_catalog_modification("mixed", "mixed", None),
        ];

        assert_eq!(
            Install::check_old_rev_dates(&locked_packages, &modifications, SYSTEM, now),
            vec![
                formatdoc! {"
                    To meet requirements, 'ruby' was installed from 2024-01-15.
                    Run 'flox show ruby' to see available versions.
                    Set a separate 'pkg-group' with 'flox edit' if another package holds it back."
                },
                formatdoc! {"
                    To meet requirements, 'bpftrace' was installed from 2024-01-15.
                    Run 'flox show bpftrace' to see available versions.
                    Set a separate 'pkg-group' with 'flox edit' if another package holds it back."
                },
            ]
        );
    }

    #[test]
    fn old_rev_date_warns_through_message_subscriber() {
        let now = Utc.with_ymd_and_hms(2026, 12, 28, 12, 0, 0).unwrap();
        let rev_date = now - TimeDelta::days(366);
        let mut pkg = locked("ruby", "2.7.5", "ruby-a");
        if let LockedPackage::Catalog(catalog) = &mut pkg {
            catalog.rev_date = rev_date;
        }
        let modifications = vec![add_catalog_modification("ruby", "ruby", None)];

        let (subscriber, writer) = test_subscriber_message_only();
        tracing::subscriber::with_default(subscriber, || {
            for warning in Install::check_old_rev_dates(&[pkg], &modifications, SYSTEM, now) {
                message::warning(warning);
            }
        });

        let expected_date = rev_date.format("%Y-%m-%d");
        assert_eq!(writer.to_string(), formatdoc! {"
            ! To meet requirements, 'ruby' was installed from {expected_date}.
            Run 'flox show ruby' to see available versions.
            Set a separate 'pkg-group' with 'flox edit' if another package holds it back.
        "});
    }
}
