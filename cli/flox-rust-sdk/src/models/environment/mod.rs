use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::{fs, io};

use enum_dispatch::enum_dispatch;
use flox_core::activate::mode::ActivateMode;
use flox_core::data::environment_ref::{
    ActivateEnvironmentRef,
    EnvironmentName,
    EnvironmentOwner,
    RemoteEnvironmentRef,
};
use flox_core::floxhub::Floxhub;
pub use flox_core::{Version, path_hash};
use flox_core::{traceable_path, write_atomically_with_permissions};
use flox_manifest::lockfile::{LockedInclude, Lockfile, LockfileError};
use flox_manifest::raw::{PackageToInstall, PackageToModify};
use flox_manifest::{MANIFEST_FILENAME, Manifest, ManifestError, Migrated, Validated};
use floxhub_client::ResolveError;
use generations::{GenerationId, GenerationsError};
use indoc::formatdoc;
use managed_environment::ManagedEnvironment;
use path_environment::PathEnvironment;
use remote_environment::RemoteEnvironment;
use serde::{Deserialize, Serialize};
use thiserror::Error;
use tracing::debug;
use uninstall::UninstallSpec;
use url::{ParseError, Url};
use uuid::Uuid;
use walkdir::WalkDir;

use self::managed_environment::ManagedEnvironmentError;
use self::remote_environment::RemoteEnvironmentError;
use super::env_registry::EnvRegistryError;
use crate::data::{CanonicalPath, CanonicalizeError, System};
use crate::flox::Flox;
use crate::models::environment::generations::GenerationsEnvironment;
use crate::providers::buildenv::BuildEnvOutputs;
use crate::providers::git::{
    GitCommandDiscoverError,
    GitCommandProvider,
    GitDiscoverError,
    GitProvider,
};
use crate::providers::lock_manifest::{LockResult, RecoverableMergeError};
use crate::providers::manifest_init::ManifestInitError;
use crate::providers::nix_auth::AuthError;
use crate::utils::{copy_file_without_permissions, serialize_json_with_newline};

mod core_environment;
#[cfg(any(test, feature = "tests"))]
pub use core_environment::test_helpers;
pub use core_environment::{
    CoreEnvironment,
    CoreEnvironmentError,
    EditResult,
    SingleSystemUpgradeDiff,
    UpgradeResult,
    diff_lockfiles_for_system,
};

pub mod fetcher;
pub mod floxmeta_branch;
pub mod generations;
mod install;
pub mod managed_environment;
pub mod path_environment;
pub mod remote_environment;
pub mod uninstall;

pub const CATALOG_JSON: &str = "catalog.json";
// don't forget to update the man page
pub const DEFAULT_KEEP_GENERATIONS: usize = 10;
// don't forget to update the man page
pub const DEFAULT_MAX_AGE_DAYS: u32 = 90;

pub const DOT_FLOX: &str = ".flox";
pub const ENVIRONMENT_POINTER_FILENAME: &str = "env.json";
pub const GCROOTS_DIR_NAME: &str = "run";
pub const CACHE_DIR_NAME: &str = "cache";
pub const LIB_DIR_NAME: &str = "lib";
pub const LOG_DIR_NAME: &str = "log";
pub const ENV_DIR_NAME: &str = "env";

/// This variable is used in tests to override what path to use for the socket.
pub const FLOX_SERVICES_SOCKET_OVERRIDE_VAR: &str = "_FLOX_SERVICES_SOCKET_OVERRIDE";

pub use flox_core::N_HASH_CHARS;

#[derive(Debug)]
pub struct InstallationAttempt {
    /// The modifications that were actually made
    pub modifications: Vec<PackageToModify>,
    /// The store paths of environment that was built to validate the install.
    /// This is used as an optimization to skip builds that we've already done.
    pub built_environments: Option<BuildEnvOutputs>,
}

/// The result of an uninstallation attempt
#[derive(Debug)]
pub struct UninstallationAttempt {
    /// Packages that were requested to be uninstalled but are stilled provided
    /// by included environments.
    pub still_included: HashMap<String, LockedInclude>,
    /// The store path of environment that was built to validate the uninstall.
    /// This is used as an optimization to skip builds that we've already done.
    pub built_environment_store_paths: Option<BuildEnvOutputs>,
    /// The resolved modifications that were applied.
    pub modifications: Vec<PackageToModify>,
    /// The pkg-groups whose settings were removed from the manifest, since
    /// the uninstalled packages were their last ones.
    pub removed_pkg_groups: BTreeSet<String>,
}

#[enum_dispatch]
pub trait Environment: Send {
    /// Install packages to the environment atomically
    fn install(
        &mut self,
        packages: &[PackageToInstall],
        flox: &Flox,
    ) -> Result<InstallationAttempt, EnvironmentError>;

    /// Uninstall packages from the environment atomically
    fn uninstall(
        &mut self,
        specs: Vec<UninstallSpec>,
        flox: &Flox,
    ) -> Result<UninstallationAttempt, EnvironmentError>;

    /// Atomically edit this environment, ensuring that it still builds
    fn edit(&mut self, flox: &Flox, contents: String) -> Result<EditResult, EnvironmentError>;

    /// Upgrade packages in this environment without modifying the environment on disk.
    fn dry_upgrade(
        &mut self,
        flox: &Flox,
        groups_or_iids: &[&str],
    ) -> Result<UpgradeResult, EnvironmentError>;

    /// Atomically upgrade packages in this environment
    fn upgrade(
        &mut self,
        flox: &Flox,
        groups_or_iids: &[&str],
    ) -> Result<UpgradeResult, EnvironmentError>;

    /// Upgrade environment with latest changes to included environments.
    fn include_upgrade(
        &mut self,
        flox: &Flox,
        to_upgrade: Vec<String>,
    ) -> Result<UpgradeResult, EnvironmentError>;

    /// Return the lockfile.
    ///
    /// Some implementations error if the lock does not already exist, while
    /// others call lock.
    fn lockfile(&mut self, flox: &Flox) -> Result<LockResult, EnvironmentError>;

    /// Reads the manifest from disk without performing the migration.
    ///
    /// All operations are to be performed on the migrated manifest when possible.
    /// This is only intended to be used when comparing against manifests that are
    /// stored unmigrated e.g. manifests stored in the lockfile, manifests stored
    /// in generations, etc.
    fn manifest_without_migrating(
        &self,
        flox: &Flox,
    ) -> Result<Manifest<Validated>, EnvironmentError>;

    /// Reads the manifest from disk and returns the migrated manifest,
    /// potentially locking it if necessary.
    ///
    /// Implementations may use process context from [Flox]
    /// to determine the current content of the manifest.
    fn manifest(&mut self, flox: &Flox) -> Result<Manifest<Migrated>, EnvironmentError>;

    /// Return the path to rendered environment in the Nix store.
    ///
    /// This should be a link to a store path so that it can be swapped
    /// dynamically, i.e. so that install/edit can modify the environment
    /// without requiring reactivation.
    fn rendered_env_links(
        &mut self,
        flox: &Flox,
    ) -> Result<RenderedEnvironmentLinks, EnvironmentError>;

    /// Build the environment, write the activation symlinks, register GC roots,
    /// and return the built store paths for the development and runtime variants,
    /// as well as runtime environments of the manifest builds defined in this environment.
    ///
    /// May lock the environment if necessary.
    fn build(&mut self, flox: &Flox) -> Result<BuildEnvOutputs, EnvironmentError>;

    /// Return a path to store transient data,
    /// such as temporary files created by the environment hooks or the environment itself,
    /// including reproducible data about the environment.
    ///
    /// The returned path will exist.
    fn cache_path(&self) -> Result<CanonicalPath, EnvironmentError>;

    /// Return a path that environment should use to store logs.
    ///
    /// New log file patterns need to be added to `flox_activations::cli::executive::log_gc` for garbage collection.
    ///
    /// The returned path will exist.
    fn log_path(&self) -> Result<CanonicalPath, EnvironmentError>;

    /// Return a path that should be used as the project root for environment hooks.
    fn project_path(&self) -> Result<PathBuf, EnvironmentError>;

    /// Directory containing .flox
    ///
    /// For anything internal, path should be used instead. `parent_path` is
    /// stored in _FLOX_ACTIVE_ENVIRONMENTS and printed to users so that users
    /// don't have to see the trailing .flox
    /// TODO: figure out what to store for remote environments
    fn parent_path(&self) -> Result<PathBuf, EnvironmentError>;

    /// Path to the environment's .flox directory
    fn dot_flox_path(&self) -> CanonicalPath;

    /// Path to the environment definition file
    ///
    /// Implementations may use process context from [Flox]
    /// to find or create a path to the environment definition file.
    ///
    /// [Environment::manifest_path] and [Environment::lockfile_path]
    /// may be located in different directories.
    fn manifest_path(&self, flox: &Flox) -> Result<PathBuf, EnvironmentError>;

    /// Path to the lockfile. The path may not exist.
    ///
    /// Implementations may use process context from [Flox]
    /// to find or create a path to the environment definition file.
    ///
    /// [Environment::manifest_path] and [Environment::lockfile_path]
    /// may be located in different directories.
    fn lockfile_path(&self, flox: &Flox) -> Result<PathBuf, EnvironmentError>;

    /// Returns the lockfile if it already exists.
    fn existing_lockfile(&self, flox: &Flox) -> Result<Option<Lockfile>, EnvironmentError>;

    /// Returns the environment name
    fn name(&self) -> EnvironmentName;

    /// Delete the Environment
    fn delete(self, flox: &Flox) -> Result<(), EnvironmentError>
    where
        Self: Sized;

    /// Remove gc-roots
    // TODO consider renaming or removing - we might not support this for PathEnvironment
    fn delete_symlinks(&self) -> Result<bool, EnvironmentError> {
        Ok(false)
    }

    fn services_socket_path(&self, flox: &Flox) -> Result<PathBuf, EnvironmentError>;
}

/// The various ways in which an environment can be referred to
#[enum_dispatch(Environment)]
#[derive(Debug)]
pub enum ConcreteEnvironment {
    /// Container for [PathEnvironment]
    Path(PathEnvironment),
    /// Container for [ManagedEnvironment]
    Managed(ManagedEnvironment),
    /// Container for [RemoteEnvironment]
    Remote(RemoteEnvironment),
}

impl TryFrom<&ConcreteEnvironment> for ActivateEnvironmentRef {
    type Error = EnvironmentError;

    fn try_from(env: &ConcreteEnvironment) -> Result<Self, Self::Error> {
        let env_ref = match env {
            ConcreteEnvironment::Path(env) => ActivateEnvironmentRef::Local(env.parent_path()?),
            ConcreteEnvironment::Managed(env) => ActivateEnvironmentRef::Local(env.parent_path()?),
            ConcreteEnvironment::Remote(env) => {
                ActivateEnvironmentRef::Remote(RemoteEnvironmentRef::from(env.pointer().clone()))
            },
        };
        Ok(env_ref)
    }
}

/// A link to a built environment in the Nix store.
///
/// The path may not exist if the environment has never been built and linked.
///
/// As part of an environment, the existence of this path guarantees exactly two things:
/// - The environment was built at some point in the past.
/// - The environment can be activated.
///
/// The existence of this path explicitly _does not_ guarantee
/// that the current state of the environment is "buildable".
/// The environment may have been modified since it was last built
/// and therefore may no longer build.
#[derive(Debug, Clone, Deserialize, PartialEq, Eq, derive_more::Deref, derive_more::AsRef)]
#[as_ref(forward)]
pub struct RenderedEnvironmentLink(PathBuf);

/// Append `suffix` to the final component of `prefix`, mirroring how
/// `nix build` names an output link: `<out-link prefix><suffix>`
/// (e.g. `…/system.name` + `-dev` -> `…/system.name-dev`).
fn append_output_suffix(prefix: &Path, suffix: &str) -> PathBuf {
    let mut name = prefix.as_os_str().to_os_string();
    name.push(suffix);
    PathBuf::from(name)
}

/// A pair of links to the dev and run variants of an environment.
/// Refer to the documentation of [RenderedEnvironmentLink] for what guarantees
/// the existence of these paths provides.
#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
pub struct RenderedEnvironmentLinks {
    /// The `--out-link` prefix passed to `nix build`. With outputs named
    /// `"dev"` and `"run"`, nix creates `<prefix>-dev` and `<prefix>-run`,
    /// which are exactly `dev` and `run` below. Stored rather than re-derived
    /// from `dev` so the prefix is always available and unambiguous.
    out_link_prefix: PathBuf,
    pub dev: RenderedEnvironmentLink,
    pub run: RenderedEnvironmentLink,
}

