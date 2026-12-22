use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

use flox_core::activate::mode::ActivateMode;
use flox_core::data::environment_ref::{EnvironmentName, EnvironmentOwner, RemoteEnvironmentRef};
use flox_manifest::lockfile::Lockfile;
use flox_manifest::raw::PackageToInstall;
use flox_manifest::{Manifest, Migrated, Validated};
use thiserror::Error;
use tracing::debug;

use super::core_environment::UpgradeResult;
use super::fetcher::IncludeFetcher;
use super::generations::{
    AllGenerationsMetadata,
    GenerationId,
    GenerationsError,
    GenerationsExt,
    WithOtherFields,
};
use super::managed_environment::{ManagedEnvironment, ManagedEnvironmentError};
use super::uninstall::UninstallSpec;
use super::{
    CanonicalPath,
    CanonicalizeError,
    DOT_FLOX,
    ENVIRONMENT_POINTER_FILENAME,
    EditResult,
    Environment,
    EnvironmentError,
    GCROOTS_DIR_NAME,
    InstallationAttempt,
    ManagedPointer,
    RenderedEnvironmentLinks,
    UninstallationAttempt,
};
use crate::flox::Flox;
use crate::models::environment::PathPointer;
use crate::models::environment::floxmeta_branch::{
    BranchOrd,
    FloxmetaBranch,
    FloxmetaBranchError,
    GenerationLock,
    write_generation_lock,
};
use crate::models::environment::generations::SyncToGenerationResult;
use crate::models::environment::managed_environment::GENERATION_LOCK_FILENAME;
use crate::models::environment::path_environment::{InitCustomization, PathEnvironment};
use crate::providers::lock_manifest::LockResult;

const REMOTE_ENVIRONMENT_BASE_DIR: &str = "remote";

#[derive(Debug, Error, strum::IntoStaticStr)]
#[strum(serialize_all = "snake_case", prefix = "remote_environment.")]
pub enum RemoteEnvironmentError {
    #[error("Automatic synchronization would overwrite or publish existing local changes.")]
    LocalChanges(RemoteEnvironmentRef),

