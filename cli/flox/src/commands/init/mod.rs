use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::str::FromStr;

use anyhow::{Context, Result, anyhow, bail};
use bpaf::Bpaf;
use flox_core::activate::mode::ActivateMode;
use flox_core::data::environment_ref::{DEFAULT_NAME, EnvironmentName, RemoteEnvironmentRef};
use flox_events::{CliEnvironmentPayload, EventKind, EventsHub};
use flox_manifest::raw::{CatalogPackage, PackageToInstall};
use flox_rust_sdk::data::AttrPath;
use flox_rust_sdk::flox::Flox;
use flox_rust_sdk::models::environment::path_environment::{InitCustomization, PathEnvironment};
use flox_rust_sdk::models::environment::remote_environment::RemoteEnvironment;
use flox_rust_sdk::models::environment::{ConcreteEnvironment, Environment, PathPointer};
use flox_rust_sdk::providers::catalog::DEFAULT_SYSTEMS;
use flox_rust_sdk::providers::git::{GitCommandProvider, GitProvider};
use flox_rust_sdk::providers::manifest_init::ManifestInitializer;
use floxhub_client::{CatalogClientTrait, PackageDescriptor, PackageGroup, PackageResolutionInfo};
use indoc::{formatdoc, indoc};
use path_dedot::ParseDot;
use tracing::{debug, info_span, instrument};

use crate::commands::{SHELL_COMPLETION_DIR, ensure_auth, environment_description};
use crate::subcommand_metric;
use crate::utils::dialog::Dialog;
use crate::utils::events::env_detail_from_concrete;
use crate::utils::{local_environment_id, message};

mod go;
mod node;
mod python;
mod rust;

use go::Go;
use node::Node;
use python::Python;
use rust::Rust;

const AUTO_SETUP_HINT: &str = "Use '--auto-setup' to apply Flox recommendations in the future.";

/// The different types of init customizations
#[derive(Debug)]
#[allow(clippy::large_enum_variant)]
enum InitHookType {
    Go(Go),
    Node(Node),
    Python(Python),
    Rust(Rust),
}

impl InitHook for InitHookType {
    async fn prompt_user(&mut self, flox: &Flox, path: &Path) -> Result<bool> {
        match self {
            InitHookType::Go(hook) => hook.prompt_user(flox, path).await,
            InitHookType::Node(hook) => hook.prompt_user(flox, path).await,
            InitHookType::Python(hook) => hook.prompt_user(flox, path).await,
            InitHookType::Rust(hook) => hook.prompt_user(flox, path).await,
        }
    }

    fn get_init_customization(&self) -> InitCustomization {
        match self {
            InitHookType::Go(hook) => hook.get_init_customization(),
            InitHookType::Node(hook) => hook.get_init_customization(),
            InitHookType::Python(hook) => hook.get_init_customization(),
            InitHookType::Rust(hook) => hook.get_init_customization(),
        }
    }
}

#[derive(Bpaf, Clone)]
enum InitEnvironmentTypeSelect {
    Path {
        /// Directory to create the environment in (default: current directory)
        #[bpaf(long, short, argument("path"), complete_shell(SHELL_COMPLETION_DIR))]
        dir: Option<PathBuf>,

        /// Name of the environment
        ///
        /// "$(basename $PWD)" or "default" if in $HOME
        #[bpaf(long("name"), short('n'), argument("name"))]
        env_name: Option<String>,

        /// Apply Flox recommendations for the environment based on what languages
        /// are being used in the containing directory
        #[bpaf(long)]
        auto_setup: bool,

        /// Don't auto-detect language support for a project or
        /// make suggestions.
        #[bpaf(long)]
        no_auto_setup: bool,
    },
    FloxHub {
        /// A FloxHub environment
        #[bpaf(long("reference"), long("ref"), short('r'), argument("owner>/<name"))]
        environment_ref: RemoteEnvironmentRef,
    },
    /// Shorthand for `-r <current_user>/default`
    #[bpaf(long("default"), short('D'))]
    Default,
}

// Create an environment in the current directory
#[derive(Bpaf, Clone)]
pub struct Init {
    #[bpaf(external(init_environment_type_select))]
    type_select: InitEnvironmentTypeSelect,

    /// Set up the environment with the emptiest possible manifest.
    #[bpaf(short, long)]
    bare: bool,
}

impl Init {
    #[instrument(name = "init", skip_all)]
    pub async fn handle(self, flox: Flox) -> Result<()> {
        subcommand_metric!("init");

        match self.type_select {
            InitEnvironmentTypeSelect::Path {
                dir,
                env_name,
                auto_setup,
                no_auto_setup,
            } => {
                let dir = match dir {
                    Some(dir) => dir.clone(),
                    None => {
                        std::env::current_dir().context("Couldn't determine current directory")?
                    },
                };

                let Some(home_dir) = dirs::home_dir() else {
                    bail!("Couldn't determine home directory");
                };

                let default_environment = canonical_or_raw(&dir) == canonical_or_raw(&home_dir);

                let env_name = if let Some(ref name) = env_name {
                    EnvironmentName::from_str(name)?
                } else if default_environment {
                    EnvironmentName::from_str(DEFAULT_NAME)?
                } else {
                    let name = dir
                        .parse_dot()?
                        .file_name()
                        .map(|n| n.to_string_lossy().to_string())
                        .context("Can't init in root")?;
                    EnvironmentName::from_str(&slug::slugify(name))?
                };

                let do_auto_setup = AutoSetupBehavior::from_arguments(
                    auto_setup,
                    no_auto_setup,
                    default_environment,
                    self.bare,
                );

                init_local_environment(&flox, &dir, &env_name, self.bare, do_auto_setup).await?;
            },
            InitEnvironmentTypeSelect::FloxHub { environment_ref } => {
                let mut flox = flox;
                ensure_auth(&mut flox).await?;
                init_floxhub_environment_decorated(&flox, environment_ref, self.bare)?;
            },
            InitEnvironmentTypeSelect::Default => {
                let mut flox = flox;
                let user_handle = ensure_auth(&mut flox).await?;
                let env_ref = RemoteEnvironmentRef::new(user_handle, DEFAULT_NAME)
                    .context("Failed to construct default environment reference")?;
                init_floxhub_environment_decorated(&flox, env_ref, self.bare)?;
            },
        }
        Ok(())
    }
}