impl RenderedEnvironmentLinks {
    /// Construct from a `--out-link` prefix, deriving the dev and run links the
    /// same way `nix build` does: by appending the output names `-dev` and
    /// `-run` to the prefix.
    pub(crate) fn new_unchecked(out_link_prefix: PathBuf) -> Self {
        let dev = append_output_suffix(&out_link_prefix, "-dev");
        let run = append_output_suffix(&out_link_prefix, "-run");
        Self {
            out_link_prefix,
            dev: RenderedEnvironmentLink(dev),
            run: RenderedEnvironmentLink(run),
        }
    }

    pub fn new_in_base_dir_with_name_and_system(
        base_dir: &CanonicalPath,
        name: impl AsRef<str>,
        system: &System,
    ) -> Self {
        let prefix = base_dir.join(format!("{system}.{name}", name = name.as_ref()));
        Self::new_unchecked(prefix)
    }

    pub fn new_in_base_dir_with_name_system_and_generation(
        base_dir: &CanonicalPath,
        name: impl AsRef<str>,
        system: &System,
        generation: GenerationId,
    ) -> Self {
        let prefix = base_dir.join(format!(
            "{system}.{name}.gen{generation}",
            name = name.as_ref()
        ));
        Self::new_unchecked(prefix)
    }

    /// Returns the `--out-link` prefix for `nix build`.
    ///
    /// With outputs named `"dev"` and `"run"`, nix creates `<prefix>-dev` and
    /// `<prefix>-run`, which exactly match `self.dev` and `self.run`.
    pub fn out_link_prefix(&self) -> &Path {
        &self.out_link_prefix
    }

    /// Replace legacy dot-separator symlinks with redirect symlinks to the
    /// new dash-separator ones.
    ///
    /// Previous versions of Flox used `<system>.<name>.dev` and
    /// `<system>.<name>.run` as activation symlink names.  This method checks
    /// for those old names in the same directory and, if found, replaces them
    /// with symlinks that point to the current `<system>.<name>-dev` /
    /// `<system>.<name>-run` names so that scripts or tooling holding old
    /// paths continue to resolve correctly.
    ///
    /// Errors are logged at debug level and do not propagate; this is a
    /// best-effort compatibility shim and must not fail the build.
    pub fn replace_legacy_links(&self) {
        for (new_link, suffix) in [(self.dev.as_path(), "dev"), (self.run.as_path(), "run")] {
            let Some(parent) = new_link.parent() else {
                continue;
            };
            let Some(new_name) = new_link.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            let Some(stem) = new_name.strip_suffix(&format!("-{suffix}")) else {
                continue;
            };
            let old_path = parent.join(format!("{stem}.{suffix}"));
            if !old_path.is_symlink() {
                continue;
            }
            // Only replace symlinks that point into the Nix store.  Relative
            // redirect symlinks created by a previous run of this function
            // already point to the correct dash-separator name and must not be
            // deleted and recreated on every build.
            let points_to_store = std::fs::read_link(&old_path)
                .ok()
                .and_then(|t| t.into_os_string().into_string().ok())
                .is_some_and(|t| t.starts_with("/nix/store/"));
            if !points_to_store {
                continue;
            }
            if let Err(e) = std::fs::remove_file(&old_path) {
                debug!(path=?old_path, error=%e, "failed to remove legacy environment link");
                continue;
            }
            if new_link.is_symlink()
                && let Err(e) = std::os::unix::fs::symlink(new_name, &old_path)
            {
                debug!(
                    path=?old_path,
                    target=new_name,
                    error=%e,
                    "failed to create legacy compatibility link"
                );
            }
        }
    }

    /// Returns the built environment path for an activation mode.
    pub fn for_mode(self, mode: &ActivateMode) -> RenderedEnvironmentLink {
        match mode {
            ActivateMode::Dev => self.dev,
            ActivateMode::Run => self.run,
        }
    }
}

/// A pointer to an environment, either managed or path.
/// This is used to determine the type of an environment at a given path.
/// See [EnvJson::read_from].
#[derive(
    Clone, Debug, Serialize, Deserialize, PartialEq, Eq, PartialOrd, Ord, derive_more::From,
)]
#[serde(untagged)]
#[cfg_attr(test, derive(proptest_derive::Arbitrary))]
pub enum EnvironmentPointer {
    /// Identifies an environment whose source of truth lies outside of the project itself
    Managed(ManagedPointer),
    /// Identifies an environment whose source of truth lies inside the project
    Path(PathPointer),
}

/// The identifier for a project environment.
///
/// This is serialized to `env.json` inside the `.flox` directory
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, PartialOrd, Ord)]
#[cfg_attr(test, derive(proptest_derive::Arbitrary))]
pub struct PathPointer {
    pub name: EnvironmentName,
    version: Version<1>,
}

impl PathPointer {
    /// Create a new [PathPointer] with the given name.
    pub fn new(name: EnvironmentName) -> Self {
        Self {
            name,
            version: Version::<1>,
        }
    }
}

/// The identifier for an environment that's defined outside of the project itself, and
/// points to an environment owner and the name of the environment.
///
/// This is serialized to an `env.json` inside the `.flox` directory.
#[derive(Debug, Serialize, Clone, Deserialize, PartialEq, Eq, PartialOrd, Ord)]
#[cfg_attr(test, derive(proptest_derive::Arbitrary))]
pub struct ManagedPointer {
    pub owner: EnvironmentOwner,
    pub name: EnvironmentName,
    #[serde(rename = "floxhub_url")]
    #[cfg_attr(
        test,
        proptest(value = "flox_core::floxhub::DEFAULT_FLOXHUB_URL.clone()")
    )]
    pub floxhub_base_url: Url,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, proptest(value = "None"))]
    pub floxhub_git_url_override: Option<Url>,
    version: Version<1>,
}

impl ManagedPointer {
    /// Create a new [ManagedPointer] with the given owner and name.
    pub fn new(owner: EnvironmentOwner, name: EnvironmentName, floxhub: &Floxhub) -> Self {
        Self {
            name,
            owner,
            floxhub_base_url: floxhub.base_url().clone(),
            floxhub_git_url_override: floxhub.git_url_override().cloned(),
            version: Version::<1>,
        }
    }

    /// URL for the environment on FloxHub.
    pub fn floxhub_url(&self) -> Result<Url, ParseError> {
        self.floxhub_base_url
            .join(&format!("{}/{}", self.owner, self.name))
    }
}

impl From<ManagedPointer> for RemoteEnvironmentRef {
    fn from(pointer: ManagedPointer) -> Self {
        RemoteEnvironmentRef::from_parts(pointer.owner, pointer.name)
    }
}

/// The full contents of `env.json`: the environment pointer plus `env_id`
/// as a sibling field, kept off the pointer types so their equality and
/// ordering stay derived. Versions predating `env_id` tolerate it on read
/// but drop it when they rewrite the file.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct EnvJson {
    #[serde(flatten)]
    pub pointer: EnvironmentPointer,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_env_id"
    )]
    pub env_id: Option<Uuid>,
}

/// Read `env_id`, treating an unparseable value as absent. Opening an
/// environment goes through [EnvJson], so a corrupted id must degrade to
/// "no id" rather than making the environment unopenable.
fn deserialize_env_id<'de, D>(deserializer: D) -> Result<Option<Uuid>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let raw = Option::<serde_json::Value>::deserialize(deserializer)?;
    Ok(raw
        .as_ref()
        .and_then(serde_json::Value::as_str)
        .and_then(|id| Uuid::try_parse(id).ok()))
}

impl EnvJson {
    /// Read the full `env.json` from a `.flox` directory. Callers that treat
    /// a missing or malformed file as "no data" rather than an error can
    /// discard the error with `ok()`.
    pub fn read_from(dot_flox_path: impl AsRef<Path>) -> Result<Self, EnvironmentError> {
        let path = dot_flox_path.as_ref().join(ENVIRONMENT_POINTER_FILENAME);
        let contents = fs::read_to_string(&path).map_err(|err| match err.kind() {
            io::ErrorKind::NotFound => {
                debug!(path = traceable_path(&path), "couldn't find env.json");
                EnvironmentError::EnvPointerNotFound
            },
            _ => EnvironmentError::ReadEnvironmentMetadata(err),
        })?;
        serde_json::from_str(&contents).map_err(EnvironmentError::ParseEnvJson)
    }

    /// Serialize to the on-disk representation of `env.json`. Without an
    /// `env_id` the output is byte-identical to serializing the bare
    /// pointer, so files written before the field existed are unchanged.
    pub fn to_pretty_string(&self) -> Result<String, serde_json::Error> {
        serialize_json_with_newline(self)
    }

    /// Rewrite an existing `<dot_flox>/env.json` atomically, keeping its
    /// permissions so a shared checkout stays readable by other users, and
    /// carrying over any top-level fields a newer flox may have written that
    /// this version does not model.
    ///
    /// Nothing serializes a `read_from`/`write_to` pair against concurrent
    /// writers: a rewrite landing in between is lost. That needs two
    /// simultaneous flox invocations in one directory.
    pub fn write_to(&self, dot_flox_path: impl AsRef<Path>) -> Result<(), EnvironmentError> {
        let path = dot_flox_path.as_ref().join(ENVIRONMENT_POINTER_FILENAME);
        // Rewrites only. Creating the file here would give it the tempfile's
        // owner-only mode rather than one derived from the umask, so the
        // permissions to keep are always read off the file being replaced.
        let permissions = fs::metadata(&path)
            .map_err(|_| EnvironmentError::EnvPointerNotFound)?
            .permissions();
        let contents = self
            .serialize_merging(fs::read_to_string(&path).ok().as_deref())
            .map_err(EnvironmentError::SerializeEnvJson)?;
        write_atomically_with_permissions(&path, contents, Some(permissions))
            .map_err(|e| EnvironmentError::WriteEnvJson(Box::new(e)))?;
        Ok(())
    }

    /// Serialize for disk, re-attaching any field of `existing` that this
    /// version does not model so a newer flox's additions survive the
    /// rewrite. Merging goes through [serde_json::Value], whose map sorts
    /// keys, so it is used only when there is something to carry over —
    /// otherwise the field order of [Self::to_pretty_string] is kept.
    fn serialize_merging(&self, existing: Option<&str>) -> Result<String, serde_json::Error> {
        let unmodeled = existing
            .and_then(Self::unmodeled_fields)
            .unwrap_or_default();
        if unmodeled.is_empty() {
            return self.to_pretty_string();
        }
        let mut value = serde_json::to_value(self)?;
        if let serde_json::Value::Object(fields) = &mut value {
            // Only fill gaps: what this version writes stays authoritative,
            // so e.g. an `env_id: null` on disk cannot clobber a real id.
            for (field, carried) in unmodeled {
                fields.entry(field).or_insert(carried);
            }
        }
        serialize_json_with_newline(&value)
    }

    /// The top-level fields of `contents` that [EnvJson] does not round-trip.
    /// `None` when the file cannot be parsed, in which case it is replaced
    /// rather than merged.
    fn unmodeled_fields(contents: &str) -> Option<serde_json::Map<String, serde_json::Value>> {
        let on_disk: serde_json::Map<String, serde_json::Value> =
            serde_json::from_str(contents).ok()?;
        let modeled = serde_json::to_value(serde_json::from_str::<Self>(contents).ok()?).ok()?;
        let modeled = modeled.as_object()?;
        // Fields this type owns but did not serialize (an absent or corrupt
        // `env_id`) are omitted deliberately and must not be carried back.
        const OWNED_WHEN_ABSENT: &[&str] = &["env_id", "floxhub_git_url_override"];
        Some(
            on_disk
                .into_iter()
                .filter(|(field, _)| {
                    !modeled.contains_key(field) && !OWNED_WHEN_ABSENT.contains(&field.as_str())
                })
                .collect(),
        )
    }
}

impl EnvironmentPointer {
    pub fn name(&self) -> &EnvironmentName {
        match self {
            EnvironmentPointer::Managed(pointer) => &pointer.name,
            EnvironmentPointer::Path(pointer) => &pointer.name,
        }
    }

    pub fn owner(&self) -> Option<&EnvironmentOwner> {
        match self {
            EnvironmentPointer::Managed(pointer) => Some(&pointer.owner),
            EnvironmentPointer::Path(_) => None,
        }
    }
}

/// Represents a `.flox` directory that contains an `env.json`.
///
/// A [DotFlox] represents a fully qualified reference to open
/// either a [PathEnvironment] or [ManagedEnvironment].
/// It is additionally used to provide more precise targets for the interactive
/// selection of environments.
///
/// However, this type does not perform any validation of the referenced environment.
/// Opening the environment with [ManagedEnvironment::open] or
/// [PathEnvironment::open], could still fail.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Eq, PartialOrd, Ord)]
pub struct DotFlox {
    pub path: PathBuf,
    pub pointer: EnvironmentPointer,
}