    #[error("Could not pull the latest version of '{0}'.")]
    Pull(RemoteEnvironmentRef, #[source] Box<EnvironmentError>),

    #[error("Could not save a copy of the manifest.")]
    SaveManifest(#[source] std::io::Error),

    #[error("Could not synchronize the environment.")]
    Mutation {
        env_ref: RemoteEnvironmentRef,
        manifest: PathBuf,
        #[source]
        source: Box<EnvironmentError>,
    },

    #[error("open managed environment")]
    OpenManagedEnvironment(#[source] ManagedEnvironmentError),

    #[error("could not create gc-root directory")]
    CreateGcRootDir(#[source] std::io::Error),

    #[error("could not get latest version of environment")]
    GetLatestVersion(#[source] FloxmetaBranchError),

    #[error("could not reset managed environment")]
    ResetManagedEnvironment(#[source] ManagedEnvironmentError),

    #[error("could not update upstream environment")]
    UpdateUpstream(#[source] ManagedEnvironmentError),

    #[error("invalid temporary path for new environment")]
    InvalidTempPath(#[source] CanonicalizeError),

    #[error("could not create temporary environment")]
    CreateTempDotFlox(#[source] std::io::Error),

    /// the internal [ManagedEnvironment::activation_path] returned an invalid path
    #[error("could not determine location of new install prefix")]
    ReadInternalOutLink(#[source] std::io::Error),

    #[error("could not remove the existing install prefix")]
    DeleteOldOutLink(#[source] std::io::Error),

    #[error("could not set a new install prefix")]
    WriteNewOutlink(#[source] std::io::Error),

    #[error("generations error")]
    Generations(#[source] GenerationsError),
}

#[derive(Debug)]
pub struct RemoteEnvironment {
    inner: ManagedEnvironment,
    // Fixed before opening an editor or reading the old lockfile.
    online_base: Option<String>,
    /// Specific generation to use, i.e. from `flox activate`
    /// This doesn't represent the live generation.
    generation: Option<GenerationId>,
}

impl RemoteEnvironment {
    /// The directory in `flox.cache_dir` that `pointer`'s environment is
    /// checked out into (its `.flox` lives directly inside).
    ///
    /// A pure path computation — the checkout may not exist yet, which is
    /// what lets deactivation locate it without opening the environment.
    pub fn checkout_path(flox: &Flox, pointer: &ManagedPointer) -> PathBuf {
        flox.cache_dir
            .join(REMOTE_ENVIRONMENT_BASE_DIR)
            .join(pointer.owner.as_ref())
            .join(pointer.name.as_ref())
    }

    /// Check if a remote environment is already cached locally.
    /// I.e. whether there is a backing managed environment in the cache.
    pub fn is_cached(flox: &Flox, pointer: &ManagedPointer) -> bool {
        Self::checkout_path(flox, pointer).join(DOT_FLOX).exists()
    }

    /// Whether `dot_flox_path` is the flox-managed cache checkout that backs the
    /// remote environment named by `pointer`: the `.flox` at
    /// `<cache_dir>/remote/<owner>/<name>`. `flox envs` uses this to hide those
    /// internal checkouts from its listing.
    ///
    /// Anchored to the current `Flox::cache_dir` so a user's own managed
    /// environment pulled to an arbitrary path (even one ending in
    /// `remote/<owner>/<name>/.flox`) is not mistaken for a cache checkout. The
    /// cache root is canonicalized before comparison because it may be
    /// non-canonical (e.g. macOS `$TMPDIR`) while registry paths are always
    /// canonical, so a raw comparison would spuriously miss.
    pub fn is_checkout_of(flox: &Flox, dot_flox_path: &Path, pointer: &ManagedPointer) -> bool {
        let cache_root = flox
            .cache_dir
            .canonicalize()
            .unwrap_or_else(|_| flox.cache_dir.clone());
        let expected = cache_root
            .join(REMOTE_ENVIRONMENT_BASE_DIR)
            .join(pointer.owner.as_ref())
            .join(pointer.name.as_ref())
            .join(DOT_FLOX);
        expected == *dot_flox_path
    }

    /// Pull a remote environment into a flox-provided managed environment
    /// at [RemoteEnvironment::checkout_path].
    ///
    /// The directory will be created by [RemoteEnvironment::new_in].
    pub fn new(
        flox: &Flox,
        pointer: ManagedPointer,
        generation: Option<GenerationId>,
    ) -> Result<Self, RemoteEnvironmentError> {
        let path = Self::checkout_path(flox, &pointer);
        Self::new_in(flox, path, pointer, generation)
    }

    /// Pull a remote environment into a provided (temporary) managed environment.
    /// Constructing a [RemoteEnvironment] _does not_ create a gc-root
    /// or guarantee that the environment is valid.
    pub fn new_in(
        flox: &Flox,
        path: impl AsRef<Path>,
        pointer: ManagedPointer,
        generation: Option<GenerationId>,
    ) -> Result<Self, RemoteEnvironmentError> {
        let path = path.as_ref().join(DOT_FLOX);
        fs::create_dir_all(&path).map_err(RemoteEnvironmentError::CreateTempDotFlox)?;

        let dot_flox_path =
            CanonicalPath::new(&path).map_err(RemoteEnvironmentError::InvalidTempPath)?;

        // Read existing lockfile
        let lock_path = dot_flox_path.join(GENERATION_LOCK_FILENAME);
        let maybe_lock = GenerationLock::read_maybe(&lock_path)
            .map_err(ManagedEnvironmentError::from)
            .map_err(RemoteEnvironmentError::OpenManagedEnvironment)?;

        let (floxmeta_branch, lock) =
            FloxmetaBranch::new(flox, &pointer, &dot_flox_path, maybe_lock)
                .map_err(RemoteEnvironmentError::GetLatestVersion)?;

        write_generation_lock(lock_path, &lock)
            .map_err(ManagedEnvironmentError::from)
            .map_err(RemoteEnvironmentError::OpenManagedEnvironment)?;

        let pointer_content = serde_json::to_string_pretty(&pointer).unwrap();

        fs::write(
            dot_flox_path.join(ENVIRONMENT_POINTER_FILENAME),
            pointer_content,
        )
        .unwrap();

        let inner_rendered_env_links = {
            let gcroots_dir = dot_flox_path.join(GCROOTS_DIR_NAME);

            // `.flox/run` used to be a link until flox versions 1.3.3!
            // If we find a symlink, we need to delete it to create a directory
            // with symlinked files in the following step.
            if gcroots_dir.is_symlink() {
                // returns true if the file exists and is a symlink
                debug!(gcroot=?gcroots_dir, "removing symlink");
                fs::remove_file(&gcroots_dir).map_err(RemoteEnvironmentError::CreateGcRootDir)?;
            }

            if !gcroots_dir.exists() {
                debug!(path = %gcroots_dir.display(), "creating gc roots directory");
                std::fs::create_dir_all(&gcroots_dir)
                    .map_err(RemoteEnvironmentError::CreateGcRootDir)?;
            }

            let base_dir =
                CanonicalPath::new(gcroots_dir).expect("gcroots_dir is not a valid path");

            RenderedEnvironmentLinks::new_in_base_dir_with_name_and_system(
                &base_dir,
                pointer.name.as_ref(),
                &flox.system,
            )
        };

        let inner = ManagedEnvironment::open_with(
            flox,
            floxmeta_branch,
            pointer.clone(),
            dot_flox_path,
            inner_rendered_env_links,
            // remote environments shouldn't be able to fetch dir includes,
            // so set base_directory to None
            IncludeFetcher {
                base_directory: None,
            },
            generation,
        )
        .map_err(RemoteEnvironmentError::OpenManagedEnvironment)?;

        // Note: We used to have links for RemoteEnvironments in two places
        //
        // 1. the links associated with the inner managed env.
        //    These may be updated but ultimately fail to push,
        //    rendering the remote environment inconsistent with the remote.
        // 2. a separate set of links in ~/.cache/flox/remote
        //    updated upon successful push to avoid the caveat above.
        //
        // Neither reason is relevant any longer, as we explicitly
        // _want_ to allow the local state of floxhub environments to move independently.
        // We therefore only track links for the inner managed environment going forward.
        // To avoid stale gcroots, we remove the additional dir in ~/.cache/flox/remote/
        {
            // Directory containing nix gc roots for (previous) builds of environments of a given owner
            let gcroots_dir = {
                let owner: &EnvironmentOwner = &pointer.owner;
                flox.cache_dir.join(GCROOTS_DIR_NAME).join(owner.as_str())
            };

            if gcroots_dir.exists() {
                debug!(
                    owner=%&pointer.owner,
                    gcroots_dir=?gcroots_dir,
                    "found existing legacy gcroot base dir for remote environments");

                let base_dir =
                    CanonicalPath::new(gcroots_dir).expect("gcroots_dir is not a valid path");

                // Legacy links used dot separators: <system>.<name>.dev / <system>.<name>.run
                let old_dev =
                    base_dir.join(format!("{}.{}.dev", flox.system, pointer.name.as_ref()));
                let old_run =
                    base_dir.join(format!("{}.{}.run", flox.system, pointer.name.as_ref()));

                if old_dev.is_symlink() {
                    debug!(
                        out_link=?old_dev,
                        "deleting legacy outlink");
                    std::fs::remove_file(&old_dev)
                        .map_err(RemoteEnvironmentError::DeleteOldOutLink)?;
                }
                if old_run.is_symlink() {
                    debug!(
                        out_link=?old_run,
                        "deleting legacy outlink");
                    std::fs::remove_file(&old_run)
                        .map_err(RemoteEnvironmentError::DeleteOldOutLink)?;
                }

                // if all links of environments of the same owner have been removed, remove owner dir as well
                let is_dir_empty = fs::read_dir(&base_dir)
                    .ok()
                    .map(|mut entries| entries.next().is_none())
                    .unwrap_or(false);

                if is_dir_empty {
                    debug!(
                        base_dir=?base_dir,
                        "deleting empty legacy outlink base_dir");
                    fs::remove_dir(&base_dir).map_err(RemoteEnvironmentError::DeleteOldOutLink)?;
                }
            }
        };

        // Note: Remote environments used to get reset to the latest upstream here.
        // Now they require explicit `pull`s to refresh upstream state.
        Ok(Self {
            inner,
            generation,
            online_base: None,
        })
    }

    pub fn begin_sync(&mut self, flox: &Flox) -> Result<(), EnvironmentError> {
        self.inner.guard_generation_immutable()?;
        match self.pull(flox, false) {
            Err(EnvironmentError::ManagedEnvironment(
                ManagedEnvironmentError::CheckoutOutOfSync | ManagedEnvironmentError::Diverged(_),
            )) => return Err(RemoteEnvironmentError::LocalChanges(self.env_ref()).into()),
            Err(err) => {
                return Err(RemoteEnvironmentError::Pull(self.env_ref(), Box::new(err)).into());
            },
            Ok(_) => {},
        }
        if self.compare_remote()? != BranchOrd::Equal {
            return Err(RemoteEnvironmentError::LocalChanges(self.env_ref()).into());
        }
        self.online_base = Some(self.inner.local_revision()?);
        Ok(())
    }

    pub fn is_syncing(&self) -> bool {
        self.online_base.is_some()
    }

    fn check_base(&self, flox: &Flox, base: &str) -> Result<(), EnvironmentError> {
        if self.inner.local_revision()? != base || self.inner.has_local_changes(flox)? {
            return Err(RemoteEnvironmentError::LocalChanges(self.env_ref()).into());
        }
        Ok(())
    }

    // Keep the cached generation and its render usable until publication succeeds.
    // Only the temporary branch is discarded on a confirmed rejection.
    fn mutate<T>(
        &mut self,
        flox: &Flox,
        contents: Option<&str>,
        apply: impl FnOnce(&mut ManagedEnvironment) -> Result<T, EnvironmentError>,
    ) -> Result<T, EnvironmentError> {
        let Some(base) = self.online_base.clone() else {
            return apply(&mut self.inner);
        };
        let mut manifest = contents
            .map(|text| Self::save_manifest(flox, text))
            .transpose()
            .map_err(RemoteEnvironmentError::SaveManifest)?;
        let dir = tempfile::tempdir_in(&flox.temp_dir)
            .map_err(RemoteEnvironmentError::CreateTempDotFlox)?;
        let path = dir.path().join(DOT_FLOX);
        fs::create_dir(&path).map_err(RemoteEnvironmentError::CreateTempDotFlox)?;
        write_generation_lock(path.join(GENERATION_LOCK_FILENAME), &GenerationLock {
            version: flox_core::Version::<1>,
            rev: base.clone(),
            local_rev: None,
        })
        .map_err(ManagedEnvironmentError::from)?;
        let mut staged = Self::new_in(flox, dir.path(), self.pointer().clone(), None)?;
        let result = (|| {
            if staged.inner.local_revision()? != base {
                return Err(ManagedEnvironmentError::ChangedDuringPush.into());
            }
            let value = apply(&mut staged.inner)?;
            if staged.inner.local_revision()? == base {
                return Ok(value);
            }
            if manifest.is_none() {
                let text = fs::read_to_string(staged.manifest_path(flox)?)
                    .map_err(RemoteEnvironmentError::SaveManifest)?;
                manifest = Some(
                    Self::save_manifest(flox, &text)
                        .map_err(RemoteEnvironmentError::SaveManifest)?,
                );
            }
            self.publish_staged(flox, &base, &mut staged)?;
            Ok(value)
        })();
        if let Err(err) = staged.delete(flox) {
            tracing::warn!(%err, "Could not remove temporary checkout");
        }
        match (result, manifest) {
            (Err(source), Some(file)) => {
                let (_, manifest) = file
                    .keep()
                    .map_err(|err| RemoteEnvironmentError::SaveManifest(err.error))?;
                Err(RemoteEnvironmentError::Mutation {
                    env_ref: self.env_ref(),
                    manifest,
                    source: Box::new(source),
                }
                .into())
            },
            (result, _) => result,
        }
    }

    fn publish_staged(
        &mut self,
        flox: &Flox,
        base: &str,
        staged: &mut Self,
    ) -> Result<(), EnvironmentError> {
        self.check_base(flox, base)?;
        let push = staged.push(flox, false);
        match &push {
            Ok(_) if staged.compare_remote()? != BranchOrd::Equal => {
                return Err(ManagedEnvironmentError::ChangedDuringPush.into());
            },
            Ok(_) => {},
            // Keep the exact candidate locally so a later push can reconcile it.
            Err(EnvironmentError::ManagedEnvironment(
                ManagedEnvironmentError::PushUnconfirmed(_)
                | ManagedEnvironmentError::PushNotSynced(_),
            )) => {},
            Err(_) => return push.map(|_| ()),
        }
        let revision = staged.inner.local_revision()?;
        let update = self
            .check_base(flox, base)
            .and_then(|()| self.inner.apply_revision(flox, &revision, false));
        if let Err(err) = update {
            tracing::warn!(%err, "Could not update cached checkout after push");
            push?;
            return Err(ManagedEnvironmentError::PushNotSynced(self.env_ref()).into());
        }
        push?;
        if self.inner.local_revision()? != revision || self.compare_remote()? != BranchOrd::Equal {
            return Err(ManagedEnvironmentError::PushNotSynced(self.env_ref()).into());
        }
        self.online_base = Some(revision);
        Ok(())
    }

    fn save_manifest(flox: &Flox, contents: &str) -> std::io::Result<tempfile::NamedTempFile> {
        fs::create_dir_all(&flox.state_dir)?;
        let mut file = tempfile::Builder::new()
            .prefix("manifest-")
            .suffix(".toml")
            .tempfile_in(&flox.state_dir)?;
        file.write_all(contents.as_bytes())?;
        Ok(file)
    }

    pub fn owner(&self) -> &EnvironmentOwner {
        self.inner.owner()
    }

    pub fn env_ref(&self) -> RemoteEnvironmentRef {
        RemoteEnvironmentRef::new_from_parts(self.owner().clone(), self.name())
    }

    pub fn pointer(&self) -> &ManagedPointer {
        self.inner.pointer()
    }

    /// Push local changes to FloxHub for this remote environment
    ///
    /// This pushes any local changes made to the cached remote environment back to FloxHub.
    pub fn push(
        &mut self,
        flox: &Flox,
        force: bool,
    ) -> Result<super::managed_environment::PushResult, EnvironmentError> {
        self.inner.push(flox, force)
    }

    /// Pull updates from FloxHub for this remote environment
    ///
    /// This updates the cached remote environment with the latest changes from FloxHub.
    pub fn pull(
        &mut self,
        flox: &Flox,
        force: bool,
    ) -> Result<super::managed_environment::PullResult, EnvironmentError> {
        let result = self.inner.pull(flox, force)?;
        Ok(result)
    }

    pub fn fetch_remote_state(&self, flox: &Flox) -> Result<(), EnvironmentError> {
        self.inner.fetch_remote_state(flox)?;
        Ok(())
    }

    /// Ensure that the environment `<env_ref>` is initialized on FloxHub.
    /// That is, attempt to create environment or use the existing one upstream.
    ///
    /// `description` is placed into the generated manifest when `bare` is false.
    /// Callers that don't want a description (e.g. `flox init`) pass `None`.
    pub fn init_floxhub_environment(
        flox: &Flox,
        env_ref: RemoteEnvironmentRef,
        bare: bool,
        description: Option<String>,
    ) -> Result<RemoteEnvironment, EnvironmentError> {
        let temp_env_dir = tempfile::TempDir::new_in(&flox.temp_dir)
            .map_err(RemoteEnvironmentError::CreateTempDotFlox)?;

        let path_pointer = PathPointer::new(env_ref.name().clone());

        let path_environment = if bare {
            PathEnvironment::init_bare(path_pointer, temp_env_dir.path(), flox)?
        } else {
            let customization = InitCustomization {
                activate_mode: Some(ActivateMode::Run),
                description,
                ..Default::default()
            };

            PathEnvironment::init(path_pointer, temp_env_dir.path(), &customization, flox)?
        };

        let managed = ManagedEnvironment::push_new(
            flox,
            path_environment,
            env_ref.owner().clone(),
            false,
            true,
        )?;
        let pointer = managed.pointer();

        // validate that the environment exists
        let validated = RemoteEnvironment::new(flox, pointer.clone(), None)?;

        Ok(validated)
    }
}

impl Environment for RemoteEnvironment {
    /// Return the lockfile content,
    /// or error if the lockfile doesn't exist.
    fn lockfile(&mut self, flox: &Flox) -> Result<LockResult, EnvironmentError> {
        self.inner.lockfile(flox)
    }

    /// Returns the lockfile if it exists.
    fn existing_lockfile(&self, flox: &Flox) -> Result<Option<Lockfile>, EnvironmentError> {
        self.inner.existing_lockfile(flox)
    }

    fn manifest_without_migrating(
        &self,
        flox: &Flox,
    ) -> Result<Manifest<Validated>, EnvironmentError> {
        self.inner.manifest_without_migrating(flox)
    }

    fn manifest(&mut self, flox: &Flox) -> Result<Manifest<Migrated>, EnvironmentError> {
        self.inner.manifest(flox)
    }

    /// Install packages to the environment atomically
    fn install(
        &mut self,
        packages: &[PackageToInstall],
        flox: &Flox,
    ) -> Result<InstallationAttempt, EnvironmentError> {
        self.mutate(flox, None, |env| env.install(packages, flox))
    }

    /// Uninstall packages from the environment atomically
    fn uninstall(
        &mut self,
        specs: Vec<UninstallSpec>,
        flox: &Flox,
    ) -> Result<UninstallationAttempt, EnvironmentError> {
        self.mutate(flox, None, |env| env.uninstall(specs, flox))
    }

    /// Atomically edit this environment, ensuring that it still builds
    fn edit(&mut self, flox: &Flox, contents: String) -> Result<EditResult, EnvironmentError> {
        self.mutate(flox, Some(&contents), |env| {
            env.edit(flox, contents.clone())
        })
    }

    fn dry_upgrade(
        &mut self,
        flox: &Flox,
        groups_or_iids: &[&str],
    ) -> Result<UpgradeResult, EnvironmentError> {
        self.inner.dry_upgrade(flox, groups_or_iids)
    }

    /// Atomically upgrade packages in this environment
    fn upgrade(
        &mut self,
        flox: &Flox,
        groups_or_iids: &[&str],
    ) -> Result<UpgradeResult, EnvironmentError> {
        self.mutate(flox, None, |env| env.upgrade(flox, groups_or_iids))
    }

    /// Upgrade environment with latest changes to included environments.
    fn include_upgrade(
        &mut self,
        flox: &Flox,
        to_upgrade: Vec<String>,
    ) -> Result<UpgradeResult, EnvironmentError> {
        self.mutate(flox, None, |env| env.include_upgrade(flox, to_upgrade))
    }

    fn rendered_env_links(
        &mut self,
        flox: &Flox,
    ) -> Result<RenderedEnvironmentLinks, EnvironmentError> {
        if let Some(generation) = self.generation {
            return self.rendered_env_links_for_generation(flox, generation);
        }
        self.inner.rendered_env_links(flox)
    }

    fn build(
        &mut self,
        flox: &Flox,
    ) -> Result<crate::providers::buildenv::BuildEnvOutputs, EnvironmentError> {
        self.inner.build(flox)
    }

    fn cache_path(&self) -> Result<CanonicalPath, EnvironmentError> {
        self.inner.cache_path()
    }

    fn log_path(&self) -> Result<CanonicalPath, EnvironmentError> {
        self.inner.log_path()
    }

    fn project_path(&self) -> Result<PathBuf, EnvironmentError> {
        std::env::current_dir().map_err(EnvironmentError::GetCurrentDir)
    }

    fn parent_path(&self) -> Result<PathBuf, EnvironmentError> {
        self.inner.parent_path()
    }

    /// Path to the environment's .flox directory
    fn dot_flox_path(&self) -> CanonicalPath {
        self.inner.dot_flox_path()
    }

    /// Path to the environment definition file
    fn manifest_path(&self, flox: &Flox) -> Result<PathBuf, EnvironmentError> {
        self.inner.manifest_path(flox)
    }

    /// Path to the lockfile. The path may not exist.
    fn lockfile_path(&self, flox: &Flox) -> Result<PathBuf, EnvironmentError> {
        self.inner.lockfile_path(flox)
    }

    /// Returns the environment name
    fn name(&self) -> EnvironmentName {
        self.inner.name()
    }

    /// Delete the Environment
    ///
    /// The local version of this is rather ... useless.
    /// It just deletes the temporary directory.
    /// When extended to delete upstream environments, this will be more useful.
    fn delete(self, flox: &Flox) -> Result<(), EnvironmentError> {
        self.inner.delete(flox)
    }

    fn services_socket_path(&self, flox: &Flox) -> Result<PathBuf, EnvironmentError> {
        self.inner.services_socket_path(flox)
    }
}

impl GenerationsExt for RemoteEnvironment {
    fn generations_metadata(
        &self,
    ) -> Result<WithOtherFields<AllGenerationsMetadata>, GenerationsError> {
        self.inner.generations_metadata()
    }

    fn generation(&self) -> Result<Option<GenerationId>, EnvironmentError> {
        self.inner.generation()
    }

    fn generation_and_existing_lockfile(
        &self,
    ) -> Result<(Option<GenerationId>, Option<Lockfile>), EnvironmentError> {
        self.inner.generation_and_existing_lockfile()
    }

    fn switch_generation(
        &mut self,
        flox: &Flox,
        generation: GenerationId,
    ) -> Result<(), EnvironmentError> {
        self.mutate(flox, None, |env| env.switch_generation(flox, generation))
    }

    fn remote_lockfile_contents_for_current_generation(&self) -> Result<String, GenerationsError> {
        self.inner.remote_lockfile_contents_for_current_generation()
    }

    fn remote_manifest_contents_for_current_generation(&self) -> Result<String, GenerationsError> {
        self.inner.remote_manifest_contents_for_current_generation()
    }

    fn lockfile_contents_for_generation(
        &self,
        generation: usize,
    ) -> Result<String, GenerationsError> {
        self.inner.generations().lockfile_contents(generation)
    }

    fn rendered_env_links_for_generation(
        &self,
        flox: &Flox,
        generation: GenerationId,
    ) -> Result<RenderedEnvironmentLinks, EnvironmentError> {
        // These are rendered in the managed environment's run dir rather than
        // `~/.flox/cache/run` because the environment is treated as immutable.
        self.inner
            .rendered_env_links_for_generation(flox, generation)
    }

    fn remote_generations_metadata(
        &self,
    ) -> Result<WithOtherFields<AllGenerationsMetadata>, GenerationsError> {
        self.inner.remote_generations_metadata()
    }

    fn compare_remote(&self) -> Result<BranchOrd, EnvironmentError> {
        self.inner.compare_remote()
    }

    fn create_generation_from_local_env(
        &mut self,
        flox: &Flox,
    ) -> Result<SyncToGenerationResult, EnvironmentError> {
        self.inner.create_generation_from_local_env(flox)
    }

    fn reset_local_env_to_current_generation(&self, flox: &Flox) -> Result<(), EnvironmentError> {
        self.inner.reset_local_env_to_current_generation(flox)
    }
}

#[cfg(any(test, feature = "tests"))]
pub mod test_helpers {
    use tempfile::tempdir_in;

    use super::*;
    use crate::models::environment::managed_environment::test_helpers::mock_managed_environment_in;

    pub fn mock_remote_environment(
        flox: &Flox,
        contents: &str,
        owner: EnvironmentOwner,
        name: Option<&str>,
    ) -> RemoteEnvironment {
        let managed_environment = mock_managed_environment_in(
            flox,
            contents,
            owner,
            tempdir_in(&flox.temp_dir).unwrap().keep(),
            name,
        );
        RemoteEnvironment::new_in(
            flox,
            managed_environment.parent_path().unwrap(),
            managed_environment.pointer().clone(),
            None,
        )
        .unwrap()
    }
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::symlink;
    use std::str::FromStr;

    use flox_manifest::interfaces::{AsWritableManifest, WriteManifest};
    use flox_manifest::test_helpers::with_latest_schema;
    use flox_test_utils::GENERATED_DATA;
    use indoc::indoc;

    use super::test_helpers::mock_remote_environment;
    use super::*;
    use crate::flox::test_helpers::flox_instance_with_optional_floxhub;
    use crate::models::environment::generations::HistoryKind;
    use crate::models::environment::managed_environment::test_helpers::mock_managed_environment_from_env_files;
    use crate::providers::lock_manifest::RecoverableMergeError;

    #[test]
    fn migrate_remote_gcroot_link_to_dir() {
        let owner = "owner".parse().unwrap();
        let (flox, _temp_dir_handle) = flox_instance_with_optional_floxhub(Some(&owner));

        // Create a remote environment "owner/name"
        let environment = mock_managed_environment_from_env_files(
            &flox,
            GENERATED_DATA.join("envs").join("hello"),
            owner,
        );

        // Create a symlink, as it was done in older versions of flox prior to 1.3.4
        fs::remove_dir_all(environment.dot_flox_path().join(GCROOTS_DIR_NAME)).unwrap();
        symlink(
            "/dev/null",
            environment.dot_flox_path().join(GCROOTS_DIR_NAME),
        )
        .unwrap();

        assert!(
            environment
                .dot_flox_path()
                .join(GCROOTS_DIR_NAME)
                .is_symlink()
        );

        // Create a remote environment with the existing managed environment as its backend
        let _ = RemoteEnvironment::new_in(
            &flox,
            environment.parent_path().unwrap(),
            environment.pointer().clone(),
            None,
        )
        .unwrap();

        // Once created, the symlink should be replaced with a directory
        assert!(environment.dot_flox_path().join(GCROOTS_DIR_NAME).is_dir())
    }

    /// Remote environment cannot include local environment
    #[test]
    fn remote_cannot_include_local() {
        let owner = "owner".parse().unwrap();
        let (flox, _temp_dir_handle) = flox_instance_with_optional_floxhub(Some(&owner));

        let manifest_contents = indoc! {r#"
        version = 1
        "#};

        let mut environment =
            mock_remote_environment(&flox, manifest_contents, owner, Some("name"));

        let manifest_edited_contents = indoc! {r#"
        version = 1

        [include]
        environments = [
          { dir = "dep" }
        ]
        "#};
        let err = environment
            .edit(&flox, manifest_edited_contents.to_string())
            .unwrap_err();

        let EnvironmentError::Recoverable(RecoverableMergeError::Fetch { err, .. }) = err else {
            panic!("expected Fetch error, got: {err:?}");
        };
        let EnvironmentError::Recoverable(RecoverableMergeError::RemoteCannotIncludeLocal) = *err
        else {
            panic!("expected CannotIncludeInRemote error, got: {err:?}");
        };
    }

    #[test]
    fn init_floxhub_environment_can_create_bare_env() {
        let owner = EnvironmentOwner::from_str("test").unwrap();
        let name = EnvironmentName::from_str("foo").unwrap();
        let env_ref = RemoteEnvironmentRef::new_from_parts(owner.clone(), name.clone());

        let (flox, _tempdir_handle) = flox_instance_with_optional_floxhub(Some(&owner));
        RemoteEnvironment::init_floxhub_environment(&flox, env_ref.clone(), true, None).unwrap();

        let env =
            RemoteEnvironment::new(&flox, ManagedPointer::new(owner, name, &flox.floxhub), None)
                .expect("find initialized remote environment");

        // TODO: should be changed to version 2 once released!
        assert_eq!(
            env.manifest_without_migrating(&flox)
                .unwrap()
                .as_writable()
                .to_string(),
            with_latest_schema("")
        );
    }

    #[test]
    fn init_existing_floxhub_environment_fails() {
        let owner = EnvironmentOwner::from_str("test").unwrap();
        let name = EnvironmentName::from_str("foo").unwrap();
        let env_ref = RemoteEnvironmentRef::new_from_parts(owner.clone(), name.clone());

        let (flox, _tempdir_handle) = flox_instance_with_optional_floxhub(Some(&owner));

        RemoteEnvironment::init_floxhub_environment(&flox, env_ref.clone(), false, None)
            .expect("first init succeeds");

        let err = RemoteEnvironment::init_floxhub_environment(&flox, env_ref.clone(), false, None)
            .expect_err("second init should fail");

        assert!(
            matches!(
                err,
                EnvironmentError::ManagedEnvironment(
                    ManagedEnvironmentError::UpstreamAlreadyExists { .. }
                ),
            ),
            "{err:?}"
        );
    }

    /// Prove that initialized environments have a history that starts with `initialized`.
    #[test]
    fn init_floxhub_environment_create_initialize_history() {
        let owner = EnvironmentOwner::from_str("test").unwrap();
        let name = EnvironmentName::from_str("foo").unwrap();
        let env_ref = RemoteEnvironmentRef::new_from_parts(owner.clone(), name.clone());

        let (flox, _tempdir_handle) = flox_instance_with_optional_floxhub(Some(&owner));
        RemoteEnvironment::init_floxhub_environment(&flox, env_ref.clone(), true, None).unwrap();

        let env =
            RemoteEnvironment::new(&flox, ManagedPointer::new(owner, name, &flox.floxhub), None)
                .expect("find initialized remote environment");

        let generation_metadata = env.generations_metadata().unwrap();
        let history = generation_metadata.history();
        let history_kind = &history.iter().next().unwrap().kind;

        assert_eq!(history_kind, &HistoryKind::Initialize);
    }

    /// A canonical registry path equal to `canonicalize(flox.cache_dir)/remote/<owner>/<name>/.flox`
    /// is recognised as the cache checkout for that pointer.
    ///
    /// The test constructs the path via `canonicalize(cache_dir)` to exercise the
    /// canonicalization path — registry paths are always canonical while
    /// `flox.cache_dir` may not be (e.g. macOS `$TMPDIR`).
    #[test]
    fn is_checkout_of_true_for_canonical_cache_checkout() {
        let owner = EnvironmentOwner::from_str("owner").unwrap();
        let (flox, _temp_dir_handle) = flox_instance_with_optional_floxhub(Some(&owner));
        let name = EnvironmentName::from_str("myenv").unwrap();
        let pointer = ManagedPointer::new(owner, name, &flox.floxhub);

        // Construct the canonical path a registry entry would hold: start from the
        // real (canonical) cache root, as `ManagedEnvironment::open` stores it.
        let canonical_cache = flox
            .cache_dir
            .canonicalize()
            .unwrap_or_else(|_| flox.cache_dir.clone());
        let dot_flox = canonical_cache
            .join(REMOTE_ENVIRONMENT_BASE_DIR)
            .join(pointer.owner.as_ref())
            .join(pointer.name.as_ref())
            .join(DOT_FLOX);
        assert!(RemoteEnvironment::is_checkout_of(
            &flox, &dot_flox, &pointer
        ));
    }

    /// A managed env pulled to an arbitrary path that happens to end with
    /// `remote/<owner>/<name>/.flox` but lives outside `flox.cache_dir` must NOT
    /// be mistaken for a cache checkout (regression guard for DEV-337).
    ///
    /// Repro: `flox pull -d /tmp/x/remote/owner/myenv owner/myenv` then
    /// `flox envs` — the env must appear in the listing, not be hidden.
    #[test]
    fn is_checkout_of_false_for_user_env_outside_cache_dir() {
        let owner = EnvironmentOwner::from_str("owner").unwrap();
        let (flox, _temp_dir_handle) = flox_instance_with_optional_floxhub(Some(&owner));
        let name = EnvironmentName::from_str("myenv").unwrap();
        let pointer = ManagedPointer::new(owner, name, &flox.floxhub);

        // A path with the right trailing shape but rooted outside flox.cache_dir.
        // This simulates `flox pull -d /tmp/x/remote/owner/myenv owner/myenv`.
        let outside_cache = PathBuf::from("/tmp/x/remote/owner/myenv/.flox");
        assert!(!RemoteEnvironment::is_checkout_of(
            &flox,
            &outside_cache,
            &pointer
        ));
    }

    /// An unrelated path is not identified as a checkout of this pointer.
    #[test]
    fn is_checkout_of_false_for_unrelated_path() {
        let owner = EnvironmentOwner::from_str("owner").unwrap();
        let (flox, _temp_dir_handle) = flox_instance_with_optional_floxhub(Some(&owner));
        let name = EnvironmentName::from_str("myenv").unwrap();
        let pointer = ManagedPointer::new(owner, name, &flox.floxhub);

        let unrelated = PathBuf::from("/some/other/path/.flox");
        assert!(!RemoteEnvironment::is_checkout_of(
            &flox, &unrelated, &pointer
        ));
    }

    /// A path that has the right shape but a different owner or name does not match.
    #[test]
    fn is_checkout_of_false_for_different_pointer() {
        let owner = EnvironmentOwner::from_str("owner").unwrap();
        let (flox, _temp_dir_handle) = flox_instance_with_optional_floxhub(Some(&owner));
        let name_a = EnvironmentName::from_str("env-a").unwrap();
        let name_b = EnvironmentName::from_str("env-b").unwrap();
        let pointer_a = ManagedPointer::new(owner.clone(), name_a, &flox.floxhub);
        let pointer_b = ManagedPointer::new(owner, name_b, &flox.floxhub);

        // env-a's canonical checkout path must not match pointer_b
        let canonical_cache = flox
            .cache_dir
            .canonicalize()
            .unwrap_or_else(|_| flox.cache_dir.clone());
        let dot_flox_a = canonical_cache
            .join(REMOTE_ENVIRONMENT_BASE_DIR)
            .join(pointer_a.owner.as_ref())
            .join(pointer_a.name.as_ref())
            .join(DOT_FLOX);
        assert!(!RemoteEnvironment::is_checkout_of(
            &flox,
            &dot_flox_a,
            &pointer_b
        ));
    }

    /// A path missing the `.flox` segment is not a checkout, even if the rest matches.
    #[test]
    fn is_checkout_of_false_for_missing_dot_flox_segment() {
        let owner = EnvironmentOwner::from_str("owner").unwrap();
        let (flox, _temp_dir_handle) = flox_instance_with_optional_floxhub(Some(&owner));
        let name = EnvironmentName::from_str("myenv").unwrap();
        let pointer = ManagedPointer::new(owner, name, &flox.floxhub);

        // Path that has remote/<owner>/<name> but stops before `.flox`
        let no_dot_flox = RemoteEnvironment::checkout_path(&flox, &pointer);
        assert!(!RemoteEnvironment::is_checkout_of(
            &flox,
            &no_dot_flox,
            &pointer
        ));
    }

    /// A path missing the `remote` segment is not a checkout.
    #[test]
    fn is_checkout_of_false_for_missing_remote_segment() {
        let owner = EnvironmentOwner::from_str("owner").unwrap();
        let (flox, _temp_dir_handle) = flox_instance_with_optional_floxhub(Some(&owner));
        let name = EnvironmentName::from_str("myenv").unwrap();
        let pointer = ManagedPointer::new(owner, name, &flox.floxhub);

        // Has owner/name/.flox but no `remote` segment
        let no_remote = PathBuf::from("/cache/owner/myenv/.flox");
        assert!(!RemoteEnvironment::is_checkout_of(
            &flox, &no_remote, &pointer
        ));
    }
}