/// Canonicalize a path for comparison, falling back to the raw path when
/// canonicalization fails (e.g. the path does not exist).
///
/// The working directory and `$HOME` disagree on symlinks: `current_dir`
/// returns the kernel's resolved path while `$HOME` is taken verbatim, so a
/// raw equality misses the home directory whenever any component is a
/// symlink (e.g. macOS's `/tmp` -> `/private/tmp`, or a symlinked home).
fn canonical_or_raw(path: &Path) -> PathBuf {
    path.canonicalize().unwrap_or_else(|_| path.to_path_buf())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AutoSetupBehavior {
    Skip,
    RunAndPrompt,
    RunAndForce,
}

impl AutoSetupBehavior {
    /// Derive the setup behavior from the three overlapping flags
    /// and runtime working dir.
    ///
    /// By default we run setup hooks and prompt users for confirmation.
    /// With `--auto-setup` we always run hooks and apply them without further input.
    /// Unless `--auto-setup` is present, providing `--no-auto-setup`, or `--bare`,
    /// or operating in the home directory/creating a local default environment,
    /// will skip running init hooks.
    fn from_arguments(
        auto_setup: bool,
        no_auto_setup: bool,
        is_default_environment: bool,
        is_bare: bool,
    ) -> Self {
        if auto_setup {
            return AutoSetupBehavior::RunAndForce;
        }

        if no_auto_setup || is_bare || is_default_environment {
            return AutoSetupBehavior::Skip;
        }

        AutoSetupBehavior::RunAndPrompt
    }
}

// TODO: clean up how we pass around path and flox
trait InitHook {
    async fn prompt_user(&mut self, flox: &Flox, path: &Path) -> Result<bool>;

    fn get_init_customization(&self) -> InitCustomization;
}

async fn init_local_environment(
    flox: &Flox,
    dir: &Path,
    name: &EnvironmentName,
    bare: bool,
    auto_setup: AutoSetupBehavior,
) -> Result<()> {
    let mut customization = if auto_setup != AutoSetupBehavior::Skip {
        debug!("attempting auto-setup");
        run_language_hooks(flox, dir, auto_setup == AutoSetupBehavior::RunAndForce)
            .await
            .unwrap_or_else(|e| {
                message::warning(format!("Failed to generate init suggestions: {e}"));
                InitCustomization::default()
            })
    } else {
        debug!("skipping auto-setup");
        InitCustomization::default()
    };

    if dirs::home_dir().map(|home| canonical_or_raw(&home)) == Some(canonical_or_raw(dir)) {
        debug!("environment in home-dir initialized in runtime mode");
        customization.activate_mode = Some(ActivateMode::Run);
    }

    let path_pointer = PathPointer::new(name.clone());
    let env = if customization.packages.is_some() {
        info_span!(
            "init_with_suggested_packages",
            progress = "Installing Flox suggested packages"
        )
        .in_scope(|| PathEnvironment::init(path_pointer, dir, &customization, flox))?
    } else if bare {
        debug!("creating environment with bare manifest");
        PathEnvironment::init_bare(path_pointer, dir, flox)?
    } else {
        debug!("creating environment");
        PathEnvironment::init(path_pointer, dir, &customization, flox)?
    };

    // Give the new environment a stable local id for telemetry correlation,
    // committed with `.flox`. Idempotent and best-effort; read paths never
    // write it.
    let origin = local_environment_id::ensure(&env.path);

    let env = ConcreteEnvironment::Path(env);
    // Emitted here rather than at the end of the function: the environment
    // exists from `PathEnvironment::init` onward, so a later failure in the
    // reporting below does not un-create it.
    if origin == local_environment_id::Origin::Minted
        && let Err(err) = EventsHub::global().record_event(EventKind::CliEnvironmentCreate(
            CliEnvironmentPayload::new(env_detail_from_concrete(flox, &env)),
        ))
    {
        debug!(error = %err, "Failed to record v2 event");
    }

    let env_in_git_repo = GitCommandProvider::discover(dir).is_ok();

    message::created(format!(
        "Created environment '{name}' ({system})",
        name = env.name(),
        system = flox.system
    ));
    if let Some(packages) = customization.packages {
        let description = environment_description(&env)?;
        for package in packages {
            message::package_installed(&PackageToInstall::Catalog(package), &description);
        }
    }

    message::plain(indoc! {"

        Next:
          $ flox search <package>    <- Search for a package
          $ flox install <package>   <- Install a package into an environment
          $ flox activate            <- Enter the environment
          $ flox edit                <- Add environment variables and shell hooks"
    });

    // Don't recommend `flox push` if the env is in a git repo because they
    // can already git track it and there's a higher likelihood of using
    // build+publish, subsets of which require a git repo, and don't work
    // with remote environments.
    if !env_in_git_repo {
        let hint_indentation = "  ";
        message::plain(formatdoc! {"
            {}$ flox push                <- Use the environment from other machines or
                                            share it with someone on FloxHub"
        , hint_indentation});
    }

    message::plain("");
    Ok(())
}

/// Same as [RemoteEnvironment::init_floxhub_environment]
/// but with added decoration/messaging on success.
fn init_floxhub_environment_decorated(
    flox: &Flox,
    env_ref: RemoteEnvironmentRef,
    bare: bool,
) -> Result<()> {
    let env = ConcreteEnvironment::Remote(RemoteEnvironment::init_floxhub_environment(
        flox,
        env_ref.clone(),
        bare,
        None,
    )?);
    if let Err(err) = EventsHub::global().record_event(EventKind::CliEnvironmentCreate(
        CliEnvironmentPayload::new(env_detail_from_concrete(flox, &env)),
    )) {
        debug!(error = %err, "Failed to record v2 event");
    }
    message::created(format!("Created environment '{env_ref}'"));
    message::plain(formatdoc! {"

        Next:
          Search for a package                      -> $ flox search <package>
          Install a package into an environment     -> $ flox install -r {env_ref} <package>
          Enter the environment                     -> $ flox activate -r {env_ref}
          Add environment variables and shell hooks -> $ flox edit -r {env_ref}"
    });
    Ok(())
}

/// Record a detected init hook, logging detection failures instead of aborting
/// the remaining language detectors.
fn push_detected_hook<T>(
    hooks: &mut Vec<InitHookType>,
    language: &str,
    result: Result<Option<T>>,
    wrap: impl FnOnce(T) -> InitHookType,
) {
    match result {
        Ok(Some(hook)) => hooks.push(wrap(hook)),
        Ok(None) => {},
        Err(err) => tracing::warn!(language, %err, "Failed to detect language init hook"),
    }
}

/// Run all language hooks and return a single combined customization
async fn run_language_hooks(
    flox: &Flox,
    path: &Path,
    force_auto_setup: bool,
) -> Result<InitCustomization> {
    let mut hooks: Vec<InitHookType> = vec![];

    push_detected_hook(
        &mut hooks,
        "node",
        Node::new(flox, path).await,
        InitHookType::Node,
    );

    if let Some(python) = Python::new(flox, path).await {
        hooks.push(InitHookType::Python(python));
    }

    push_detected_hook(
        &mut hooks,
        "go",
        Go::new(flox, path).await,
        InitHookType::Go,
    );
    push_detected_hook(
        &mut hooks,
        "rust",
        Rust::new(flox, path).await,
        InitHookType::Rust,
    );

    let mut customizations = vec![];

    for mut hook in hooks {
        // Run hooks if we can't prompt
        if force_auto_setup || (Dialog::can_prompt() && hook.prompt_user(flox, path).await?) {
            customizations.push(hook.get_init_customization())
        }
    }

    Ok(combine_customizations(customizations))
}

/// Deduplicate packages and concatenate customization scripts into a single string
fn combine_customizations(customizations: Vec<InitCustomization>) -> InitCustomization {
    let mut custom_hook_on_activate_scripts: Vec<String> = vec![];
    let mut custom_profile_common_scripts: Vec<String> = vec![];
    let mut custom_profile_bash_scripts: Vec<String> = vec![];
    let mut custom_profile_fish_scripts: Vec<String> = vec![];
    let mut custom_profile_tcsh_scripts: Vec<String> = vec![];
    let mut custom_profile_zsh_scripts: Vec<String> = vec![];
    // Deduplicate packages with a set
    let mut packages_set = HashSet::<CatalogPackage>::new();
    for customization in customizations {
        if let Some(packages) = customization.packages {
            packages_set.extend(packages)
        }
        if let Some(hook_on_activate_script) = customization.hook_on_activate {
            custom_hook_on_activate_scripts.push(hook_on_activate_script)
        }
        if let Some(profile_common_script) = customization.profile_common {
            custom_profile_common_scripts.push(profile_common_script)
        }
        if let Some(profile_bash_script) = customization.profile_bash {
            custom_profile_bash_scripts.push(profile_bash_script)
        }
        if let Some(profile_fish_script) = customization.profile_fish {
            custom_profile_fish_scripts.push(profile_fish_script)
        }
        if let Some(profile_tcsh_script) = customization.profile_tcsh {
            custom_profile_tcsh_scripts.push(profile_tcsh_script)
        }
        if let Some(profile_zsh_script) = customization.profile_zsh {
            custom_profile_zsh_scripts.push(profile_zsh_script)
        }
    }

    let custom_hook_on_activate = (!custom_hook_on_activate_scripts.is_empty()).then(|| {
        formatdoc! {"
            # Autogenerated by Flox

            {}

            # End autogenerated by Flox
            ", custom_hook_on_activate_scripts.join("\n\n")}
    });

    let custom_profile_common = (!custom_profile_common_scripts.is_empty()).then(|| {
        formatdoc! {"
            # Autogenerated by Flox

            {}

            # End autogenerated by Flox
            ", custom_profile_common_scripts.join("\n\n")}
    });
    let custom_profile_bash = (!custom_profile_bash_scripts.is_empty()).then(|| {
        formatdoc! {"
            # Autogenerated by Flox

            {}

            # End autogenerated by Flox
            ", custom_profile_bash_scripts.join("\n\n")}
    });
    let custom_profile_fish = (!custom_profile_fish_scripts.is_empty()).then(|| {
        formatdoc! {"
            # Autogenerated by Flox

            {}

            # End autogenerated by Flox
            ", custom_profile_fish_scripts.join("\n\n")}
    });
    let custom_profile_tcsh = (!custom_profile_tcsh_scripts.is_empty()).then(|| {
        formatdoc! {"
            # Autogenerated by Flox

            {}

            # End autogenerated by Flox
            ", custom_profile_tcsh_scripts.join("\n\n")}
    });
    let custom_profile_zsh = (!custom_profile_zsh_scripts.is_empty()).then(|| {
        formatdoc! {"
            # Autogenerated by Flox

            {}

            # End autogenerated by Flox
            ", custom_profile_zsh_scripts.join("\n\n")}
    });

    let packages = (!packages_set.is_empty())
        .then(|| packages_set.into_iter().collect::<Vec<CatalogPackage>>());

    InitCustomization {
        hook_on_activate: custom_hook_on_activate,
        profile_common: custom_profile_common,
        profile_bash: custom_profile_bash,
        profile_fish: custom_profile_fish,
        profile_tcsh: custom_profile_tcsh,
        profile_zsh: custom_profile_zsh,
        packages,
        activate_mode: None, // Language hooks don't touch mode.
        description: None,
    }
}

/// Create a temporary TOML document containing just the contents of the passed
/// [InitCustomization], and return it as a string.
fn format_customization(customization: &InitCustomization) -> Result<String> {
    let mut customization = customization.clone();
    // combine_customizations will add a newline after scripts,
    // so do the same here
    for script in [
        &mut customization.hook_on_activate,
        &mut customization.profile_common,
        &mut customization.profile_bash,
        &mut customization.profile_fish,
        &mut customization.profile_tcsh,
        &mut customization.profile_zsh,
    ]
    .into_iter()
    // Clippy prefers stripping out None with flatten()
    .flatten()
    {
        *script = format!("{}\n", script);
    }

    Ok(ManifestInitializer::new_minimal(&customization).to_string())
}

/// Distinguish compatible versions from default or incompatible versions
///
///
/// [ProvidedVersion::Compatible] if search yielded a compatible version to the requested version.
/// [ProvidedVersion::Incompatible::requested] may be [None] if no version was requested.
/// In that case any version found in the catalogs is considered compatible.
///
/// [ProvidedVersion::Incompatible] if no compatible version was found,
/// but another substitute was found.
///
/// [ProvidedVersion::Incompatible::requested] and [ProvidedVersion::Compatible::requested]
/// may be semver'ish, e.g. ">=3.6".
///
/// [ProvidedVersion::Incompatible::substitute] and [ProvidedVersion::Compatible::compatible]
/// are concrete versions, not semver!
#[derive(Debug, PartialEq, Clone)]
pub(crate) enum ProvidedVersion {
    Compatible {
        requested: Option<String>,
        compatible: ProvidedPackage,
    },
    Incompatible {
        requested: String,
        substitute: ProvidedPackage,
    },
}

impl ProvidedVersion {
    pub(crate) fn display_version(&self) -> &str {
        match self {
            Self::Compatible { compatible, .. } => &compatible.display_version,
            Self::Incompatible { substitute, .. } => &substitute.display_version,
        }
    }
}

#[derive(Debug, PartialEq, Clone)]
pub(crate) struct ProvidedPackage {
    /// Name of the provided package
    /// pname or the last component of [Self::attr_path]
    pub name: String,
    /// Path to the package in the catalog
    /// Checked to be non-empty
    pub attr_path: AttrPath,
    /// Version of the package in the catalog
    /// "N/A" if not found
    ///
    /// Used for display purposes only,
    /// version constraints should be added based on the original query.
    pub display_version: String,
    /// The actual version of the package
    pub version: Option<String>,
}

impl From<ProvidedPackage> for CatalogPackage {
    fn from(value: ProvidedPackage) -> Self {
        CatalogPackage {
            id: value.name,
            pkg_path: value.attr_path.into(),
            version: value.version,
            systems: None,
            outputs: None,
        }
    }
}

impl From<floxhub_client::PackageResolutionInfo> for ProvidedPackage {
    fn from(value: floxhub_client::PackageResolutionInfo) -> Self {
        Self {
            name: value.install_id,
            attr_path: value.attr_path.into(),
            display_version: value.version.clone(),
            version: Some(value.version),
        }
    }
}

impl From<&floxhub_client::PackageResolutionInfo> for ProvidedPackage {
    fn from(value: &floxhub_client::PackageResolutionInfo) -> Self {
        Self {
            name: value.install_id.clone(),
            attr_path: value.attr_path.clone().into(),
            display_version: value.version.clone(),
            version: Some(value.version.clone()),
        }
    }
}

/// Searches for a given attr_path and optional version, returning an error if
/// there are no matches.
async fn find_compatible_package(
    flox: &Flox,
    attr_path: &str,
    version: Option<&str>,
) -> Result<ProvidedPackage> {
    match try_find_compatible_package(flox, attr_path, version).await? {
        Some(pkg) => Ok(pkg),
        None => Err(anyhow!(
            "Flox couldn't find any compatible versions of {attr_path}"
        )),
    }
}

/// Searches for a given attr_path and optional version
async fn try_find_compatible_package(
    flox: &Flox,
    attr_path: &str,
    version: Option<&str>,
) -> Result<Option<ProvidedPackage>> {
    let pkg = {
        tracing::debug!(
            attr_path,
            version = version.unwrap_or("null"),
            "using catalog client to find compatible package version"
        );

        let catalog = &flox.floxhub_client;
        let resolved_groups = catalog
            .resolve(vec![PackageGroup {
                descriptors: vec![PackageDescriptor {
                    attr_path: attr_path.to_string(),
                    install_id: attr_path.to_string(),
                    version: version.map(|v| v.to_string()),
                    allow_pre_releases: None,
                    derivation: None,
                    allow_broken: None,
                    allow_insecure: None,
                    allow_unfree: None,
                    allowed_licenses: None,
                    allow_missing_builds: None,
                    systems: DEFAULT_SYSTEMS.clone(),
                }],
                name: attr_path.to_string(),
                stability: None,
            }])
            .await?;
        let pkg: Option<ProvidedPackage> = resolved_groups
            .first()
            .and_then(|pkg_group| pkg_group.page.as_ref())
            .and_then(|page| page.packages.as_ref())
            .and_then(|pkgs| pkgs.first().cloned())
            .map(|pkg| {
                // Type-inference fails without the fully-qualified method call
                <PackageResolutionInfo as Into<ProvidedPackage>>::into(pkg)
            });
        let Some(pkg) = pkg else {
            tracing::debug!(attr_path, "no compatible package version found");
            return Ok(None);
        };
        pkg
    };

    tracing::debug!(
        attr_path,
        version = pkg.version.as_ref().unwrap_or(&"null".to_string()),
        "found matching package version"
    );
    Ok(Some(pkg))
}

/// For languages like Node, Python, etc where there are separate packages for
/// each major version, attempt to find the major version package that matches
/// a semver requirement.
///
/// Submits a single request with a separate package group for each major version
/// package, and only returns those that matched the semver requirement.
async fn try_find_compatible_major_version_package(
    flox: &Flox,
    description: &str, // only used for logging
    major_version_packages: &[impl AsRef<str>],
    version: Option<&str>,
) -> Result<Vec<ProvidedPackage>> {
    tracing::debug!(
        package = description,
        version = version.unwrap_or("null"),
        "using catalog client to find compatible major version package"
    );

    let pkg_groups = major_version_packages
        .iter()
        .map(|pkg_name| group_for_single_package(pkg_name.as_ref(), version))
        .collect::<Vec<_>>();
    let catalog = &flox.floxhub_client;
    let resolved_groups = catalog.resolve(pkg_groups).await?;
    let candidate_pkgs: Vec<ProvidedPackage> = resolved_groups
        .into_iter()
        .filter_map(|maybe_pkg_group| {
            maybe_pkg_group
                .page
                .as_ref()
                .and_then(|page| page.packages.as_ref())
                .and_then(|pkgs| pkgs.first().cloned())
        })
        .map(|pkg| {
            // Type-inference fails without the fully-qualified method call
            <PackageResolutionInfo as Into<ProvidedPackage>>::into(pkg)
        })
        .collect::<Vec<_>>();

    if candidate_pkgs.is_empty() {
        tracing::debug!(package = description, "no compatible package version found");
    } else {
        let found = candidate_pkgs
            .iter()
            .map(|pkg| pkg.attr_path.to_string())
            .collect::<Vec<_>>();
        tracing::debug!(
            found = found.join(","),
            "found matching major version package"
        );
    }

    Ok(candidate_pkgs)
}

fn group_for_single_package(attr_path: &str, version: Option<&str>) -> PackageGroup {
    PackageGroup {
        descriptors: vec![PackageDescriptor {
            attr_path: attr_path.to_string(),
            install_id: attr_path.to_string(),
            version: version.map(|v| v.to_string()),
            allow_pre_releases: None,
            derivation: None,
            allow_broken: None,
            allow_insecure: None,
            allow_unfree: None,
            allowed_licenses: None,
            allow_missing_builds: None,
            systems: DEFAULT_SYSTEMS.clone(),
        }],
        name: attr_path.to_string(),
        stability: None,
    }
}

#[cfg(test)]
mod tests {

    use std::sync::{Arc, Mutex};

    use flox_core::data::environment_ref::EnvironmentOwner;
    use flox_events::test_helpers::MockEventsConnection;
    use flox_events::{CredentialType, EnvDetail, Event, EventsClient, SharedMetadataTemplate};
    use flox_rust_sdk::flox::test_helpers::{flox_instance, flox_instance_with_optional_floxhub};
    use flox_rust_sdk::models::environment::{DOT_FLOX, EnvJson, ManagedPointer};
    use flox_rust_sdk::utils::logging::test_helpers::{
        test_subscriber,
        test_subscriber_message_only,
    };
    use floxhub_client::FloxhubClient;
    use floxhub_client::client::test_helpers::client_config;
    use httpmock::MockServer;
    use indoc::indoc;
    use pretty_assertions::assert_eq;
    use serde_json::json;
    use serial_test::serial;
    use tempfile::TempDir;
    use tracing::instrument::WithSubscriber;
    use uuid::Uuid;

    use super::*;

    impl ProvidedPackage {
        pub(crate) fn new(
            name: impl ToString,
            attr_path: impl IntoIterator<Item = impl ToString>,
            version: &str,
        ) -> Self {
            Self {
                name: name.to_string(),
                attr_path: attr_path
                    .into_iter()
                    .map(|s| s.to_string())
                    .collect::<Vec<_>>()
                    .into(),
                display_version: version.to_string(),
                version: if version != "N/A" {
                    Some(version.to_string())
                } else {
                    None
                },
            }
        }
    }

    /// combine_customizations() deduplicates a package and correctly concatenates customization scripts
    #[test]
    fn test_combine_customizations() {
        let customizations = vec![
            InitCustomization {
                hook_on_activate: Some("hook_on_activate1".to_string()),
                profile_common: Some("profile_common1".to_string()),
                profile_bash: Some("profile_bash1".to_string()),
                profile_fish: Some("profile_fish1".to_string()),
                profile_tcsh: Some("profile_tcsh1".to_string()),
                profile_zsh: Some("profile_zsh1".to_string()),
                packages: Some(vec![
                    CatalogPackage {
                        id: "pip".to_string(),
                        pkg_path: "python311Packages.pip".to_string(),
                        version: None,
                        systems: None,
                        outputs: None,
                    },
                    CatalogPackage {
                        id: "package2".to_string(),
                        pkg_path: "path2".to_string(),
                        version: None,
                        systems: None,
                        outputs: None,
                    },
                ]),
                activate_mode: None,
                description: None,
            },
            InitCustomization {
                hook_on_activate: Some("hook_on_activate2".to_string()),
                profile_common: Some("profile_common2".to_string()),
                profile_bash: Some("profile_bash2".to_string()),
                profile_fish: Some("profile_fish2".to_string()),
                profile_tcsh: Some("profile_tcsh2".to_string()),
                profile_zsh: Some("profile_zsh2".to_string()),
                packages: Some(vec![
                    CatalogPackage {
                        id: "pip".to_string(),
                        pkg_path: "python311Packages.pip".to_string(),
                        version: None,
                        systems: None,
                        outputs: None,
                    },
                    CatalogPackage {
                        id: "package1".to_string(),
                        pkg_path: "path1".to_string(),
                        version: None,
                        systems: None,
                        outputs: None,
                    },
                ]),
                activate_mode: None,
                description: None,
            },
        ];

        let mut combined = combine_customizations(customizations);
        combined.packages.as_mut().unwrap().sort();
        assert_eq!(combined, InitCustomization {
            // Yes, this is incredibly brittle, but it's to make sure we get the newlines right
            hook_on_activate: Some(
                indoc! {r#"
                        # Autogenerated by Flox

                        hook_on_activate1

                        hook_on_activate2

                        # End autogenerated by Flox
                "#}
                .to_string()
            ),
            profile_common: Some(
                indoc! {r#"
                        # Autogenerated by Flox

                        profile_common1

                        profile_common2

                        # End autogenerated by Flox
                "#}
                .to_string()
            ),
            profile_bash: Some(
                indoc! {r#"
                        # Autogenerated by Flox

                        profile_bash1

                        profile_bash2

                        # End autogenerated by Flox
                "#}
                .to_string()
            ),
            profile_fish: Some(
                indoc! {r#"
                        # Autogenerated by Flox

                        profile_fish1

                        profile_fish2

                        # End autogenerated by Flox
                "#}
                .to_string()
            ),
            profile_tcsh: Some(
                indoc! {r#"
                        # Autogenerated by Flox

                        profile_tcsh1

                        profile_tcsh2

                        # End autogenerated by Flox
                "#}
                .to_string()
            ),
            profile_zsh: Some(
                indoc! {r#"
                        # Autogenerated by Flox

                        profile_zsh1

                        profile_zsh2

                        # End autogenerated by Flox
                "#}
                .to_string()
            ),
            packages: Some(vec![
                CatalogPackage {
                    id: "package1".to_string(),
                    pkg_path: "path1".to_string(),
                    version: None,
                    systems: None,
                    outputs: None
                },
                CatalogPackage {
                    id: "package2".to_string(),
                    pkg_path: "path2".to_string(),
                    version: None,
                    systems: None,
                    outputs: None
                },
                CatalogPackage {
                    id: "pip".to_string(),
                    pkg_path: "python311Packages.pip".to_string(),
                    version: None,
                    systems: None,
                    outputs: None
                },
            ]),
            activate_mode: None,
            description: None,
        });
    }

    /// Verify that format_customization() correctly converts InitCustomization to TOML.
    #[test]
    fn format_customization_exhaustive() {
        // Create a test InitCustomization with various fields populated
        let customization = InitCustomization {
            hook_on_activate: Some("echo 'Activating environment'".to_string()),
            profile_common: Some("export COMMON_VAR=value".to_string()),
            profile_bash: Some("export BASH_VAR=value".to_string()),
            profile_fish: Some("set -x FISH_VAR value".to_string()),
            profile_tcsh: Some("setenv TCSH_VAR value".to_string()),
            profile_zsh: Some("export ZSH_VAR=value".to_string()),
            packages: Some(vec![CatalogPackage {
                id: "test-package".to_string(),
                pkg_path: "test.package".to_string(),
                version: Some("1.0.0".to_string()),
                systems: None,
                outputs: None,
            }]),
            activate_mode: None,
            description: None,
        };

        let toml_str = format_customization(&customization).unwrap();
        // Use indoc to create the expected TOML with proper indentation
        let expected_toml = indoc! {r#"
            [install]
            test-package.pkg-path = "test.package"
            test-package.version = "1.0.0"

            [hook]
            on-activate = """
              echo 'Activating environment'
            """

            [profile]
            common = """
              export COMMON_VAR=value
            """
            bash = """
              export BASH_VAR=value
            """
            fish = """
              set -x FISH_VAR value
            """
            tcsh = """
              setenv TCSH_VAR value
            """
            zsh = """
              export ZSH_VAR=value
            """
        "#};

        // Compare the generated TOML string with our expected output
        assert_eq!(toml_str, expected_toml);
    }

    /// Ensures we don't add empty tables or comments we don't want
    #[test]
    fn format_customization_empty() {
        let customization = InitCustomization::default();
        let toml_str = format_customization(&customization).unwrap();
        assert_eq!(toml_str, "");
    }

    #[test]
    #[serial(global_events_client)]
    fn init_floxhub_environment_initializes_and_prints_message() {
        let owner = EnvironmentOwner::from_str("test").unwrap();
        let name = EnvironmentName::from_str("foo").unwrap();
        let env_ref = RemoteEnvironmentRef::new_from_parts(owner.clone(), name.clone());

        let (flox, _tempdir_handle) = flox_instance_with_optional_floxhub(Some(&owner));
        let (subscriber, written) = test_subscriber_message_only();

        tracing::subscriber::with_default(subscriber, || {
            init_floxhub_environment_decorated(&flox, env_ref.clone(), false)
        })
        .unwrap();

        assert!(
            written
                .to_string()
                .contains(&format!("Created environment '{env_ref}'"))
        );

        assert!(
            written
                .to_string()
                .contains("Add environment variables and shell hooks")
        );

        RemoteEnvironment::new(&flox, ManagedPointer::new(owner, name, &flox.floxhub), None)
            .expect("find initialized remote environment");
    }

    /// A mock-backed events client on the global hub, restored on drop so a
    /// panicking assertion cannot leak it into the next test. Holders must be
    /// `#[serial(global_events_client)]`.
    struct MockHub {
        previous: Option<EventsClient>,
        sent_batches: Arc<Mutex<Vec<Vec<Event>>>>,
        _buffer_dir: TempDir,
    }

    impl MockHub {
        fn install() -> Self {
            let buffer_dir = tempfile::tempdir().expect("tempdir");
            let connection = MockEventsConnection::default();
            let sent_batches = connection.sent_batches();
            let client = EventsClient::new_with_connection(
                Uuid::new_v4(),
                buffer_dir.path(),
                Uuid::new_v4(),
                None,
                SharedMetadataTemplate {
                    credential_type: CredentialType::None,
                    flox_version: "0.0.0-test".to_string(),
                    os_family: Some("Linux".to_string()),
                    os_family_release: None,
                    os: None,
                    os_version: None,
                    os_platform_version: None,
                    shell: None,
                    architecture: None,
                    empty_flags: vec![],
                    invocation_sources: vec!["shell".to_string()],
                },
                connection,
            );
            Self {
                previous: EventsHub::global().set_client(client),
                sent_batches,
                _buffer_dir: buffer_dir,
            }
        }

        /// Flushes, then returns the create payloads that were sent.
        fn create_payloads(&self) -> Vec<CliEnvironmentPayload> {
            EventsHub::global().flush(true).expect("flush");
            self.sent_batches
                .lock()
                .unwrap()
                .iter()
                .flatten()
                .filter_map(|event| match &event.kind {
                    EventKind::CliEnvironmentCreate(payload) => Some(payload.clone()),
                    _ => None,
                })
                .collect()
        }
    }

    impl Drop for MockHub {
        fn drop(&mut self) {
            EventsHub::global().clear_client();
            if let Some(previous) = self.previous.take() {
                EventsHub::global().set_client(previous);
            }
        }
    }

    #[tokio::test]
    #[serial(global_events_client)]
    async fn init_local_environment_records_create_event_with_local_id() {
        let (flox, _tempdir_handle) = flox_instance();
        let dir = tempfile::tempdir().expect("tempdir");
        let name = EnvironmentName::from_str("myenv").unwrap();

        let hub = MockHub::install();
        init_local_environment(&flox, dir.path(), &name, true, AutoSetupBehavior::Skip)
            .await
            .expect("environment initializes");

        let env_json = EnvJson::read_from(dir.path().join(DOT_FLOX)).expect("env.json parses");
        let minted = env_json.env_id.expect("id minted into env.json");

        assert_eq!(hub.create_payloads(), vec![CliEnvironmentPayload::new(
            EnvDetail::path(name.to_string(), Some(minted)).with_package_count(0)
        )]);
    }

    /// A remote environment has no CLI-side id, so this pins that
    /// `local_environment_id` is absent rather than invented.
    #[test]
    #[serial(global_events_client)]
    fn init_floxhub_environment_records_create_event() {
        let owner = EnvironmentOwner::from_str("test").unwrap();
        let name = EnvironmentName::from_str("foo").unwrap();
        let env_ref = RemoteEnvironmentRef::new_from_parts(owner.clone(), name.clone());

        let (flox, _tempdir_handle) = flox_instance_with_optional_floxhub(Some(&owner));

        let hub = MockHub::install();
        init_floxhub_environment_decorated(&flox, env_ref.clone(), false)
            .expect("environment initializes");

        assert_eq!(hub.create_payloads(), vec![CliEnvironmentPayload::new(
            EnvDetail::remote(env_ref.to_string(), Some(1)).with_package_count(0)
        )]);
    }

    fn mock_resolve_success(server: &MockServer, attr_path: &str, version: &str) {
        let attr_path = attr_path.to_string();
        let version = version.to_string();
        server.mock(move |when, then| {
            let expected_attr = attr_path.clone();
            when.method("POST")
                .path("/api/v1/catalog/resolve")
                .is_true(move |req| {
                    let Ok(json) = serde_json::from_slice::<serde_json::Value>(req.body_ref())
                    else {
                        return false;
                    };
                    json["items"][0]["descriptors"][0]["attr_path"] == expected_attr.as_str()
                });
            then.status(200).json_body(json!({
                "items": [{
                    "name": attr_path,
                    "page": {
                        "page": 1142255,
                        "url": "",
                        "packages": [{
                            "catalog": "nixpkgs",
                            "attr_path": attr_path,
                            "pkg_path": attr_path,
                            "derivation": format!("/nix/store/dummy-{attr_path}.drv"),
                            "name": format!("{attr_path}-{version}"),
                            "pname": attr_path,
                            "version": version,
                            "system": "aarch64-darwin",
                            "outputs": [{"name": "out", "store_path": format!("/nix/store/dummy-{attr_path}")}],
                            "outputs_to_install": ["out"],
                            "description": null,
                            "license": null,
                            "broken": false,
                            "insecure": false,
                            "unfree": false,
                            "missing_builds": false,
                            "stabilities": ["unstable"],
                            "scrape_date": "2026-12-16T05:53:39Z",
                            "cache_uri": null,
                            "build_coordinate": {
                                "src_rev_count": 1142255,
                                "catalog_inputs_index": 0,
                                "base_rev_count": 1142255
                            },
                            "locked_url": "https://github.com/flox/nixpkgs?rev=39b5f66b5e5b20ccd09f8bb68dfb44126068fe94",
                            "rev": "39b5f66b5e5b20ccd09f8bb68dfb44126068fe94",
                            "rev_count": 1142255,
                            "rev_date": "2026-12-13T19:11:57Z",
                            "source_is_base_catalog": true,
                            "install_id": attr_path
                        }],
                        "messages": [],
                        "complete": true
                    },
                    "candidate_pages": null,
                    "messages": []
                }]
            }));
        });
    }

    fn mock_resolve_error(server: &MockServer, attr_path: &str) {
        let attr_path = attr_path.to_string();
        server.mock(move |when, then| {
            let expected_attr = attr_path.clone();
            when.method("POST")
                .path("/api/v1/catalog/resolve")
                .is_true(move |req| {
                    let Ok(json) = serde_json::from_slice::<serde_json::Value>(req.body_ref())
                    else {
                        return false;
                    };
                    json["items"][0]["descriptors"][0]["attr_path"] == expected_attr.as_str()
                });
            then.status(500)
                .json_body(json!({"detail": "catalog error"}));
        });
    }

    #[tokio::test]
    async fn run_language_hooks_isolates_failing_go_detector_and_detects_rust() {
        let (mut flox, _tempdir_handle) = flox_instance();
        let dir = tempfile::tempdir().expect("tempdir");
        let server = MockServer::start_async().await;
        mock_resolve_success(&server, "rustc", "1.84.0");
        flox.floxhub_client = FloxhubClient::new(client_config(&server.base_url())).unwrap();

        std::fs::write(dir.path().join("go.mod"), "go invalid\n").unwrap();
        std::fs::write(dir.path().join("Cargo.toml"), "[package]\nname = \"app\"\n").unwrap();

        let (subscriber, writer) = test_subscriber();
        let customization = run_language_hooks(&flox, dir.path(), true)
            .with_subscriber(subscriber)
            .await
            .expect("broken go.mod must not abort Rust detection");

        let mut package_ids: Vec<String> = customization
            .packages
            .expect("Rust packages should be suggested")
            .into_iter()
            .map(|p| p.id)
            .collect();
        package_ids.sort();
        assert_eq!(package_ids, vec![
            "cargo",
            "clang",
            "clippy",
            "gcc",
            "libiconv",
            "pkg-config",
            "rust-analyzer",
            "rust-lib-src",
            "rustc",
            "rustfmt",
        ]);
        assert!(
            writer
                .to_string()
                .contains("Failed to detect language init hook"),
            "expected warning log for failing Go detector, got: {}",
            writer
        );
    }

    #[tokio::test]
    async fn run_language_hooks_isolates_failing_rust_detector_and_detects_go() {
        let (mut flox, _tempdir_handle) = flox_instance();
        let dir = tempfile::tempdir().expect("tempdir");
        let server = MockServer::start_async().await;
        mock_resolve_success(&server, "go", "1.27.4");
        mock_resolve_error(&server, "rustc");
        flox.floxhub_client = FloxhubClient::new(client_config(&server.base_url())).unwrap();

        std::fs::write(dir.path().join("go.mod"), "go 1.21.0\n").unwrap();
        std::fs::write(dir.path().join("Cargo.toml"), "[package]\nname = \"app\"\n").unwrap();

        let (subscriber, writer) = test_subscriber();
        let customization = run_language_hooks(&flox, dir.path(), true)
            .with_subscriber(subscriber)
            .await
            .expect("failing Rust detector must not abort Go detection");

        assert_eq!(customization, InitCustomization {
            hook_on_activate: Some(
                indoc! {r#"
                    # Autogenerated by Flox

                    # Point GOENV to Flox environment cache
                    export GOENV="$FLOX_ENV_CACHE/goenv"

                    # Install Go dependencies
                    go get .

                    # End autogenerated by Flox
                "#}
                .to_string()
            ),
            packages: Some(vec![CatalogPackage {
                id: "go".to_string(),
                pkg_path: "go".to_string(),
                version: Some("^1.21.0".to_string()),
                systems: None,
                outputs: None,
            }]),
            ..Default::default()
        });
        assert!(
            writer
                .to_string()
                .contains("Failed to detect language init hook"),
            "expected warning log for failing Rust detector, got: {}",
            writer
        );
    }

    #[tokio::test]
    async fn run_language_hooks_combines_go_and_rust() {
        let (mut flox, _tempdir_handle) = flox_instance();
        let dir = tempfile::tempdir().expect("tempdir");
        let server = MockServer::start_async().await;
        mock_resolve_success(&server, "go", "1.27.4");
        mock_resolve_success(&server, "rustc", "1.80.0");
        flox.floxhub_client = FloxhubClient::new(client_config(&server.base_url())).unwrap();

        std::fs::write(dir.path().join("go.mod"), "go 1.21.0\n").unwrap();
        std::fs::write(dir.path().join("Cargo.toml"), "[package]\nname = \"app\"\n").unwrap();
        std::fs::write(
            dir.path().join("rust-toolchain.toml"),
            "[toolchain]\nchannel = \"1.80.0\"\ncomponents = [\"clippy\"]\n",
        )
        .unwrap();

        let mut customization = run_language_hooks(&flox, dir.path(), true)
            .await
            .expect("combined Go + Rust detection succeeds");
        customization.packages.as_mut().unwrap().sort();

        assert_eq!(customization, InitCustomization {
            hook_on_activate: Some(
                indoc! {r#"
                    # Autogenerated by Flox

                    # Point GOENV to Flox environment cache
                    export GOENV="$FLOX_ENV_CACHE/goenv"

                    # Install Go dependencies
                    go get .

                    # End autogenerated by Flox
                "#}
                .to_string()
            ),
            packages: Some(vec![
                CatalogPackage {
                    id: "cargo".to_string(),
                    pkg_path: "cargo".to_string(),
                    version: Some("1.80.0".to_string()),
                    systems: None,
                    outputs: None,
                },
                CatalogPackage {
                    id: "clang".to_string(),
                    pkg_path: "clang".to_string(),
                    version: None,
                    systems: Some(vec!["aarch64-darwin".to_string()]),
                    outputs: None,
                },
                CatalogPackage {
                    id: "clippy".to_string(),
                    pkg_path: "clippy".to_string(),
                    version: None,
                    systems: None,
                    outputs: None,
                },
                CatalogPackage {
                    id: "gcc".to_string(),
                    pkg_path: "gcc".to_string(),
                    version: None,
                    systems: Some(vec![
                        "aarch64-linux".to_string(),
                        "x86_64-linux".to_string(),
                    ]),
                    outputs: None,
                },
                CatalogPackage {
                    id: "go".to_string(),
                    pkg_path: "go".to_string(),
                    version: Some("^1.21.0".to_string()),
                    systems: None,
                    outputs: None,
                },
                CatalogPackage {
                    id: "libiconv".to_string(),
                    pkg_path: "libiconv".to_string(),
                    version: None,
                    systems: Some(vec!["aarch64-darwin".to_string()]),
                    outputs: None,
                },
                CatalogPackage {
                    id: "pkg-config".to_string(),
                    pkg_path: "pkg-config".to_string(),
                    version: None,
                    systems: None,
                    outputs: None,
                },
                CatalogPackage {
                    id: "rustc".to_string(),
                    pkg_path: "rustc".to_string(),
                    version: Some("1.80.0".to_string()),
                    systems: None,
                    outputs: None,
                },
            ]),
            ..Default::default()
        });
    }
}