impl DotFlox {
    /// Open `<parent_path>/.flox` as a [DotFlox] directory
    ///
    /// This method attempts to find a `.flox` directory in the specified parent path,
    /// and open it as a [DotFlox] directory.
    /// If the directory is not found, an [EnvironmentError::DotFloxNotFound] is returned.
    pub fn open_in(parent_path: impl AsRef<Path>) -> Result<Self, EnvironmentError> {
        let dot_flox_path = parent_path.as_ref().join(DOT_FLOX);
        let dot_flox_path = CanonicalPath::new(&dot_flox_path)
            .map_err(|_| EnvironmentError::DotFloxNotFound(dot_flox_path))?;

        let pointer = EnvJson::read_from(&dot_flox_path)?.pointer;

        Ok(Self {
            path: dot_flox_path.to_path_buf(),
            pointer,
        })
    }
}

/// An environment descriptor of an environment that can be (re)opened,
/// i.e. to install packages into it.
///
/// Unlike [ConcreteEnvironment], this type does not hold a concrete instance any environment,
/// but rather fully qualified metadata to create an instance from.
///
/// * for [PathEnvironment] and [ManagedEnvironment] that's the path to their `.flox` and `.flox/env.json`
/// * for [RemoteEnvironment] that's the [ManagedPointer] to the remote environment
///
/// Serialized as is into [FLOX_ACTIVE_ENVIRONMENTS_VAR] to be able to reopen environments.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, PartialOrd, Ord)]
#[serde(tag = "type")]
#[serde(rename_all = "kebab-case")]
pub enum UninitializedEnvironment {
    /// Container for "local" environments pointed to by [DotFlox]
    DotFlox(DotFlox),
    /// Container for [RemoteEnvironment]
    Remote(ManagedPointer),
}

impl UninitializedEnvironment {
    pub fn from_concrete_environment(env: &ConcreteEnvironment) -> Self {
        match env {
            ConcreteEnvironment::Path(path_env) => {
                let pointer = path_env.pointer.clone().into();
                Self::DotFlox(DotFlox {
                    path: path_env.path.to_path_buf(),
                    pointer,
                })
            },
            ConcreteEnvironment::Managed(managed_env) => {
                let pointer = managed_env.pointer().clone().into();
                Self::DotFlox(DotFlox {
                    path: managed_env.dot_flox_path().to_path_buf(),
                    pointer,
                })
            },
            ConcreteEnvironment::Remote(remote_env) => {
                let env_ref = remote_env.pointer().clone();
                Self::Remote(env_ref)
            },
        }
    }

    /// Open the contained environment and return a [ConcreteEnvironment]
    ///
    /// This function will fail if the contained environment is not available or invalid
    pub fn into_concrete_environment(
        self,
        flox: &Flox,
        generation: Option<GenerationId>,
    ) -> Result<ConcreteEnvironment, EnvironmentError> {
        match self {
            UninitializedEnvironment::DotFlox(dot_flox) => {
                let dot_flox_path = CanonicalPath::new(dot_flox.path)
                    .map_err(|err| EnvironmentError::DotFloxNotFound(err.path))?;

                let env = match dot_flox.pointer {
                    EnvironmentPointer::Path(path_pointer) => {
                        if generation.is_some() {
                            return Err(EnvironmentError::Generations(
                                GenerationsError::UnsupportedEnvironment(
                                    path_pointer.name.to_string(),
                                ),
                            ));
                        }
                        debug!("detected concrete environment type: path");
                        ConcreteEnvironment::Path(PathEnvironment::open(
                            flox,
                            path_pointer,
                            dot_flox_path,
                        )?)
                    },
                    EnvironmentPointer::Managed(managed_pointer) => {
                        debug!("detected concrete environment type: managed");
                        let env = ManagedEnvironment::open(
                            flox,
                            managed_pointer,
                            dot_flox_path,
                            generation,
                        )?;
                        ConcreteEnvironment::Managed(env)
                    },
                };
                Ok(env)
            },
            UninitializedEnvironment::Remote(pointer) => {
                let env = RemoteEnvironment::new(flox, pointer, generation)?;
                Ok(ConcreteEnvironment::Remote(env))
            },
        }
    }

    pub fn pointer(&self) -> EnvironmentPointer {
        match self {
            UninitializedEnvironment::DotFlox(DotFlox { pointer, .. }) => pointer.clone(),
            UninitializedEnvironment::Remote(pointer) => {
                EnvironmentPointer::Managed(pointer.clone())
            },
        }
    }

    /// The name of the environment
    pub fn name(&self) -> &EnvironmentName {
        match self {
            UninitializedEnvironment::DotFlox(DotFlox { pointer, .. }) => pointer.name(),
            UninitializedEnvironment::Remote(pointer) => &pointer.name,
        }
    }

    /// Returns the path to the environment if it isn't remote
    pub fn path(&self) -> Option<&Path> {
        match self {
            UninitializedEnvironment::DotFlox(DotFlox { path, .. }) => Some(path),
            UninitializedEnvironment::Remote(_) => None,
        }
    }

    /// If the environment is managed, returns its owner
    pub fn owner_if_managed(&self) -> Option<&EnvironmentOwner> {
        match self {
            UninitializedEnvironment::DotFlox(DotFlox {
                path: _,
                pointer: EnvironmentPointer::Managed(pointer),
            }) => Some(&pointer.owner),
            _ => None,
        }
    }

    /// Returns true if the environment is a path environment
    #[allow(dead_code)]
    pub fn is_path_env(&self) -> bool {
        matches!(
            self,
            UninitializedEnvironment::DotFlox(DotFlox {
                path: _,
                pointer: EnvironmentPointer::Path(_)
            })
        )
    }

    /// If the environment is remote, returns its owner
    pub fn owner_if_remote(&self) -> Option<&EnvironmentOwner> {
        match self {
            UninitializedEnvironment::DotFlox(_) => None,
            UninitializedEnvironment::Remote(pointer) => Some(&pointer.owner),
        }
    }

    /// The environment description when displayed in a prompt
    // TODO: we use this for activate errors in Bash since it doesn't have
    // quotes whereas we use message_description for activate errors in Rust.
    pub fn bare_description(&self) -> String {
        if let Some(owner) = self.owner_if_remote() {
            format!("{}/{} (local)", owner, self.name())
        } else if let Some(owner) = self.owner_if_managed() {
            format!("{}/{}", owner, self.name())
        } else {
            format!("{}", self.name())
        }
    }

    /// Read this environment's manifest by locating it on disk and
    /// migrating it against no lockfile, without opening the environment.
    ///
    /// This is a hack: the honest way to read a description is
    /// [`UninitializedEnvironment::into_concrete_environment`] followed by
    /// a per-type accessor, matching how `envs.rs` already dispatches on
    /// [`ConcreteEnvironment`] for `delete`/`edit`/`build`. That path
    /// forks a `git` subprocess and takes a per-owner floxmeta lock
    /// (`acquire_floxmeta_lock`) for every managed or remote environment.
    /// Listing ~13 environments (~10 managed/remote), hyperfine (release,
    /// 50 runs) measured 19.9ms for this shortcut against 129.5ms for
    /// opening each one -- 6.5x, almost entirely system time (6.8ms vs
    /// 75.5ms: process spawns and locking, not the network, since neither
    /// path fetches). A dimmed preview line under each row doesn't
    /// justify paying that on every `flox envs`.
    ///
    /// Reading only `DotFlox` paths and skipping cached remotes measured
    /// 20.3ms in the same run, so the `Remote` branch below -- an
    /// `is_cached` check plus a manifest read for rows a path-only
    /// lookup skips -- costs nothing measurable.
    ///
    /// Traded away: a managed environment pinned to a generation would
    /// read its checkout instead of that generation. Unreachable today --
    /// `ManagedPointer` (`mod.rs:474`) has no generation field, and
    /// `get_registered_environments` only ever builds `DotFlox` pointers.
    ///
    /// `None` on any failure to read or migrate the manifest -- a listing
    /// must keep listing an environment whose manifest it can't read.
    pub fn migrated_manifest_without_lockfile(&self, flox: &Flox) -> Option<Manifest<Migrated>> {
        let manifest_path = match self {
            // A managed environment reaches this variant too: it's only in
            // the registry because it was pulled to a directory, and that
            // pull is what populated this same `.flox/env` checkout.
            UninitializedEnvironment::DotFlox(DotFlox { path, .. }) => {
                path.join(ENV_DIR_NAME).join(MANIFEST_FILENAME)
            },
            UninitializedEnvironment::Remote(pointer) => {
                if !RemoteEnvironment::is_cached(flox, pointer) {
                    return None;
                }
                RemoteEnvironment::checkout_path(flox, pointer)
                    .join(DOT_FLOX)
                    .join(ENV_DIR_NAME)
                    .join(MANIFEST_FILENAME)
            },
        };

        Manifest::read_typed(manifest_path).ok()?.migrate(None).ok()
    }
}

#[derive(Debug, Error, strum::IntoStaticStr)]
#[strum(serialize_all = "snake_case", prefix = "environment.")]
pub enum EnvironmentError {
    // todo: candidate for impl specific error
    // * only path and managed env are defined in .flox
    // region: path env open
    /// The `.flox` directory was not found
    /// This error is thrown by calling [DotFlox::open_default_in]
    /// and callers in the `flox` crate if the `.flox` directory is not found.
    ///
    /// The error contains the path to the expected `.flox` directory,
    /// **including** the final `.flox` component.
    ///
    /// The [Display] implementation of this error displays the path to the parent directory.
    /// As for all practical purposes, we assume the final component to be `.flox`
    /// and communicate the parent directory to user when mentioning environment paths.
    #[error(
        "Did not find an environment in '{}'",
       .0.parent().map(PathBuf::from).as_ref().unwrap_or(.0).display()
    )]
    DotFloxNotFound(PathBuf),

    #[error("could not locate the manifest for this environment")]
    ManifestNotFound,

    // endregion
    #[error(transparent)]
    ManifestError(#[from] ManifestError),
    #[error(transparent)]
    InstallOrUninstall(#[from] InstallOrUninstallError),
    #[error(transparent)]
    Lockfile(#[from] LockfileError),
    #[error(transparent)]
    ManifestInit(#[from] ManifestInitError),

    // todo: candidate for impl specific error
    // * only path env implements init
    // region: path env init
    // todo: split up
    // * three distinct errors map to this
    #[error("could not initialize environment")]
    InitEnv(#[source] std::io::Error),
    /// .flox exists but .flox/env does not
    #[error("could not find environment definition directory")]
    EnvDirNotFound,
    #[error("could not find environment pointer file")]
    EnvPointerNotFound,
    #[error("an environment already exists at {0:?}")]
    EnvironmentExists(PathBuf),
    #[error("could not write .gitignore file")]
    WriteGitignore(#[source] std::io::Error),
    #[error("could not write .gitattributes file")]
    WriteGitattributes(#[source] std::io::Error),
    // endregion

    // todo: move pointer related errors somewhere else?
    // * not relevant to environment _instances_
    // region: pointer
    #[error("could not read env.json file")]
    ReadEnvironmentMetadata(#[source] std::io::Error),
    #[error("Failed parsing contents of env.json file")]
    ParseEnvJson(#[source] serde_json::Error),
    #[error("Failed serializing contents of env.json file")]
    SerializeEnvJson(#[source] serde_json::Error),
    #[error("Failed to write env.json file")]
    WriteEnvJson(Box<dyn std::error::Error + Send + Sync>),
    // endregion

    // region: find_dot_flox
    // todo: extract and reuse in other places where we need to canonicalize a path
    #[error(transparent)]
    StartDiscoveryDir(CanonicalizeError),

    // todo: reword?
    // * only occurs if "`.flox`" is `/`
    #[error("invalid internal state; couldn't remove last element from path: {0}")]
    InvalidPath(PathBuf),

    #[error("invalid .flox directory at {path}")]
    InvalidDotFlox {
        path: PathBuf,
        #[source]
        source: Box<dyn std::error::Error + Send + Sync>,
    },

    #[error("error checking if in a git repo")]
    DiscoverGitDirectory(#[source] GitCommandDiscoverError),
    // endregion
    #[error(transparent)]
    Core(#[from] CoreEnvironmentError),

    #[error(transparent)]
    ManagedEnvironment(#[from] ManagedEnvironmentError),

    #[error(transparent)]
    RemoteEnvironment(#[from] RemoteEnvironmentError),

    #[error(transparent)]
    Generations(#[from] GenerationsError),

    #[error("could not delete environment")]
    DeleteEnvironment(#[source] std::io::Error),

    #[error("could not read manifest")]
    ReadManifest(#[source] std::io::Error),
    #[error("couldn't write manifest")]
    WriteManifest(#[source] std::io::Error),

    #[error("failed to create GC roots directory")]
    CreateGcRootDir(#[source] std::io::Error),

    #[error("failed to create cache directory")]
    CreateCacheDir(#[source] std::io::Error),

    #[error("failed to create log directory")]
    CreateLogDir(#[source] std::io::Error),

    #[error("could not create temporary directory")]
    CreateTempDir(#[source] std::io::Error),

    #[error("could not get current directory")]
    GetCurrentDir(#[source] std::io::Error),

    #[error("failed to get canonical path for '.flox' directory")]
    CanonicalDotFlox(#[source] CanonicalizeError),

    #[error("failed to access the environment registry")]
    Registry(#[from] EnvRegistryError),

    #[error(transparent)]
    LockedManifest(ResolveError),

    #[error(transparent)]
    Canonicalize(CanonicalizeError),

    #[error("could not create services socket directory")]
    CreateServicesSocketDirectory(#[source] std::io::Error),

    #[error("path for services socket is too long: {0}")]
    ServicesSocketPathTooLong(PathBuf),

    #[error("corrupt environment; environment does not have a lockfile")]
    MissingLockfile,

    /// An error flox edit can recover from
    #[error(transparent)]
    Recoverable(RecoverableMergeError),

    #[error("authentication error")]
    Auth(#[source] AuthError),

    #[error("{0}")]
    EditWithUnsupportedFeature(String),
}

#[derive(Debug, thiserror::Error)]
pub enum UpgradeError {
    #[error(transparent)]
    PkgNotFound(#[from] ManifestError),
    #[error("'{pkg}' is a package in the group '{group}' with multiple packages")]
    NonEmptyNamedGroup { pkg: String, group: String },
}

#[derive(Debug, thiserror::Error)]
pub enum InstallOrUninstallError {
    #[error(transparent)]
    ManifestError(#[from] ManifestError),
    #[error(
        "Cannot remove included package '{0}'\n\
         Remove the package from environment '{1}' and then run 'flox include upgrade'"
    )]
    PackageOnlyIncluded(String, String),

    #[error("'{0}' was not found in Lockfile")]
    PackageInManifestNotInLockfile(String),

    #[error("'{1}' does not have an output '{0}'")]
    InvalidOutputForPackage(String, String),
}

/// Open an environment defined in `path` that has a `.flox` within.
pub fn open_path(
    flox: &Flox,
    path: impl AsRef<Path>,
    generation: Option<GenerationId>,
) -> Result<ConcreteEnvironment, EnvironmentError> {
    DotFlox::open_in(path)
        .map(UninitializedEnvironment::DotFlox)?
        .into_concrete_environment(flox, generation)
}

/// Copy a whole directory recursively ignoring the original permissions
///
/// We need this because:
/// 1. Sometimes we need to copy from the Nix store
/// 2. fs_extra::dir::copy doesn't handle symlinks.
///    See: https://github.com/webdesus/fs_extra/issues/61
pub(crate) fn copy_dir_recursive(
    from: impl AsRef<Path>,
    to: impl AsRef<Path>,
    keep_permissions: bool,
) -> Result<(), std::io::Error> {
    if !to.as_ref().exists() {
        std::fs::create_dir(&to)?;
    }
    for entry in WalkDir::new(&from).into_iter().skip(1) {
        let entry = entry?;
        let new_path = to.as_ref().join(
            entry
                .path()
                .strip_prefix(&from)
                .map_err(std::io::Error::other)?,
        );
        match entry.file_type() {
            file_type if file_type.is_dir() => {
                std::fs::create_dir(new_path)?;
            },
            file_type if file_type.is_symlink() => {
                let target = std::fs::read_link(entry.path())?;
                // If target is a relative symlink, this will potentially orphan
                // it. But we're assuming it's absolute since we only copy links
                // to the Nix store.
                std::os::unix::fs::symlink(target, &new_path)?;
                // TODO handle permissions
            },
            _ => {
                if keep_permissions {
                    fs::copy(entry.path(), &new_path)?;
                } else {
                    copy_file_without_permissions(entry.path(), &new_path)
                        .map_err(std::io::Error::other)?;
                }
            },
        }
    }
    Ok(())
}

/// Searches for a `.flox` directory and attempts to parse env.json
///
/// The search first looks whether the current directory contains a `.flox` directory.
/// If not, it checks if the current directory is contained by a git repo,
/// and if it is, it searches upwards, stopping at the repo toplevel.
pub fn find_dot_flox(initial_dir: &Path) -> Result<Option<DotFlox>, EnvironmentError> {
    let path = CanonicalPath::new(initial_dir).map_err(EnvironmentError::StartDiscoveryDir)?;

    let tentative_dot_flox = path.join(DOT_FLOX);
    debug!(
        "looking for .flox: starting_path={}",
        tentative_dot_flox.display()
    );
    // Look for an immediate child named `.flox`
    if tentative_dot_flox.exists() {
        let pointer = DotFlox::open_in(&path).map_err(|err| EnvironmentError::InvalidDotFlox {
            path: tentative_dot_flox.clone(),
            source: Box::new(err),
        })?;
        debug!(".flox found: path={}", tentative_dot_flox.display());
        return Ok(Some(pointer));
    }

    // Check if we're in a git repo.
    let toplevel = match GitCommandProvider::discover(&path) {
        Ok(repo) if repo.workdir().is_some() => repo.workdir().unwrap().to_owned(),
        Ok(_) => return Ok(None),
        // Assume we're not in a git repo.
        // TODO: could not_found() correspond to some other error?
        Err(e) if e.not_found() => return Ok(None),
        Err(e) => Err(EnvironmentError::DiscoverGitDirectory(e))?,
    };

    // We already checked the immediate child.
    for ancestor in path.ancestors().skip(1) {
        // If we're above the git repo, return None.
        // ancestor and toplevel have both been canonicalized.
        if !ancestor.starts_with(&toplevel) {
            debug!("git boundary reached: path={}", ancestor.display());
            return Ok(None);
        }
        let tentative_dot_flox = ancestor.join(DOT_FLOX);
        debug!("looking for .flox: path={}", tentative_dot_flox.display());

        if tentative_dot_flox.exists() {
            let pointer =
                DotFlox::open_in(ancestor).map_err(|err| EnvironmentError::InvalidDotFlox {
                    path: ancestor.to_path_buf(),
                    source: Box::new(err),
                })?;
            debug!(".flox found: path={}", tentative_dot_flox.display());
            return Ok(Some(pointer));
        }
    }
    Ok(None)
}

/// Searches for all `.flox` directories from `initial_dir` up to the
/// filesystem root, for auto-activation.
///
/// Unlike [`find_dot_flox`] the search does not stop at a git repository
/// boundary: auto-activation should see every environment an interactive
/// shell is "inside", regardless of how the directories are version
/// controlled.
///
/// A `.flox` directory that cannot be parsed is skipped with a debug log
/// rather than failing discovery, so one broken environment can't break every
/// shell prompt.
///
/// Environments are returned outermost-first (closest to the filesystem root
/// first), which is the order they should be activated in so that the
/// innermost environment ends up on top of the activation stack.
pub fn find_all_dot_flox(initial_dir: &Path) -> Result<Vec<DotFlox>, EnvironmentError> {
    let path = CanonicalPath::new(initial_dir).map_err(EnvironmentError::StartDiscoveryDir)?;

    let mut found = Vec::new();
    for ancestor in path.ancestors() {
        let tentative_dot_flox = ancestor.join(DOT_FLOX);
        if !tentative_dot_flox.exists() {
            continue;
        }
        match DotFlox::open_in(ancestor) {
            Ok(dot_flox) => found.push(dot_flox),
            Err(err) => debug!(
                path = traceable_path(&tentative_dot_flox),
                %err,
                "skipping invalid .flox during auto-activation discovery"
            ),
        }
    }
    // `ancestors()` yields innermost-first; activation order is outermost-first.
    found.reverse();
    Ok(found)
}

/// Return a path to the services socket given a unique identifier
///
/// Socket paths cannot exceed 104 characters on macOS
/// - TMPDIR will often have a long path, e.g.
///   /var/folders/8q/spckhr654cv4xrcv0fxsrlvc0000gn/T/nix-shell.vfDA8u
/// - /var/run is not writeable
///
/// So we use `flox.cache_dir.join("run")` which is typically
/// `~/.cache/flox/run`
///
/// On Linux use XDG_RUNTIME_DIR per
/// https://specifications.freedesktop.org/basedir-spec/basedir-spec-latest.html
/// If unset, fall back to cache_dir like for macOS.
fn services_socket_path(id: &str, flox: &Flox) -> Result<PathBuf, EnvironmentError> {
    if let Ok(path) = std::env::var(FLOX_SERVICES_SOCKET_OVERRIDE_VAR) {
        return Ok(PathBuf::from(path));
    }

    let runtime_dir = &flox.runtime_dir;

    #[cfg(target_os = "macos")]
    let max_length = 104;
    #[cfg(target_os = "linux")]
    // 108 minus a null character
    let max_length = 107;

    let socket_path = runtime_dir.join(format!("flox.{}.sock", id));

    if socket_path.as_os_str().len() > max_length {
        return Err(EnvironmentError::ServicesSocketPathTooLong(socket_path));
    }

    std::fs::create_dir_all(runtime_dir)
        .map_err(EnvironmentError::CreateServicesSocketDirectory)?;

    Ok(socket_path)
}

/// Creates the `.gitignore` file in the `.flox` directory that prevents logs and cache
/// files from being tracked by git.
pub fn create_dot_flox_gitignore(dot_flox_path: impl AsRef<Path>) -> Result<(), EnvironmentError> {
    let dot_flox_path = dot_flox_path.as_ref();
    let gitignore_path = dot_flox_path.join(".gitignore");
    debug!(path = ?gitignore_path, "creating .flox/.gitignore");
    fs::write(gitignore_path, formatdoc! {"
        {GCROOTS_DIR_NAME}/
        {CACHE_DIR_NAME}/
        {LIB_DIR_NAME}/
        {LOG_DIR_NAME}/
        !{ENV_DIR_NAME}/
        "})
    .map_err(EnvironmentError::WriteGitignore)?;
    Ok(())
}

#[cfg(test)]
mod test {
    use std::str::FromStr;
    use std::sync::LazyLock;
    use std::time::Duration;

    use flox_core::floxhub::DEFAULT_FLOXHUB_URL;
    use flox_manifest::interfaces::AsLatestSchema;
    use flox_manifest::test_helpers::with_latest_schema;
    use pretty_assertions::assert_eq;

    use super::*;
    use crate::flox::test_helpers::flox_instance;
    use crate::models::environment::path_environment::test_helpers::new_path_environment;
    use crate::providers::git::GitProvider;

    const MANAGED_ENV_JSON: &'_ str = r#"{
        "name": "name",
        "owner": "owner",
        "floxhub_url": "https://hub.flox.dev/",
        "version": 1
    }"#;

    const PATH_ENV_JSON: &'_ str = r#"{
        "name": "name",
        "version": 1
    }"#;

    const PATH_ENV_JSON_WITH_ENV_ID: &'_ str = r#"{
        "name": "name",
        "version": 1,
        "env_id": "0f836d5e-6ff8-4de9-a37a-27b8a3f152b2"
    }"#;

    static MANAGED_ENV_POINTER: LazyLock<EnvironmentPointer> = LazyLock::new(|| {
        EnvironmentPointer::Managed(ManagedPointer {
            name: EnvironmentName::from_str("name").unwrap(),
            owner: EnvironmentOwner::from_str("owner").unwrap(),
            floxhub_base_url: DEFAULT_FLOXHUB_URL.clone(),
            floxhub_git_url_override: None,
            version: Version::<1> {},
        })
    });

    #[test]
    fn serializes_managed_environment_pointer() {
        let managed_pointer = EnvironmentPointer::Managed(ManagedPointer {
            name: EnvironmentName::from_str("name").unwrap(),
            owner: EnvironmentOwner::from_str("owner").unwrap(),
            floxhub_base_url: DEFAULT_FLOXHUB_URL.clone(),
            floxhub_git_url_override: None,
            version: Version::<1> {},
        });

        let json = serde_json::to_string(&managed_pointer).unwrap();
        // Convert both to `serde_json::Value` to test equality without worrying about whitespace
        let roundtrip_value: serde_json::Value = serde_json::from_str(&json).unwrap();
        let example_value: serde_json::Value = serde_json::from_str(MANAGED_ENV_JSON).unwrap();
        assert_eq!(roundtrip_value, example_value);
    }

    #[test]
    fn deserializes_managed_environment_pointer() {
        let managed_pointer: EnvironmentPointer = serde_json::from_str(MANAGED_ENV_JSON).unwrap();
        assert_eq!(managed_pointer, *MANAGED_ENV_POINTER);
    }

    #[test]
    fn serializes_path_environment_pointer() {
        let path_pointer = EnvironmentPointer::Path(PathPointer {
            name: EnvironmentName::from_str("name").unwrap(),
            version: Version::<1> {},
        });

        let json = serde_json::to_string(&path_pointer).unwrap();
        // Convert both to `serde_json::Value` to test equality without worrying about whitespace
        let roundtrip_value: serde_json::Value = serde_json::from_str(&json).unwrap();
        let example_value: serde_json::Value = serde_json::from_str(PATH_ENV_JSON).unwrap();
        assert_eq!(roundtrip_value, example_value);
    }

    #[test]
    fn deserializes_path_environment_pointer() {
        let path_pointer: EnvironmentPointer = serde_json::from_str(PATH_ENV_JSON).unwrap();
        assert_eq!(
            path_pointer,
            EnvironmentPointer::Path(PathPointer {
                name: EnvironmentName::from_str("name").unwrap(),
                version: Version::<1> {},
            })
        );
    }

    #[test]
    fn env_json_without_env_id_field_parses_as_absent() {
        let env_json: EnvJson = serde_json::from_str(PATH_ENV_JSON).unwrap();
        assert_eq!(env_json, EnvJson {
            pointer: EnvironmentPointer::Path(PathPointer {
                name: EnvironmentName::from_str("name").unwrap(),
                version: Version::<1> {},
            }),
            env_id: None,
        });
    }

    #[test]
    fn env_json_parses_managed_pointer() {
        let env_json: EnvJson = serde_json::from_str(MANAGED_ENV_JSON).unwrap();
        assert_eq!(env_json, EnvJson {
            pointer: MANAGED_ENV_POINTER.clone(),
            env_id: None,
        });
    }

    #[test]
    fn env_json_round_trips_env_id() {
        let env_json: EnvJson = serde_json::from_str(PATH_ENV_JSON_WITH_ENV_ID).unwrap();
        assert_eq!(env_json, EnvJson {
            pointer: EnvironmentPointer::Path(PathPointer {
                name: EnvironmentName::from_str("name").unwrap(),
                version: Version::<1> {},
            }),
            env_id: Some(Uuid::from_str("0f836d5e-6ff8-4de9-a37a-27b8a3f152b2").unwrap()),
        });

        let serialized: serde_json::Value =
            serde_json::from_str(&serde_json::to_string(&env_json).unwrap()).unwrap();
        let expected: serde_json::Value = serde_json::from_str(PATH_ENV_JSON_WITH_ENV_ID).unwrap();
        assert_eq!(serialized, expected);
    }

    #[test]
    fn env_json_without_env_id_serializes_identically_to_bare_managed_pointer() {
        let mut bare_pointer_content = serde_json::to_string_pretty(&*MANAGED_ENV_POINTER).unwrap();
        bare_pointer_content.push('\n');

        let env_json = EnvJson {
            pointer: MANAGED_ENV_POINTER.clone(),
            env_id: None,
        };
        assert_eq!(env_json.to_pretty_string().unwrap(), bare_pointer_content);
    }

    #[test]
    fn write_to_preserves_fields_this_version_does_not_model() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(ENVIRONMENT_POINTER_FILENAME);
        std::fs::write(
            &path,
            r#"{
            "name": "name",
            "version": 1,
            "env_id": "0f836d5e-6ff8-4de9-a37a-27b8a3f152b2",
            "forked_from": "abc",
            "future_table": {"nested": [1, 2]}
        }"#,
        )
        .unwrap();

        let mut env_json = EnvJson::read_from(dir.path()).unwrap();
        env_json.pointer = EnvironmentPointer::Path(PathPointer::new(
            EnvironmentName::from_str("renamed").unwrap(),
        ));
        env_json.write_to(dir.path()).unwrap();

        let written: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(written["name"], "renamed", "modeled fields are rewritten");
        assert_eq!(written["forked_from"], "abc", "unmodeled scalar survives");
        assert_eq!(
            written["future_table"],
            serde_json::json!({"nested": [1, 2]}),
            "unmodeled nested value survives"
        );
    }

    #[test]
    fn write_to_does_not_let_a_null_field_overwrite_a_real_value() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(ENVIRONMENT_POINTER_FILENAME);
        // `env_id: null` parses as absent, so it is not a modeled field on
        // disk; it must not clobber the id being written.
        std::fs::write(&path, r#"{"name": "name", "version": 1, "env_id": null}"#).unwrap();

        let id = Uuid::from_str("0f836d5e-6ff8-4de9-a37a-27b8a3f152b2").unwrap();
        EnvJson {
            pointer: EnvironmentPointer::Path(PathPointer {
                name: EnvironmentName::from_str("name").unwrap(),
                version: Version::<1> {},
            }),
            env_id: Some(id),
        }
        .write_to(dir.path())
        .unwrap();

        assert_eq!(EnvJson::read_from(dir.path()).unwrap().env_id, Some(id));
    }

    #[test]
    fn write_to_drops_a_malformed_env_id() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(ENVIRONMENT_POINTER_FILENAME);
        std::fs::write(
            &path,
            r#"{"name": "name", "version": 1, "env_id": "not-a-uuid"}"#,
        )
        .unwrap();

        EnvJson {
            pointer: EnvironmentPointer::Path(PathPointer {
                name: EnvironmentName::from_str("name").unwrap(),
                version: Version::<1> {},
            }),
            env_id: None,
        }
        .write_to(dir.path())
        .unwrap();

        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "{\n  \"name\": \"name\",\n  \"version\": 1\n}\n",
            "an unparseable file is replaced rather than merged"
        );
    }

    #[cfg(unix)]
    #[test]
    fn env_json_write_to_replaces_contents_and_keeps_permissions() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let env_json_path = dir.path().join(ENVIRONMENT_POINTER_FILENAME);
        std::fs::write(&env_json_path, PATH_ENV_JSON).unwrap();
        std::fs::set_permissions(&env_json_path, std::fs::Permissions::from_mode(0o644)).unwrap();

        let env_json = EnvJson {
            pointer: EnvironmentPointer::Path(PathPointer {
                name: EnvironmentName::from_str("name").unwrap(),
                version: Version::<1> {},
            }),
            env_id: Some(Uuid::from_str("0f836d5e-6ff8-4de9-a37a-27b8a3f152b2").unwrap()),
        };
        env_json.write_to(dir.path()).unwrap();

        assert_eq!(
            std::fs::read_to_string(&env_json_path).unwrap(),
            env_json.to_pretty_string().unwrap()
        );
        let mode = std::fs::metadata(&env_json_path)
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o644, "rewriting keeps the file's permissions");
    }

    #[test]
    fn garbage_env_id_does_not_break_opening_an_environment() {
        // Opening reads through EnvJson, so a corrupted id has to degrade to
        // "no id" rather than making the environment unopenable.
        let contents = r#"{"name": "name", "version": 1, "env_id": "not-a-uuid"}"#;
        let env_json: EnvJson = serde_json::from_str(contents).unwrap();
        assert_eq!(env_json, EnvJson {
            pointer: EnvironmentPointer::Path(PathPointer {
                name: EnvironmentName::from_str("name").unwrap(),
                version: Version::<1> {},
            }),
            env_id: None,
        });
    }

    #[test]
    fn garbage_env_id_does_not_break_pointer_parsing() {
        // Guards against adding `deny_unknown_fields` to the pointer types:
        // a malformed `env_id` would then break opening the environment.
        let contents = r#"{
            "name": "name",
            "version": 1,
            "env_id": "not-a-uuid"
        }"#;
        let pointer: EnvironmentPointer = serde_json::from_str(contents).unwrap();
        assert_eq!(
            pointer,
            EnvironmentPointer::Path(PathPointer {
                name: EnvironmentName::from_str("name").unwrap(),
                version: Version::<1> {},
            })
        );
    }

    #[test]
    fn env_json_without_env_id_serializes_identically_to_bare_pointer() {
        let pointer = EnvironmentPointer::Path(PathPointer {
            name: EnvironmentName::from_str("name").unwrap(),
            version: Version::<1> {},
        });
        let mut bare_pointer_content = serde_json::to_string_pretty(&pointer).unwrap();
        bare_pointer_content.push('\n');

        let env_json = EnvJson {
            pointer,
            env_id: None,
        };
        assert_eq!(env_json.to_pretty_string().unwrap(), bare_pointer_content);
    }

    #[test]
    fn floxhub_url_for_pointer() {
        let mut managed_pointer = ManagedPointer {
            name: EnvironmentName::from_str("name").unwrap(),
            owner: EnvironmentOwner::from_str("owner").unwrap(),
            floxhub_base_url: Url::from_str("https://example.com/").unwrap(),
            floxhub_git_url_override: None,
            version: Version::<1> {},
        };
        assert_eq!(
            managed_pointer.floxhub_url().unwrap().as_str(),
            "https://example.com/owner/name",
            "should construct a URL for the environment",
        );

        managed_pointer.floxhub_base_url = Url::from_str("https://example.com/base/").unwrap();
        assert_eq!(
            managed_pointer.floxhub_url().unwrap().as_str(),
            "https://example.com/base/owner/name",
            "should respect additional paths in the base URL",
        );
    }

    #[test]
    fn errors_immediate_child_invalid() {
        let temp_dir = tempfile::tempdir().unwrap();
        let actual_dot_flox = temp_dir.path().join(DOT_FLOX);
        std::fs::create_dir_all(actual_dot_flox).unwrap();
        assert!(matches!(
            find_dot_flox(temp_dir.path()),
            Err(EnvironmentError::InvalidDotFlox { .. })
        ))
    }

    #[test]
    fn discovers_immediate_child_dot_flox() {
        let temp_dir = tempfile::tempdir().unwrap();
        let actual_dot_flox = temp_dir.path().join(DOT_FLOX);
        std::fs::create_dir_all(&actual_dot_flox).unwrap();

        fs::write(
            actual_dot_flox.join(ENVIRONMENT_POINTER_FILENAME),
            serde_json::to_string_pretty(&*MANAGED_ENV_POINTER).unwrap(),
        )
        .unwrap();

        let found_environment = find_dot_flox(temp_dir.path())
            .unwrap()
            .expect("expected to find dot flox");
        assert_eq!(found_environment, DotFlox {
            path: temp_dir.path().join(DOT_FLOX).canonicalize().unwrap(),
            pointer: (*MANAGED_ENV_POINTER).clone()
        });
    }

    /// An environment is found upwards, but only if it is within a git repo.
    #[test]
    fn discovers_existing_upwards_dot_flox() {
        let temp_dir = tempfile::tempdir().unwrap();
        let actual_dot_flox = temp_dir.path().join(DOT_FLOX);
        let start_path = actual_dot_flox.join("foo").join("bar");
        std::fs::create_dir_all(&start_path).unwrap();
        fs::write(
            actual_dot_flox.join(ENVIRONMENT_POINTER_FILENAME),
            serde_json::to_string_pretty(&*MANAGED_ENV_POINTER).unwrap(),
        )
        .unwrap();

        let found_environment = find_dot_flox(&start_path).unwrap();
        assert_eq!(found_environment, None);

        GitCommandProvider::init(temp_dir.path(), false).unwrap();

        let found_environment = find_dot_flox(&start_path)
            .unwrap()
            .expect("expected to find dot flox");
        assert_eq!(found_environment, DotFlox {
            path: temp_dir.path().join(DOT_FLOX).canonicalize().unwrap(),
            pointer: (*MANAGED_ENV_POINTER).clone()
        });
    }

    /// An environment is found upwards and adjacent, but only if it is within
    /// a git repo.
    ///
    /// .
    /// ├── .flox
    /// │   └── env.json
    /// └── foo
    ///     └── bar
    #[test]
    fn discovers_upwards_adjacent_dot_flox() {
        let temp_dir = tempfile::tempdir().unwrap();
        let actual_dot_flox = temp_dir.path().join(DOT_FLOX);
        std::fs::create_dir_all(&actual_dot_flox).unwrap();
        let start_path = temp_dir.path().join("foo").join("bar");
        std::fs::create_dir_all(&start_path).unwrap();
        fs::write(
            actual_dot_flox.join(ENVIRONMENT_POINTER_FILENAME),
            serde_json::to_string_pretty(&*MANAGED_ENV_POINTER).unwrap(),
        )
        .unwrap();

        let found_environment = find_dot_flox(&start_path).unwrap();
        assert_eq!(found_environment, None);

        GitCommandProvider::init(temp_dir.path(), false).unwrap();

        let found_environment = find_dot_flox(&start_path)
            .unwrap()
            .expect("expected to find dot flox");
        assert_eq!(found_environment, DotFlox {
            path: temp_dir.path().join(DOT_FLOX).canonicalize().unwrap(),
            pointer: (*MANAGED_ENV_POINTER).clone()
        });
    }

    /// An environment is found upwards and adjacent when it is a subdirectory
    /// of a git repo.
    ///
    /// .
    /// ├── .git
    /// └── foo
    ///     ├── .flox
    ///     │   └── env.json
    ///     └── bar
    #[test]
    fn discovers_upwards_git_subdirectory() {
        let temp_dir = tempfile::tempdir().unwrap();
        let path = temp_dir.path();
        let foo = path.join("foo");
        let actual_dot_flox = foo.join(DOT_FLOX);
        std::fs::create_dir_all(&actual_dot_flox).unwrap();
        let start_path = foo.join("bar");
        std::fs::create_dir_all(&start_path).unwrap();
        fs::write(
            actual_dot_flox.join(ENVIRONMENT_POINTER_FILENAME),
            serde_json::to_string_pretty(&*MANAGED_ENV_POINTER).unwrap(),
        )
        .unwrap();

        let found_environment = find_dot_flox(&start_path).unwrap();
        assert_eq!(found_environment, None);

        GitCommandProvider::init(path, false).unwrap();

        let found_environment = find_dot_flox(&start_path)
            .unwrap()
            .expect("expected to find dot flox");
        assert_eq!(found_environment, DotFlox {
            path: foo.join(DOT_FLOX).canonicalize().unwrap(),
            pointer: (*MANAGED_ENV_POINTER).clone()
        });
    }

    /// An environment above a git repo is not found.
    ///
    /// .
    /// ├── .flox
    /// │   └── env.json
    /// └── foo
    ///     ├── .git
    ///     └── bar
    #[test]
    fn does_not_discover_above_git_repo() {
        let temp_dir = tempfile::tempdir().unwrap();
        let path = temp_dir.path();
        let foo = path.join("foo");
        let actual_dot_flox = path.join(DOT_FLOX);
        std::fs::create_dir_all(&actual_dot_flox).unwrap();
        let start_path = foo.join("bar");
        std::fs::create_dir_all(&start_path).unwrap();
        fs::write(
            actual_dot_flox.join(ENVIRONMENT_POINTER_FILENAME),
            serde_json::to_string_pretty(&*MANAGED_ENV_POINTER).unwrap(),
        )
        .unwrap();

        GitCommandProvider::init(foo, false).unwrap();

        let found_environment = find_dot_flox(&start_path).unwrap();
        assert_eq!(found_environment, None);
    }

    /// All environments in the ancestor chain are found, outermost-first,
    /// without requiring a git repo.
    ///
    /// .
    /// ├── .flox
    /// │   └── env.json
    /// └── foo
    ///     ├── .flox
    ///     │   └── env.json
    ///     └── bar
    #[test]
    fn discovers_all_dot_flox_upwards_outermost_first() {
        let temp_dir = tempfile::tempdir().unwrap();
        let path = temp_dir.path();
        let outer_dot_flox = path.join(DOT_FLOX);
        let foo = path.join("foo");
        let inner_dot_flox = foo.join(DOT_FLOX);
        let start_path = foo.join("bar");
        std::fs::create_dir_all(&outer_dot_flox).unwrap();
        std::fs::create_dir_all(&inner_dot_flox).unwrap();
        std::fs::create_dir_all(&start_path).unwrap();
        for dot_flox in [&outer_dot_flox, &inner_dot_flox] {
            fs::write(
                dot_flox.join(ENVIRONMENT_POINTER_FILENAME),
                serde_json::to_string_pretty(&*MANAGED_ENV_POINTER).unwrap(),
            )
            .unwrap();
        }

        let found_environments = find_all_dot_flox(&start_path).unwrap();
        assert_eq!(found_environments, vec![
            DotFlox {
                path: outer_dot_flox.canonicalize().unwrap(),
                pointer: (*MANAGED_ENV_POINTER).clone()
            },
            DotFlox {
                path: inner_dot_flox.canonicalize().unwrap(),
                pointer: (*MANAGED_ENV_POINTER).clone()
            },
        ]);
    }

    /// Discovery for auto-activation does not stop at a git repository
    /// boundary.
    ///
    /// .
    /// ├── .flox
    /// │   └── env.json
    /// └── foo
    ///     ├── .git
    ///     └── bar
    #[test]
    fn discovers_all_dot_flox_above_git_repo() {
        let temp_dir = tempfile::tempdir().unwrap();
        let path = temp_dir.path();
        let actual_dot_flox = path.join(DOT_FLOX);
        let foo = path.join("foo");
        let start_path = foo.join("bar");
        std::fs::create_dir_all(&actual_dot_flox).unwrap();
        std::fs::create_dir_all(&start_path).unwrap();
        fs::write(
            actual_dot_flox.join(ENVIRONMENT_POINTER_FILENAME),
            serde_json::to_string_pretty(&*MANAGED_ENV_POINTER).unwrap(),
        )
        .unwrap();

        GitCommandProvider::init(&foo, false).unwrap();

        let found_environments = find_all_dot_flox(&start_path).unwrap();
        assert_eq!(found_environments, vec![DotFlox {
            path: actual_dot_flox.canonicalize().unwrap(),
            pointer: (*MANAGED_ENV_POINTER).clone()
        }]);
    }

    /// An invalid `.flox` directory is skipped without failing discovery of
    /// other environments.
    ///
    /// .
    /// ├── .flox
    /// │   └── env.json
    /// └── foo
    ///     ├── .flox        (empty, invalid)
    ///     └── bar
    #[test]
    fn skips_invalid_dot_flox_during_discovery() {
        let temp_dir = tempfile::tempdir().unwrap();
        let path = temp_dir.path();
        let outer_dot_flox = path.join(DOT_FLOX);
        let foo = path.join("foo");
        let invalid_dot_flox = foo.join(DOT_FLOX);
        let start_path = foo.join("bar");
        std::fs::create_dir_all(&outer_dot_flox).unwrap();
        std::fs::create_dir_all(&invalid_dot_flox).unwrap();
        std::fs::create_dir_all(&start_path).unwrap();
        fs::write(
            outer_dot_flox.join(ENVIRONMENT_POINTER_FILENAME),
            serde_json::to_string_pretty(&*MANAGED_ENV_POINTER).unwrap(),
        )
        .unwrap();

        let found_environments = find_all_dot_flox(&start_path).unwrap();
        assert_eq!(found_environments, vec![DotFlox {
            path: outer_dot_flox.canonicalize().unwrap(),
            pointer: (*MANAGED_ENV_POINTER).clone()
        }]);
    }

    #[test]
    fn finds_no_dot_flox_in_plain_ancestry() {
        let temp_dir = tempfile::tempdir().unwrap();
        let start_path = temp_dir.path().join("foo").join("bar");
        std::fs::create_dir_all(&start_path).unwrap();
        let found_environments = find_all_dot_flox(&start_path).unwrap();
        assert_eq!(found_environments, Vec::new());
    }

    #[test]
    fn no_error_on_discovering_nonexistent_dot_flox() {
        let temp_dir = tempfile::tempdir().unwrap();
        let start_path = temp_dir.path().join("foo").join("bar");
        std::fs::create_dir_all(&start_path).unwrap();
        let found_environment = find_dot_flox(&start_path).unwrap();
        assert_eq!(found_environment, None);
    }

    #[test]
    fn error_when_discovering_dot_flox_in_nonexistent_directory() {
        let temp_dir = tempfile::tempdir().unwrap();
        let start_path = temp_dir.path().join("foo").join("bar");
        let found_environment = find_dot_flox(&start_path);
        assert!(found_environment.is_err());
    }

    #[test]
    fn stable_path_hash() {
        // Ensure that running the path_hash function gives you the same results
        // with the same input e.g. doesn't depend on time, etc
        let (_flox, tmp_dir) = flox_instance();
        let path = tmp_dir.path().join("foo");
        std::fs::File::create(&path).unwrap();
        let path = CanonicalPath::new(path).unwrap();

        let hash1 = path_hash(&path);
        std::thread::sleep(Duration::from_millis(1_000));
        let hash2 = path_hash(&path);
        assert_eq!(hash1, hash2);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn services_socket_path_errors_if_too_long() {
        let (mut flox, _temp_dir_handle) = flox_instance();
        flox.runtime_dir = flox.runtime_dir.join("X".repeat(100));
        let err = services_socket_path("1", &flox).unwrap_err();
        assert!(matches!(
            err,
            EnvironmentError::ServicesSocketPathTooLong(_)
        ));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn services_socket_path_errors_if_too_long() {
        let (mut flox, _temp_dir_handle) = flox_instance();
        flox.runtime_dir = flox.runtime_dir.join("X".repeat(100));
        let err = services_socket_path("1", &flox).unwrap_err();
        assert!(matches!(
            err,
            EnvironmentError::ServicesSocketPathTooLong(_)
        ));
    }

    /// The dev and run links are the `--out-link` prefix with the nix output
    /// names appended, and `out_link_prefix()` returns that prefix verbatim
    /// rather than re-deriving it from the dev link.
    #[test]
    fn rendered_env_links_derives_dev_and_run_from_out_link_prefix() {
        let prefix = PathBuf::from("/base/x86_64-linux.name");
        let links = RenderedEnvironmentLinks::new_unchecked(prefix.clone());
        assert_eq!(links.out_link_prefix(), prefix);
        assert_eq!(
            links.dev.as_path(),
            Path::new("/base/x86_64-linux.name-dev")
        );
        assert_eq!(
            links.run.as_path(),
            Path::new("/base/x86_64-linux.name-run")
        );
    }

    #[test]
    fn migrated_manifest_without_lockfile_reads_a_dot_flox_environment() {
        let (flox, _temp_dir_handle) = flox_instance();
        let contents = with_latest_schema("description = \"On-disk description\"\n");
        let path_env = new_path_environment(&flox, &contents);

        let env = UninitializedEnvironment::DotFlox(DotFlox {
            path: path_env.path.to_path_buf(),
            pointer: path_env.pointer.clone().into(),
        });

        assert_eq!(
            env.migrated_manifest_without_lockfile(&flox)
                .expect("a readable manifest migrates")
                .as_latest_schema()
                .description,
            Some("On-disk description".to_string())
        );
    }

    #[test]
    fn migrated_manifest_without_lockfile_reads_a_cached_remote_environment() {
        let (flox, _temp_dir_handle) = flox_instance();
        let pointer = ManagedPointer::new(
            EnvironmentOwner::from_str("owner").unwrap(),
            EnvironmentName::from_str("name").unwrap(),
            &flox.floxhub,
        );

        // Populate the checkout `migrated_manifest_without_lockfile` reads,
        // without going through `RemoteEnvironment::new` -- that would pull
        // over the network, which this accessor must never do.
        let env_dir = RemoteEnvironment::checkout_path(&flox, &pointer)
            .join(DOT_FLOX)
            .join(ENV_DIR_NAME);
        fs::create_dir_all(&env_dir).unwrap();
        fs::write(
            env_dir.join(MANIFEST_FILENAME),
            with_latest_schema("description = \"Remote description\"\n"),
        )
        .unwrap();

        let env = UninitializedEnvironment::Remote(pointer);

        assert_eq!(
            env.migrated_manifest_without_lockfile(&flox)
                .expect("a cached checkout's manifest migrates")
                .as_latest_schema()
                .description,
            Some("Remote description".to_string())
        );
    }

    #[test]
    fn migrated_manifest_without_lockfile_is_none_when_the_manifest_is_missing() {
        let (flox, _temp_dir_handle) = flox_instance();
        let contents = with_latest_schema("");
        let path_env = new_path_environment(&flox, &contents);
        fs::remove_file(path_env.path.join(ENV_DIR_NAME).join(MANIFEST_FILENAME)).unwrap();

        let env = UninitializedEnvironment::DotFlox(DotFlox {
            path: path_env.path.to_path_buf(),
            pointer: path_env.pointer.clone().into(),
        });

        assert!(env.migrated_manifest_without_lockfile(&flox).is_none());
    }

    #[test]
    fn migrated_manifest_without_lockfile_is_none_for_an_uncached_remote_environment() {
        let (flox, _temp_dir_handle) = flox_instance();
        let pointer = ManagedPointer::new(
            EnvironmentOwner::from_str("owner").unwrap(),
            EnvironmentName::from_str("name").unwrap(),
            &flox.floxhub,
        );

        let env = UninitializedEnvironment::Remote(pointer);

        assert!(env.migrated_manifest_without_lockfile(&flox).is_none());
    }
}

#[cfg(test)]
mod migration_tests {
    use expect_test::expect;
    use flox_manifest::interfaces::{AsWritableManifest, SchemaVersion, WriteManifest};
    use flox_manifest::parsed::common::KnownSchemaVersion;
    use flox_manifest::raw::CatalogPackage;
    use flox_manifest::test_helpers::{with_latest_schema, with_schema};
    use flox_test_utils::GENERATED_DATA;
    use indoc::indoc;

    use super::*;
    use crate::flox::test_helpers::flox_instance;
    use crate::models::environment::path_environment::test_helpers::{
        new_path_environment,
        new_path_environment_in,
    };
    use crate::providers::catalog::test_helpers::catalog_replay_client;

    /// Set up an included PathEnvironment with the given manifest contents,
    /// lock it, and return the path to its parent directory.
    fn setup_locked_included_env(flox: &Flox, parent_dir: &Path, manifest_contents: &str) {
        let included_path = parent_dir.join("included");
        let mut env = new_path_environment_in(flox, manifest_contents, &included_path);
        env.lockfile(flox).unwrap();
    }

    /// Create a v1 composer PathEnvironment that includes the "included" env.
    fn setup_v1_composer_with_include(flox: &Flox, parent_dir: &Path) -> PathEnvironment {
        let manifest_contents = with_schema(KnownSchemaVersion::V1, indoc! {r#"
            [include]
            environments = [
              { dir = "../included" },
            ]
        "#});

        let composer_path = parent_dir.join("composer");
        new_path_environment_in(flox, &manifest_contents, &composer_path)
    }

    /// A v1.10.0 manifest created by init should not be downgraded to v1.
    #[test]
    fn latest_schema_is_not_downgraded() {
        let (flox, tempdir) = flox_instance();
        let manifest = with_latest_schema("");
        let mut env = new_path_environment_in(&flox, &manifest, tempdir.path());
        env.lockfile(&flox).unwrap(); // ensure it's locked

        let manifest_contents = env
            .manifest_without_migrating(&flox)
            .unwrap()
            .as_writable()
            .to_string();

        expect![[r#"
            schema-version = "1.19.0"
        "#]]
        .assert_eq(&manifest_contents);
    }

    /// A v1 composer including a v1.11.0 environment with only vars (no
    /// packages) should not be migrated because the merged manifest is
    /// backwards compatible with v1.
    #[test]
    fn v1_including_latest_with_only_vars_is_not_migrated() {
        let (flox, tempdir) = flox_instance();

        let included_manifest = with_latest_schema(indoc! {r#"
            [vars]
            included_var = "value"
        "#});
        setup_locked_included_env(&flox, tempdir.path(), &included_manifest);

        let mut composer = setup_v1_composer_with_include(&flox, tempdir.path());
        composer.lockfile(&flox).unwrap();

        let composer_manifest_contents = composer
            .manifest_without_migrating(&flox)
            .unwrap()
            .as_writable()
            .to_string();

        expect![[r#"
            version = 1

            [include]
            environments = [
              { dir = "../included" },
            ]

        "#]]
        .assert_eq(&composer_manifest_contents);
    }

    /// A v1 composer including a v1.10.0 environment with hello (whose
    /// outputs match outputs_to_install) should not be migrated because
    /// hello doesn't require explicit outputs.
    #[cfg_attr(
        all(target_os = "macos", target_arch = "x86_64"),
        ignore = "catalog recordings don't cover x86_64-darwin"
    )]
    #[tokio::test(flavor = "multi_thread")]
    async fn v1_including_latest_with_hello_is_not_migrated() {
        let (mut flox, tempdir) = flox_instance();

        let included_manifest = with_latest_schema(formatdoc! {r#"
            [install]
            hello.pkg-path = "hello"
        "#});

        flox.floxhub_client =
            catalog_replay_client(GENERATED_DATA.join("resolve/hello.yaml")).await;

        setup_locked_included_env(&flox, tempdir.path(), &included_manifest);

        let mut composer = setup_v1_composer_with_include(&flox, tempdir.path());
        composer.lockfile(&flox).unwrap();

        let composer_manifest_contents = composer
            .manifest_without_migrating(&flox)
            .unwrap()
            .as_writable()
            .to_string();

        expect![[r#"
            version = 1

            [include]
            environments = [
              { dir = "../included" },
            ]

        "#]]
        .assert_eq(&composer_manifest_contents);
    }

    /// A v1 composer including a v1.10.0 environment with `outputs = "all"`
    /// on bash should be migrated. The explicit outputs field can't be
    /// represented in v1 (v1 PackageDescriptorCatalog has no outputs field
    /// and uses deny_unknown_fields), so the merged manifest requires
    /// v1.10.0 and the composer's on-disk manifest should be rewritten.
    #[cfg_attr(
        all(target_os = "macos", target_arch = "x86_64"),
        ignore = "catalog recordings don't cover x86_64-darwin"
    )]
    #[tokio::test(flavor = "multi_thread")]
    async fn v1_including_latest_with_outputs_all_is_migrated() {
        let (mut flox, tempdir) = flox_instance();
        flox.floxhub_client = catalog_replay_client(GENERATED_DATA.join("envs/bash.yaml")).await;

        let included_manifest = with_latest_schema(formatdoc! {r#"
            [install]
            bash.pkg-path = "bashNonInteractive"
            bash.outputs = "all"
        "#});
        setup_locked_included_env(&flox, tempdir.path(), &included_manifest);

        let mut composer = setup_v1_composer_with_include(&flox, tempdir.path());
        composer.lockfile(&flox).unwrap();

        // The composer's manifest should be migrated to v1.10.0
        let manifest = composer.manifest_without_migrating(&flox).unwrap();
        assert_eq!(manifest.get_schema_version(), KnownSchemaVersion::latest());
    }

    /// A v1 composer including a v1.10.0 environment with
    /// `outputs = ["out"]` on bash should be migrated. Even though "out"
    /// is a common output, the explicit outputs field means the merged
    /// manifest can't be deserialized as v1.
    #[cfg_attr(
        all(target_os = "macos", target_arch = "x86_64"),
        ignore = "catalog recordings don't cover x86_64-darwin"
    )]
    #[tokio::test(flavor = "multi_thread")]
    async fn v1_including_latest_with_specific_outputs_is_migrated() {
        let (mut flox, tempdir) = flox_instance();

        let included_manifest = with_latest_schema(formatdoc! {r#"
            [install]
            bash.pkg-path = "bashNonInteractive"
            bash.outputs = ["out"]
        "#});

        flox.floxhub_client = catalog_replay_client(GENERATED_DATA.join("envs/bash.yaml")).await;

        setup_locked_included_env(&flox, tempdir.path(), &included_manifest);

        let mut composer = setup_v1_composer_with_include(&flox, tempdir.path());
        composer.lockfile(&flox).unwrap();

        let manifest = composer.manifest_without_migrating(&flox).unwrap();
        assert_eq!(manifest.get_schema_version(), KnownSchemaVersion::latest());
    }

    /// A v1 composer that initially includes a backwards-compatible v1.10.0
    /// environment (only vars) should be migrated when the included
    /// environment is updated to contain a package with explicit outputs
    /// and `include_upgrade` is called.
    #[cfg_attr(
        all(target_os = "macos", target_arch = "x86_64"),
        ignore = "catalog recordings don't cover x86_64-darwin"
    )]
    #[tokio::test(flavor = "multi_thread")]
    async fn include_upgrade_triggers_migration_when_included_adds_outputs() {
        let (mut flox, tempdir) = flox_instance();

        // Start with an included env that only has vars (backwards compatible).
        let included_manifest = with_latest_schema(indoc! {r#"
            [vars]
            included_var = "value"
        "#});
        let included_path = tempdir.path().join("included");
        let mut included_env = new_path_environment_in(&flox, &included_manifest, &included_path);
        included_env.lockfile(&flox).unwrap();

        // Lock the composer; it should stay v1 since the include is
        // backwards compatible.
        let mut composer = setup_v1_composer_with_include(&flox, tempdir.path());
        composer.lockfile(&flox).unwrap();

        let manifest = composer.manifest_without_migrating(&flox).unwrap();
        assert_eq!(manifest.get_schema_version(), KnownSchemaVersion::V1);

        // Now update the included env to add a package with explicit outputs.
        let updated_included_manifest = with_latest_schema(formatdoc! {r#"
            [vars]
            included_var = "value"

            [install]
            bash.pkg-path = "bashNonInteractive"
            bash.outputs = "all"
        "#});

        flox.floxhub_client = catalog_replay_client(GENERATED_DATA.join("envs/bash.yaml")).await;

        included_env.edit(&flox, updated_included_manifest).unwrap();

        // Upgrade all includes on the composer.
        let new_lockfile = composer
            .include_upgrade(&flox, vec![])
            .unwrap()
            .new_lockfile;

        // Check all schemas have been migrated to latest
        // #1 compose.composer in lockfile
        assert_eq!(
            new_lockfile
                .compose
                .as_ref()
                .unwrap()
                .composer
                .get_schema_version(),
            KnownSchemaVersion::latest()
        );

        // #2 manifest in lockfile
        assert_eq!(
            new_lockfile.manifest.get_schema_version(),
            KnownSchemaVersion::latest()
        );

        // #3 on-disk manifest
        let manifest = composer.manifest_without_migrating(&flox).unwrap();
        assert_eq!(manifest.get_schema_version(), KnownSchemaVersion::latest());
    }

    /// A v1 composer that includes a v1 environment should have its
    /// compose.composer migrated when the composer itself is edited to
    /// add a package with explicit outputs.
    #[cfg_attr(
        all(target_os = "macos", target_arch = "x86_64"),
        ignore = "catalog recordings don't cover x86_64-darwin"
    )]
    #[tokio::test(flavor = "multi_thread")]
    async fn edit_triggers_migration() {
        let (mut flox, tempdir) = flox_instance();

        // Set up a v1 included environment with only vars.
        let included_manifest = with_schema(KnownSchemaVersion::V1, indoc! {r#"
            [vars]
            included_var = "value"
        "#});
        setup_locked_included_env(&flox, tempdir.path(), &included_manifest);

        // Create and lock a v1 composer that includes it.
        let mut composer = setup_v1_composer_with_include(&flox, tempdir.path());
        composer.lockfile(&flox).unwrap();

        let manifest = composer.manifest_without_migrating(&flox).unwrap();
        assert_eq!(manifest.get_schema_version(), KnownSchemaVersion::V1);

        // Edit the composer to add a package with explicit outputs,
        // which requires a schema bump.
        let edited_manifest = with_latest_schema(formatdoc! {r#"
            [include]
            environments = [
              {{ dir = "../included" }},
            ]

            [install]
            bash.pkg-path = "bashNonInteractive"
            bash.outputs = "all"
        "#});

        flox.floxhub_client = catalog_replay_client(GENERATED_DATA.join("envs/bash.yaml")).await;

        let result = composer.edit(&flox, edited_manifest).unwrap();
        let EditResult::Changed { new_lockfile, .. } = result else {
            panic!("expected EditResult::Changed");
        };

        // Check all schemas have been migrated to latest
        // #1 compose.composer in lockfile
        assert_eq!(
            new_lockfile
                .compose
                .as_ref()
                .unwrap()
                .composer
                .get_schema_version(),
            KnownSchemaVersion::latest()
        );

        // #2 manifest in lockfile
        assert_eq!(
            new_lockfile.manifest.get_schema_version(),
            KnownSchemaVersion::latest()
        );

        // #3 on-disk manifest
        let manifest = composer.manifest_without_migrating(&flox).unwrap();
        assert_eq!(manifest.get_schema_version(), KnownSchemaVersion::latest());
    }

    /// After locking a composed environment, compose.composer must match the
    /// on-disk manifest so that lockfile_if_up_to_date() considers the
    /// lockfile current. If compose.composer has a different schema version,
    /// every flox activate will unnecessarily re-lock the environment.
    #[test]
    fn locking_composed_environment_preserves_old_schema() {
        let (flox, tempdir) = flox_instance();

        // Set up an included environment with only vars (backwards
        // compatible).
        let included_manifest = with_latest_schema(indoc! {r#"
            [vars]
            included_var = "value"
        "#});
        setup_locked_included_env(&flox, tempdir.path(), &included_manifest);

        // Create and lock a v1 composer.
        let mut composer = setup_v1_composer_with_include(&flox, tempdir.path());

        let lockfile: Lockfile = composer.lockfile(&flox).unwrap().into();

        // Both schemas of manifest in lockfile must be v1
        assert_eq!(
            lockfile.compose.unwrap().composer.get_schema_version(),
            KnownSchemaVersion::V1
        );
        assert_eq!(
            lockfile.manifest.get_schema_version(),
            KnownSchemaVersion::V1
        );
        // On disk manifest schema must be v1
        let on_disk_schema = composer
            .manifest_without_migrating(&flox)
            .unwrap()
            .get_schema_version();
        assert_eq!(on_disk_schema, KnownSchemaVersion::V1);

        // Re-locking must consider the lockfile up to date; otherwise every
        // flox activate will unnecessarily re-lock the environment.
        assert!(composer.lockfile_up_to_date().unwrap());
        let second_lock = composer.lockfile(&flox).unwrap();
        assert!(matches!(second_lock, LockResult::Unchanged(_)));
    }

    #[cfg_attr(
        all(target_os = "macos", target_arch = "x86_64"),
        ignore = "catalog recordings don't cover x86_64-darwin"
    )]
    #[tokio::test(flavor = "multi_thread")]
    async fn v1_manifest_doesnt_migrate_when_hello_is_installed() {
        let (mut flox, _tempdir) = flox_instance();
        flox.floxhub_client =
            catalog_replay_client(GENERATED_DATA.join("resolve/hello.yaml")).await;
        let mut env = new_path_environment(&flox, "version = 1");
        _ = env.lockfile(&flox).unwrap(); // make sure a lockfile exists
        assert_eq!(
            env.manifest_without_migrating(&flox)
                .unwrap()
                .get_schema_version(),
            KnownSchemaVersion::V1
        );
        env.install(
            &[PackageToInstall::Catalog(CatalogPackage {
                id: "hello".into(),
                pkg_path: "hello".into(),
                version: None,
                systems: None,
                outputs: None,
            })],
            &flox,
        )
        .unwrap();
        assert_eq!(
            env.manifest_without_migrating(&flox)
                .unwrap()
                .get_schema_version(),
            KnownSchemaVersion::V1
        );
    }

    /// Installing bash (which has non-default outputs) SHOULD trigger
    /// migration to v1.10.0. This is the counterpart to
    /// `v1_manifest_doesnt_migrate_when_hello_is_installed`.
    #[cfg_attr(
        all(target_os = "macos", target_arch = "x86_64"),
        ignore = "catalog recordings don't cover x86_64-darwin"
    )]
    #[tokio::test(flavor = "multi_thread")]
    async fn v1_manifest_migrates_when_bash_is_installed() {
        let (mut flox, _tempdir) = flox_instance();
        flox.floxhub_client = catalog_replay_client(GENERATED_DATA.join("envs/bash.yaml")).await;
        let mut env = new_path_environment(&flox, "version = 1");
        _ = env.lockfile(&flox).unwrap(); // make sure a lockfile exists
        assert_eq!(
            env.manifest_without_migrating(&flox)
                .unwrap()
                .get_schema_version(),
            KnownSchemaVersion::V1
        );
        env.install(
            &[PackageToInstall::Catalog(CatalogPackage {
                id: "bash".into(),
                pkg_path: "bashNonInteractive".into(),
                version: None,
                systems: None,
                outputs: None,
            })],
            &flox,
        )
        .unwrap();
        assert_eq!(
            env.manifest_without_migrating(&flox)
                .unwrap()
                .get_schema_version(),
            KnownSchemaVersion::latest()
        );
    }

    /// A v1 manifest with only a hook section (no packages with outputs)
    /// should stay v1.
    #[test]
    fn v1_manifest_with_hook_is_not_migrated() {
        let (flox, tempdir) = flox_instance();

        let manifest = with_schema(KnownSchemaVersion::V1, indoc! {r#"
            [hook]
            on-activate = "echo hello"
        "#});
        let mut env = new_path_environment_in(&flox, &manifest, tempdir.path());
        env.lockfile(&flox).unwrap();

        assert_eq!(
            env.manifest_without_migrating(&flox)
                .unwrap()
                .get_schema_version(),
            KnownSchemaVersion::V1
        );
    }

    /// A v1 manifest with only a profile section should stay v1.
    #[test]
    fn v1_manifest_with_profile_is_not_migrated() {
        let (flox, tempdir) = flox_instance();

        let manifest = with_schema(KnownSchemaVersion::V1, indoc! {r#"
            [profile]
            common = "export FOO=bar"
            bash = "alias ll='ls -la'"
        "#});
        let mut env = new_path_environment_in(&flox, &manifest, tempdir.path());
        env.lockfile(&flox).unwrap();

        assert_eq!(
            env.manifest_without_migrating(&flox)
                .unwrap()
                .get_schema_version(),
            KnownSchemaVersion::V1
        );
    }

    /// A v1 composer including a v1.10.0 environment with only a hook
    /// section should NOT be migrated because the merged manifest is
    /// backwards compatible with v1.
    #[test]
    fn v1_including_latest_with_hook_is_not_migrated() {
        let (flox, tempdir) = flox_instance();

        let included_manifest = with_latest_schema(indoc! {r#"
            [hook]
            on-activate = "echo hello"
        "#});
        setup_locked_included_env(&flox, tempdir.path(), &included_manifest);

        let mut composer = setup_v1_composer_with_include(&flox, tempdir.path());
        composer.lockfile(&flox).unwrap();

        let composer_manifest_contents = composer
            .manifest_without_migrating(&flox)
            .unwrap()
            .as_writable()
            .to_string();

        expect![[r#"
            version = 1

            [include]
            environments = [
              { dir = "../included" },
            ]

        "#]]
        .assert_eq(&composer_manifest_contents);
    }

    /// A v1 composer including a v1.10.0 environment with only a profile
    /// section should NOT be migrated because the merged manifest is
    /// backwards compatible with v1.
    #[test]
    fn v1_including_latest_with_profile_is_not_migrated() {
        let (flox, tempdir) = flox_instance();

        let included_manifest = with_latest_schema(indoc! {r#"
            [profile]
            common = "export FOO=bar"
            bash = "alias ll='ls -la'"
        "#});
        setup_locked_included_env(&flox, tempdir.path(), &included_manifest);

        let mut composer = setup_v1_composer_with_include(&flox, tempdir.path());
        composer.lockfile(&flox).unwrap();

        let composer_manifest_contents = composer
            .manifest_without_migrating(&flox)
            .unwrap()
            .as_writable()
            .to_string();

        expect![[r#"
            version = 1

            [include]
            environments = [
              { dir = "../included" },
            ]

        "#]]
        .assert_eq(&composer_manifest_contents);
    }
}

#[cfg(test)]
mod rendered_env_links_tests {
    use std::os::unix::fs::symlink;

    use tempfile::tempdir;

    use super::*;
    use crate::models::environment::generations::GenerationId;

    /// Build a `RenderedEnvironmentLinks` for a plain (non-generation) env,
    /// pre-populate the directory with the new dash-separator symlinks and old
    /// dot-separator symlinks pointing into the Nix store, call
    /// `replace_legacy_links`, and assert the old symlinks are replaced with
    /// relative redirects to the new names.
    #[test]
    fn replace_legacy_links_plain_replaces_store_dot_links_with_redirects() {
        let dir = tempdir().unwrap();
        let base_dir = CanonicalPath::new(dir.path()).unwrap();
        let system = "x86_64-linux".to_string();
        let name = "myenv";

        let links = RenderedEnvironmentLinks::new_in_base_dir_with_name_and_system(
            &base_dir, name, &system,
        );

        // New dash-separator symlinks must exist for the redirect to be created.
        symlink("/nix/store/new-dev-aaaaaaaaaaaa", links.dev.as_path()).unwrap();
        symlink("/nix/store/new-run-aaaaaaaaaaaa", links.run.as_path()).unwrap();

        // Old dot-separator symlinks pointing into the store.
        let old_dev = base_dir.join(format!("{system}.{name}.dev"));
        let old_run = base_dir.join(format!("{system}.{name}.run"));
        symlink("/nix/store/old-dev-aaaaaaaaaaaa", &old_dev).unwrap();
        symlink("/nix/store/old-run-aaaaaaaaaaaa", &old_run).unwrap();

        links.replace_legacy_links();

        // Old paths are now relative redirects to the dash-separator names.
        assert_eq!(
            std::fs::read_link(&old_dev).unwrap(),
            PathBuf::from(format!("{system}.{name}-dev"))
        );
        assert_eq!(
            std::fs::read_link(&old_run).unwrap(),
            PathBuf::from(format!("{system}.{name}-run"))
        );
    }

    /// Same as above but for generation-qualified links, pinning the invariant
    /// that `new_in_base_dir_with_name_system_and_generation` produces names
    /// ending in `-dev`/`-run` so that `replace_legacy_links` derives the
    /// correct legacy stem `<system>.<name>.gen<N>`.
    #[test]
    fn replace_legacy_links_generation_replaces_store_dot_links_with_redirects() {
        let dir = tempdir().unwrap();
        let base_dir = CanonicalPath::new(dir.path()).unwrap();
        let system = "x86_64-linux".to_string();
        let name = "myenv";
        let generation = GenerationId::from(3usize);

        let links = RenderedEnvironmentLinks::new_in_base_dir_with_name_system_and_generation(
            &base_dir, name, &system, generation,
        );

        symlink("/nix/store/new-dev-aaaaaaaaaaaa", links.dev.as_path()).unwrap();
        symlink("/nix/store/new-run-aaaaaaaaaaaa", links.run.as_path()).unwrap();

        let old_dev = base_dir.join(format!("{system}.{name}.gen{generation}.dev"));
        let old_run = base_dir.join(format!("{system}.{name}.gen{generation}.run"));
        symlink("/nix/store/old-dev-aaaaaaaaaaaa", &old_dev).unwrap();
        symlink("/nix/store/old-run-aaaaaaaaaaaa", &old_run).unwrap();

        links.replace_legacy_links();

        assert_eq!(
            std::fs::read_link(&old_dev).unwrap(),
            PathBuf::from(format!("{system}.{name}.gen{generation}-dev"))
        );
        assert_eq!(
            std::fs::read_link(&old_run).unwrap(),
            PathBuf::from(format!("{system}.{name}.gen{generation}-run"))
        );
    }

    /// When no legacy dot-separator symlinks are present, `replace_legacy_links`
    /// is a no-op and must not create new dot-separator symlinks.
    #[test]
    fn replace_legacy_links_skips_when_no_legacy_symlink_present() {
        let dir = tempdir().unwrap();
        let base_dir = CanonicalPath::new(dir.path()).unwrap();
        let system = "x86_64-linux".to_string();
        let name = "myenv";

        let links = RenderedEnvironmentLinks::new_in_base_dir_with_name_and_system(
            &base_dir, name, &system,
        );

        symlink("/nix/store/new-dev-aaaaaaaaaaaa", links.dev.as_path()).unwrap();
        symlink("/nix/store/new-run-aaaaaaaaaaaa", links.run.as_path()).unwrap();

        links.replace_legacy_links();

        let old_dev = base_dir.join(format!("{system}.{name}.dev"));
        assert!(!old_dev.exists() && !old_dev.is_symlink());
    }

    /// When the legacy symlink already points to the new dash-separator name
    /// (i.e. it is already a redirect from a previous run), it must not be
    /// touched — the `/nix/store/` guard prevents the re-creation cycle.
    #[test]
    fn replace_legacy_links_skips_when_legacy_symlink_is_already_redirect() {
        let dir = tempdir().unwrap();
        let base_dir = CanonicalPath::new(dir.path()).unwrap();
        let system = "x86_64-linux".to_string();
        let name = "myenv";

        let links = RenderedEnvironmentLinks::new_in_base_dir_with_name_and_system(
            &base_dir, name, &system,
        );

        symlink("/nix/store/new-dev-aaaaaaaaaaaa", links.dev.as_path()).unwrap();
        symlink("/nix/store/new-run-aaaaaaaaaaaa", links.run.as_path()).unwrap();

        // Simulate a redirect that was already created by a previous build.
        let old_dev = base_dir.join(format!("{system}.{name}.dev"));
        symlink(format!("{system}.{name}-dev"), &old_dev).unwrap();

        links.replace_legacy_links();

        // Redirect target must be unchanged.
        assert_eq!(
            std::fs::read_link(&old_dev).unwrap(),
            PathBuf::from(format!("{system}.{name}-dev"))
        );
    }
}
