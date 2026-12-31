use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::path::{Path, PathBuf};
use std::str::FromStr;

use flox_core::{WriteError, write_atomically};
use flox_manifest::interfaces::{
    AsLatestSchema,
    AsTypedOnlyManifest,
    AsWritableManifest,
    ContentsMatch,
    OriginalSchemaVersion,
    PackageLookup,
    SchemaVersion,
    WriteManifest,
};
use flox_manifest::lockfile::{LOCKFILE_FILENAME, LockedPackage, Lockfile, LockfileError};
use flox_manifest::parsed::common::KnownSchemaVersion;
use flox_manifest::raw::{
    ModifyPackages,
    PackageToInstall,
    TomlEditError,
    is_former_default_systems,
};
use flox_manifest::{
    MANIFEST_FILENAME,
    Manifest,
    ManifestError,
    Migrated,
    ParsedManifest,
    Validated,
    Writable,
};
use itertools::Itertools;
use pollster::FutureExt;
use serde::{Deserialize, Serialize};
use thiserror::Error;
use tracing::debug;

use super::fetcher::IncludeFetcher;
use super::install::validate_outputs_against_lockfile;
use super::uninstall::{UninstallSpec, pkg_groups_emptied_by, resolve_specs_to_modifications};
use super::{
    CanonicalizeError,
    EnvironmentError,
    InstallationAttempt,
    UninstallationAttempt,
    UpgradeError,
    copy_dir_recursive,
};
use crate::data::CanonicalPath;
use crate::flox::Flox;
use crate::models::environment::install::compute_install_modifications;
use crate::providers::buildenv::{BuildEnv, BuildEnvError, BuildEnvNix, BuildEnvOutputs};
use crate::providers::lock_manifest::{
    HeldBackGroup,
    LockManifest,
    LockResult,
    ResolutionFailure,
    ResolveError,
};
use crate::providers::nix_auth::{AuthError, NixAuth};
use crate::providers::services::process_compose::{ServiceError, maybe_make_service_config_file};

pub struct ReadOnly {}
struct ReadWrite {}

/// Remove `options.systems` from `manifest` if they are the systems `flox
/// init` wrote into every manifest before x86_64-darwin was retired, and say
/// whether it did.
///
/// Those systems weren't the user's choice, so locking resolves for the
/// default systems rather than rejecting x86_64-darwin. Callers write the
/// result only alongside a lockfile they write anyway, so a command that
/// changes nothing else leaves the manifest alone.
fn without_former_default_systems(
    manifest: Manifest<Migrated>,
) -> Result<(Manifest<Migrated>, bool), ManifestError> {
    if !is_former_default_systems(manifest.as_latest_schema().options.systems.as_deref()) {
        return Ok((manifest, false));
    }
    Ok((manifest.remove_systems()?, true))
}

/// A view of an environment directory
/// that can be used to build, link, and edit the environment.
///
/// This is a generic file based implementation that should be
/// used by implementations of [super::Environment].
pub struct CoreEnvironment<State = ReadOnly> {
    /// A generic environment directory containing
    /// `manifest.toml` and optionally `manifest.lock`,
    /// as well as any assets consumed by the environment.
    ///
    /// Commonly /.../.flox/env/
    env_dir: PathBuf,
    /// Includes may be relative to a directory completely unrelated to this
    /// CoreEnvironment's env_dir,
    /// or relative directories may not be allowed as is the case for remote
    /// environments.
    /// The fetcher keeps track of this information.
    include_fetcher: IncludeFetcher,
    _state: State,
}

impl<State> CoreEnvironment<State> {
    /// Get the underlying path to the environment directory
    pub fn path(&self) -> &Path {
        &self.env_dir
    }

    pub fn manifest_without_migrating(&self) -> Result<Manifest<Validated>, ManifestError> {
        Manifest::read_typed(self.manifest_path())
    }

    /// Get the manifest file
    pub fn manifest_path(&self) -> PathBuf {
        self.env_dir.join(MANIFEST_FILENAME)
    }

    /// Get the path to the lockfile
    ///
    /// Note: may not exist
    pub fn lockfile_path(&self) -> PathBuf {
        self.env_dir.join(LOCKFILE_FILENAME)
    }

    /// Return the contents of the lockfile or None if it doesn't exist
    pub fn existing_lockfile_contents(&self) -> Result<Option<String>, CoreEnvironmentError> {
        let lockfile_path = self.lockfile_path();
        if let Ok(lockfile_path) = CanonicalPath::new(lockfile_path) {
            Ok(Some(
                fs::read_to_string(lockfile_path).map_err(CoreEnvironmentError::ReadLockfile)?,
            ))
        } else {
            Ok(None)
        }
    }

    /// Treat a lockfile that isn't JSON, e.g. a truncated one, as absent.
    ///
    /// Valid JSON that doesn't deserialize is still an error, because it may be
    /// from a newer version of Flox and locking again would discard its pins.
    fn parse_optional_lockfile(
        result: Result<Lockfile, LockfileError>,
        corrupt_msg: &str,
    ) -> Result<Option<Lockfile>, CoreEnvironmentError> {
        match result {
            Ok(lockfile) => Ok(Some(lockfile)),
            Err(LockfileError::ParseJson(err)) if !err.is_data() => {
                tracing::warn!(?err, "{corrupt_msg}");
                Ok(None)
            },
            Err(err) => Err(err.into()),
        }
    }

    fn parse_existing_lockfile_contents(
        contents: Option<&str>,
    ) -> Result<Option<Lockfile>, CoreEnvironmentError> {
        let Some(contents) = contents else {
            return Ok(None);
        };
        Self::parse_optional_lockfile(
            Lockfile::from_str(contents),
            "Existing lockfile is corrupt, treating as absent",
        )
    }

    /// Return a [LockedManifest] if the lockfile exists,
    /// otherwise return None
    pub fn existing_lockfile(&self) -> Result<Option<Lockfile>, CoreEnvironmentError> {
        let lockfile_path = self.lockfile_path();
        if let Ok(lockfile_path) = CanonicalPath::new(lockfile_path) {
            Self::parse_optional_lockfile(
                Lockfile::read_from_file(&lockfile_path),
                "Existing lockfile is corrupt, treating as absent",
            )
        } else {
            Ok(None)
        }
    }

    /// Return a [LockedManifest] if the environment is already locked and has
    /// the same manifest contents as the manifest, otherwise return None.
    /// Note that the manifest could have whitespace or comment differences from
    /// the lockfile.
    pub fn lockfile_if_up_to_date(&self) -> Result<Option<Lockfile>, CoreEnvironmentError> {
        let lockfile_path = self.lockfile_path();

        let Ok(lockfile_path) = CanonicalPath::new(lockfile_path) else {
            return Ok(None);
        };

        let Some(lockfile) = Self::parse_optional_lockfile(
            Lockfile::read_from_file(&lockfile_path),
            "Existing lockfile is corrupt, treating as out of date",
        )?
        else {
            return Ok(None);
        };

        // Check if the manifest embedded in the lockfile and the manifest
        // itself have the same contents
        let serialized_unmigrated_manifest = &self.manifest_without_migrating()?.as_typed_only();
        let already_locked =
            lockfile.is_up_to_date_with_serialized_manifest(serialized_unmigrated_manifest);

        if already_locked {
            Ok(Some(lockfile))
        } else {
            Ok(None)
        }
    }

    /// Lock the environment if it isn't already locked.
    ///
    /// This might be a slight optimization as compared to calling [Self::lock],
    /// but [Self::lock] skips re-locking already locked packages,
    /// so it probably doesn't make much of a difference.
    /// The real point of this method is letting us skip locking for an already
    /// locked pkgdb manifest,
    /// since pkgdb manifests can no longer be locked.
    ///
    /// TODO: consider removing this
    pub fn ensure_locked(&mut self, flox: &Flox) -> Result<LockResult, EnvironmentError> {
        match self.lockfile_if_up_to_date()? {
            Some(lock) => Ok(LockResult::Unchanged(lock)),
            None => self.lock(flox),
        }
    }

    fn ensure_manifest_schemas_match(
        &mut self,
        original_schema: KnownSchemaVersion,
        lockfile: &mut Lockfile,
    ) -> Result<(), EnvironmentError> {
        let schema_after_merging_and_locking = lockfile.manifest.get_schema_version();
        let on_disk_manifest_needs_migration = schema_after_merging_and_locking != original_schema;

        if on_disk_manifest_needs_migration {
            let migrated_manifest = self.manifest_without_migrating()?.migrate(Some(lockfile))?;
            migrated_manifest
                .as_writable()
                .write_to_file(self.manifest_path())?;
            if let Some(compose) = lockfile.compose.as_mut() {
                compose.composer = migrated_manifest.as_typed_only().clone();
            }
        }

        Ok(())
    }

    /// Lock the environment.
    ///
    /// Use a catalog client to lock the environment,
    /// and write the lockfile to disk if its contents have changed.
    ///
    /// If the lock should happen conditionally, use [Self::ensure_locked],
    /// or implement the condition in the caller.
    ///
    /// Technically this does write to disk as a side effect for now.
    /// It's included in the [ReadOnly] struct for ergonomic reasons.
    ///
    /// The manifest is rewritten when the lockfile isn't up to date with it
    /// and either its schema must change to match the merged manifest, or its
    /// `options.systems` are the former default systems, which are removed;
    /// see [without_former_default_systems].
    pub fn lock(&mut self, flox: &Flox) -> Result<LockResult, EnvironmentError> {
        let mut manifest = self.manifest_without_migrating()?;
        let original_schema = manifest.get_schema_version();

        let existing_lockfile = self.existing_lockfile()?;
        let removes_former_default_systems = manifest.has_former_default_systems();
        if removes_former_default_systems {
            // Locking again would remove the systems, rewriting the manifest
            // although nothing else changed, and a managed environment's
            // checkout would no longer match its generation. An up to date
            // lockfile is still valid, so return it instead.
            if let Some(lockfile) = existing_lockfile.as_ref().filter(|lockfile| {
                lockfile.is_up_to_date_with_serialized_manifest(&manifest.as_typed_only())
            }) {
                return Ok(LockResult::Unchanged(lockfile.clone()));
            }
            manifest = manifest.remove_systems()?;
        }
        let manifest_without_migrating = manifest.as_typed_only();
        let migrated_manifest_for_locking =
            manifest_without_migrating.migrate_typed_only(existing_lockfile.as_ref())?;

        // If a lockfile exists, it is used as a base.
        //
        // This is `mut` because we may need to update the on-disk manifest to match the
        // schema of the merged manifest, and then we'll also have to update the
        // `compose.composer` to match.
        let mut lockfile = LockManifest::lock_manifest(
            flox,
            &migrated_manifest_for_locking,
            existing_lockfile.as_ref(),
            &self.include_fetcher,
        )
        .block_on()?;

        if removes_former_default_systems {
            manifest.as_writable().write_to_file(self.manifest_path())?;
        }

        // Now that we have an up to date lockfile, we check the schema version of its manifest
        // and ensure that the manifest on disk and the manifest in the lockfile are all in sync.
        self.ensure_manifest_schemas_match(original_schema, &mut lockfile)?;

        let mut lockfile_contents =
            serde_json::to_string_pretty(&lockfile).expect("lockfile structure is valid json");
        lockfile_contents.push('\n');

        let environment_lockfile_path = self.lockfile_path();

        if Some(&lockfile) == existing_lockfile.as_ref() {
            debug!(
                ?environment_lockfile_path,
                "lockfile is up to date, skipping write"
            );
            return Ok(LockResult::Unchanged(lockfile));
        }

        // Write the lockfile to disk
        debug!(
            ?environment_lockfile_path,
            "generated lockfile, writing to disk",
        );

        write_atomically(&environment_lockfile_path, lockfile_contents)
            .map_err(CoreEnvironmentError::WriteLockfileAtomically)?;

        Ok(LockResult::Changed(lockfile))
    }

    /// Lock the provided manifest
    ///
    /// Note: does not handle updating the on-disk manifest or lockfile,
    /// and does not handle ensuring that the schemas of the on-disk
    /// manifest and the lockfile's manifest are in sync.
    pub fn lock_without_writing(
        &mut self,
        flox: &Flox,
        manifest: &Manifest<Migrated>,
        existing_lockfile: Option<&Lockfile>,
    ) -> Result<LockResult, EnvironmentError> {
        // If a lockfile exists, it is used as a base.
        let lockfile = LockManifest::lock_manifest(
            flox,
            &manifest.as_migrated_typed_only(),
            existing_lockfile,
            &self.include_fetcher,
        )
        .block_on()?;

        if Some(&lockfile) == existing_lockfile {
            return Ok(LockResult::Unchanged(lockfile));
        }

        Ok(LockResult::Changed(lockfile))
    }

    /// Build the environment.
    ///
    /// Technically this does write to disk as a side effect for now.
    /// It's included in the [ReadOnly] struct for ergonomic reasons
    /// and because it doesn't modify the manifest.
    ///
    /// Does not lock the manifest.
    /// Call [Self::lock] explicitly before building if the lockfile may be stale.
    ///
    /// Pass `out_link_prefix` to have `nix build` register GC roots and write
    /// the activation symlinks atomically as part of the build.  The prefix
    /// must be `<run_dir>/<system>.<name>`; nix appends `-dev` and `-run` to
    /// produce the two output symlinks.  Pass `None` for validate-only or
    /// pre-flight builds where no symlinks or GC roots are needed.
    #[must_use = "don't discard the store paths of built environments"]
    pub fn build(
        &mut self,
        flox: &Flox,
        out_link_prefix: Option<&Path>,
    ) -> Result<BuildEnvOutputs, CoreEnvironmentError> {
        let lockfile_path = CanonicalPath::new(self.lockfile_path())
            .map_err(CoreEnvironmentError::BadLockfilePath)?;
        let lockfile = Lockfile::read_from_file(&lockfile_path)?;

        let service_config_path = maybe_make_service_config_file(flox, &lockfile)?;

        let auth = NixAuth::from_flox(flox).map_err(CoreEnvironmentError::Auth)?;

        let catalog = &flox.floxhub_client;
        let outputs = BuildEnvNix::new(auth).build(
            catalog,
            &lockfile_path,
            service_config_path,
            out_link_prefix,
        )?;
        debug!(?outputs, "built environment");
        Ok(outputs)
    }
}

/// Environment modifying methods accept an optional `out_link_prefix` and,
/// when supplied, write activation symlinks as part of the in-transaction build.
/// Since files referenced by the environment are ingested into the nix store,
/// the same [CoreEnvironment] instance can be used
/// even if the concrete [super::Environment] tracks the files in a different way
/// such as a git repository or a database.
impl CoreEnvironment<ReadOnly> {
    /// Create a new environment view given the path to a directory that
    /// contains a valid manifest.
    pub fn new(env_dir: impl AsRef<Path>, include_fetcher: IncludeFetcher) -> Self {
        CoreEnvironment {
            env_dir: env_dir.as_ref().to_path_buf(),
            include_fetcher,
            _state: ReadOnly {},
        }
    }

    pub(crate) fn manifest(&mut self, flox: &Flox) -> Result<Manifest<Migrated>, EnvironmentError> {
        let manifest = self.manifest_without_migrating()?;
        let lockfile = self.ensure_locked(flox)?.into();
        let migrated = manifest.migrate(Some(&lockfile))?;
        Ok(migrated)
    }

    /// Install packages to the environment atomically
    ///
    /// Skips rebuilding if all packages are already installed
    pub fn install(
        &mut self,
        packages: &[PackageToInstall],
        flox: &Flox,
        out_link_prefix: Option<&Path>,
    ) -> Result<InstallationAttempt, EnvironmentError> {
        let (manifest, _) = without_former_default_systems(self.manifest(flox)?)?;
        // TODO: this could lead to double resolution and surprising errors
        // (e.g. if you try to install a package and we fail to resolve a different package)
        // We need a lockfile for logic about output merging
        let lockfile: Lockfile = self.lock(flox)?.into();

        let modifications = compute_install_modifications(packages, &manifest, &lockfile)?;

        let built_environments = if modifications.is_empty() {
            None
        } else {
            let new_manifest = manifest.modify_packages(&modifications)?;
            // Lock the modified manifest so we can validate requested outputs
            // for packages on the add path (not yet in the old lockfile), then
            // hand the same lockfile to the transaction so it doesn't re-lock.
            let existing_lockfile = self.existing_lockfile()?;
            let new_lockfile: Lockfile = self
                .lock_without_writing(flox, &new_manifest, existing_lockfile.as_ref())?
                .into();
            validate_outputs_against_lockfile(packages, &new_lockfile)?;
            let (built_environments, _) = self.transact_with_manifest(
                &new_manifest,
                flox,
                out_link_prefix,
                Some(new_lockfile),
            )?;
            Some(built_environments)
        };

        Ok(InstallationAttempt {
            modifications,
            built_environments,
        })
    }

    /// Uninstall packages and or package outputs from the environment atomically
    ///
    /// Locks the environment first in order to detect and resolve any composition.
    ///
    /// Returns the modified environment if there were no errors.
    pub fn uninstall(
        &mut self,
        uninstall_specs: Vec<UninstallSpec>,
        flox: &Flox,
        out_link_prefix: Option<&Path>,
    ) -> Result<UninstallationAttempt, EnvironmentError> {
        // TODO: this could lead to double resolution and surprising errors
        // (e.g. if you try to uninstall a package and we fail to resolve that package)
        // We need a lockfile for logic about output mergine
        let lockfile: Lockfile = self.lock(flox)?.into();

        let (manifest, _) = without_former_default_systems(self.manifest(flox)?)?;

        // Resolve specs to modifications using manifest + lockfile.
        // This also handles PackageOnlyIncluded detection internally.
        let modifications = resolve_specs_to_modifications(&uninstall_specs, &manifest, &lockfile)?;
        let emptied_pkg_groups = pkg_groups_emptied_by(&modifications, &manifest, &lockfile)?;

        let new_manifest = manifest
            .modify_packages(&modifications)?
            .remove_pkg_groups(&emptied_pkg_groups)?;
        let (store_path, _) =
            self.transact_with_manifest(&new_manifest, flox, out_link_prefix, None)?;

        // Collect the modified install ids that are still installed through includes
        let still_included = if let Some(compose) = &lockfile.compose {
            modifications
                .iter()
                .filter_map(|m| {
                    let include = compose.get_include_for_package(&m.install_id, &None).ok()?;
                    Some((m.install_id.clone(), include?))
                })
                .collect()
        } else {
            HashMap::new()
        };

        Ok(UninstallationAttempt {
            still_included,
            built_environment_store_paths: Some(store_path),
            modifications,
            removed_pkg_groups: emptied_pkg_groups,
        })
    }

    /// Atomically edit this environment, ensuring that it still builds
    pub fn edit(
        &mut self,
        flox: &Flox,
        contents: String,
        out_link_prefix: Option<&Path>,
    ) -> Result<EditResult, EnvironmentError> {
        let maybe_up_to_date_lockfile = self.lockfile_if_up_to_date()?;

        // skip the edit if the contents are unchanged
        // and the existing lockfile is up to date
        // note: consumers of this function may call [Self::link] separately,
        //       causing an evaluation/build of the environment.
        let lockfile_is_up_to_date = maybe_up_to_date_lockfile.is_some();
        if self.contents_match_existing_manifest(&contents)? && lockfile_is_up_to_date {
            return Ok(EditResult::Unchanged);
        }

        let (new_manifest, schema_bump) = match Manifest::parse_toml_typed_or_bumped(&contents)? {
            ParsedManifest::AsStated(m) => (m, None),
            ParsedManifest::Bumped { manifest, from, to } => (manifest, Some((from, to))),
        };
        let (new_manifest, former_default_systems_removed) =
            self.edited_without_former_default_systems(new_manifest)?;
        let (old_lockfile, migrated_manifest) =
            if let Some(lockfile) = maybe_up_to_date_lockfile.as_ref() {
                (
                    Some(lockfile.clone()),
                    new_manifest.migrate(Some(lockfile))?,
                )
            } else {
                let migrated = new_manifest.migrate(None)?;
                (None, migrated)
            };

        let (store_path, new_lockfile) =
            self.transact_with_manifest(&migrated_manifest, flox, out_link_prefix, None)?;

        Ok(EditResult::Changed {
            old_lockfile: Box::new(old_lockfile),
            new_lockfile: Box::new(new_lockfile),
            built_environment_store_paths: store_path,
            schema_bumped: schema_bump,
            former_default_systems_removed,
        })
    }

    /// Remove the former default systems from an edited manifest, as
    /// [without_former_default_systems] does, but only if the manifest before
    /// the edit had them too.
    ///
    /// Systems that the edit adds are the user's choice, so locking rejects
    /// x86_64-darwin in them.
    fn edited_without_former_default_systems(
        &self,
        edited: Manifest<Validated>,
    ) -> Result<(Manifest<Validated>, bool), ManifestError> {
        if !edited.has_former_default_systems()
            || !self
                .manifest_without_migrating()?
                .has_former_default_systems()
        {
            return Ok((edited, false));
        }
        Ok((edited.remove_systems()?, true))
    }

    fn contents_match_existing_manifest(
        &self,
        contents: impl AsRef<str>,
    ) -> Result<bool, ManifestError> {
        Ok(self.manifest_without_migrating()?.contents_match(contents))
    }

    /// Atomically edit this environment, without checking that it still builds
    ///
    /// This is unsafe as it can create broken environments!
    /// Used by the implementation of <https://github.com/flox/flox/issues/823>
    /// and may be removed in the future in favor of something like <https://github.com/flox/flox/pull/681>
    pub(crate) fn edit_unsafe(
        &mut self,
        flox: &Flox,
        contents: String,
    ) -> Result<Result<EditResult, EnvironmentError>, CoreEnvironmentError> {
        // skip the edit if the contents are unchanged
        // note: consumers of this function may call [Self::link] separately,
        //       causing an evaluation/build of the environment.
        if self.contents_match_existing_manifest(&contents)? {
            return Ok(Ok(EditResult::Unchanged));
        }

        let (new_manifest, schema_bump) = match Manifest::parse_toml_typed_or_bumped(&contents)? {
            ParsedManifest::AsStated(m) => (m, None),
            ParsedManifest::Bumped { manifest, from, to } => (manifest, Some((from, to))),
        };
        let (new_manifest, former_default_systems_removed) =
            self.edited_without_former_default_systems(new_manifest)?;
        let mut old_lockfile = self.lockfile_if_up_to_date()?;
        if old_lockfile.is_none() {
            // If locking fails, we still want to perform the unsafe edit, so
            // carry on with None as lockfile
            old_lockfile = self.lock(flox).ok().map(|lock_result| lock_result.into());
        }
        let migrated_manifest = new_manifest.migrate(old_lockfile.as_ref())?;

        let tempdir =
            tempfile::tempdir_in(&flox.temp_dir).map_err(CoreEnvironmentError::MakeSandbox)?;

        debug!(
            "transaction: making temporary environment in {}",
            tempdir.path().display()
        );
        let mut temp_env = self.writable(&tempdir)?;

        debug!("transaction: updating manifest");
        let maybe_original_schema = migrated_manifest.as_writable_maybe_in_original_schema()?;
        temp_env.update_manifest(&maybe_original_schema)?;

        debug!("transaction: building environment, ignoring errors (unsafe)");

        let new_lockfile = match temp_env.lock(flox) {
            Ok(lockfile) => lockfile.into(),
            Err(lock_err) => {
                debug!("transaction: lock failed: {:?}", lock_err);
                debug!("transaction: replacing environment");
                self.replace_with(temp_env)?;
                return Ok(Err(lock_err));
            },
        };

        let build_attempt = temp_env.build(flox, None);

        debug!("transaction: replacing environment");
        self.replace_with(temp_env)?;

        match build_attempt {
            Ok(store_path) => Ok(Ok(EditResult::Changed {
                old_lockfile: Box::new(old_lockfile),
                new_lockfile: Box::new(new_lockfile),
                built_environment_store_paths: store_path,
                schema_bumped: schema_bump,
                former_default_systems_removed,
            })),
            Err(err) => Ok(Err(EnvironmentError::Core(err))),
        }
    }

    /// Atomically upgrade packages in this environment
    ///
    /// First resolve a new lockfile with upgraded packages using the catalog client.
    ///
    /// If `write_lockfile` is true,
    /// build the new environment and replace the existing one with it.
    /// Otherwise, return the computed diff without building or writing anything.
    pub fn upgrade(
        &mut self,
        flox: &Flox,
        groups_or_iids: &[&str],
        write_lockfile: bool,
        out_link_prefix: Option<&Path>,
    ) -> Result<UpgradeResult, EnvironmentError> {
        tracing::debug!(to_upgrade = groups_or_iids.join(","), "upgrading");
        let manifest_without_migrating = self.manifest_without_migrating()?;
        let original_schema = manifest_without_migrating.get_schema_version();

        let (manifest, former_default_systems_removed) =
            without_former_default_systems(self.manifest(flox)?)?;

        Self::ensure_valid_upgrade(groups_or_iids, &manifest)?;
        tracing::debug!("using catalog client to upgrade");

        let mut result = self.upgrade_with_catalog_client(flox, groups_or_iids, &manifest)?;

        if write_lockfile {
            if result.diff().is_empty() {
                return Ok(result);
            }

            if former_default_systems_removed {
                let (store_path, lockfile) = self.transact_with_manifest(
                    &manifest,
                    flox,
                    out_link_prefix,
                    Some(result.new_lockfile),
                )?;
                result.new_lockfile = lockfile;
                result.store_path = Some(store_path);
                return Ok(result);
            }

            // If the merged manifest required a newer schema than the on-disk
            // manifest (e.g. due to outputs migration), migrate the on-disk
            // manifest to match.
            // This must happen after the empty-diff early return above so that
            // a no-op upgrade leaves both the manifest and the lockfile
            // untouched; migrating the manifest without also writing the
            // lockfile would leave the two at diverged schemas.
            self.ensure_manifest_schemas_match(original_schema, &mut result.new_lockfile)?;

            // SAFETY: serde_json::to_string_pretty is only documented to fail if
            // the "Serialize decides to fail, or if T contains a map with non-string keys",
            // neither of which should happen here.
            let lockfile_contents = serde_json::to_string_pretty(&result.new_lockfile).unwrap();

            let store_path =
                self.transact_with_lockfile_contents(lockfile_contents, flox, out_link_prefix)?;
            result.store_path = Some(store_path);
        }

        Ok(result)
    }

    fn ensure_valid_upgrade(
        groups_or_iids: &[&str],
        manifest: &Manifest<Migrated>,
    ) -> Result<(), CoreEnvironmentError> {
        for id in groups_or_iids {
            tracing::debug!(id, "checking that id is a package or group");
            if *id == "toplevel" {
                continue;
            }
            if !manifest.pkg_or_group_found_in_manifest(id) {
                return Err(CoreEnvironmentError::UpgradeFailedCatalog(
                    UpgradeError::PkgNotFound(ManifestError::PkgOrGroupNotFound(id.to_string())),
                ));
            }
        }
        tracing::debug!("checking group membership for requested packages");
        for id in groups_or_iids {
            if manifest.pkg_descriptor_with_id(id).is_none() {
                // We've already checked that the id is a package or group,
                // and if this is None then we know it's a group and therefore
                // we don't need to check what other packages are in the group
                // with this id.
                continue;
            }
            if manifest
                .pkg_belongs_to_non_empty_toplevel_group(id)
                .expect("already checked that package exists")
            {
                return Err(CoreEnvironmentError::UpgradeFailedCatalog(
                    UpgradeError::NonEmptyNamedGroup {
                        pkg: id.to_string(),
                        group: "toplevel".to_string(),
                    },
                ));
            }
            if let Some(group) = manifest
                .pkg_belongs_to_non_empty_named_group(id)
                .expect("already checked that package exists")
            {
                return Err(CoreEnvironmentError::UpgradeFailedCatalog(
                    UpgradeError::NonEmptyNamedGroup {
                        pkg: id.to_string(),
                        group,
                    },
                ));
            }
        }
        Ok(())
    }

    /// Upgrade the given groups or install ids in the environment using the catalog client.
    /// The environment is upgraded by locking the existing manifest
    /// using [LockedManifestCatalog::lock_manifest] with the existing lockfile as a seed,
    /// where the upgraded packages have been filtered out causing them to be re-resolved.
    fn upgrade_with_catalog_client(
        &mut self,
        flox: &Flox,
        groups_or_iids: &[&str],
        manifest: &Manifest<Migrated>,
    ) -> Result<UpgradeResult, EnvironmentError> {
        tracing::debug!(to_upgrade = groups_or_iids.join(","), "upgrading");
        let existing_lockfile = self.existing_lockfile()?;

        // Create a seed lockfile by "unlocking" (i.e. removing the locked entries of)
        // all packages matching the given groups or iids.
        // If no groups or iids are provided, all packages are unlocked.
        let seed_lockfile = existing_lockfile.clone().map(|mut lockfile| {
            LockManifest::unlock_specified_packages_or_groups(&mut lockfile, groups_or_iids);
            lockfile
        });

        let upgraded_lockfile = LockManifest::lock_manifest(
            flox,
            &manifest.as_migrated_typed_only(),
            seed_lockfile.as_ref(),
            &self.include_fetcher,
        )
        .block_on()?;

        let result = UpgradeResult {
            old_lockfile: existing_lockfile,
            new_lockfile: upgraded_lockfile,
            store_path: None,
        };

        Ok(result)
    }

    /// Upgrade environment with latest changes to included environments.
    ///
    /// This just delegates to Lockfile::lock_manifest_with_include_upgrades and
    /// runs locking boilerplate.
    /// The approach here is not symmetric to the implementation of upgrade().
    /// upgrade() modifies the seed lockfile and then locks normally.
    /// We can't take that approach here because the name of an included
    /// environment may not exist until after it has been fetched.
    /// So we can't verify if a requested upgrade can be performed until
    /// after we've fetched all included environments.
    // TODO: this mostly duplicates logic in lock() and upgrade()
    // We could probably factor some of it out.
    pub fn include_upgrade(
        &mut self,
        flox: &Flox,
        to_upgrade: Vec<String>,
        out_link_prefix: Option<&Path>,
    ) -> Result<UpgradeResult, EnvironmentError> {
        tracing::debug!(
            includes = to_upgrade.iter().join(","),
            "upgrading included environments"
        );

        let (manifest, former_default_systems_removed) =
            without_former_default_systems(self.manifest(flox)?)?;

        let existing_lockfile_contents = self.existing_lockfile_contents()?;
        let existing_lockfile =
            Self::parse_existing_lockfile_contents(existing_lockfile_contents.as_deref())?;

        let manifest_without_migrating = self.manifest_without_migrating()?;
        let original_schema = manifest_without_migrating.get_schema_version();

        // This is `mut` because we may need to update the on-disk manifest to match the
        // schema of the merged manifest, and then we'll also have to update the
        // `compose.composer` to match.
        let mut new_lockfile = LockManifest::lock_manifest_with_include_upgrades(
            flox,
            &manifest.as_migrated_typed_only(),
            existing_lockfile.as_ref(),
            &self.include_fetcher,
            Some(to_upgrade),
        )
        .block_on()?;

        // Removing the systems always changes the lockfile, so only changes to
        // the includes decide whether anything is written.
        if former_default_systems_removed {
            let mut result = UpgradeResult {
                old_lockfile: existing_lockfile,
                new_lockfile,
                store_path: None,
            };
            if result.include_diff().is_empty() {
                return Ok(result);
            }
            let (store_path, lockfile) = self.transact_with_manifest(
                &manifest,
                flox,
                out_link_prefix,
                Some(result.new_lockfile),
            )?;
            result.new_lockfile = lockfile;
            result.store_path = Some(store_path);
            return Ok(result);
        }

        // If the merged manifest required a newer schema than the composer's
        // on-disk manifest (due to composition introducing features like
        // explicit outputs), migrate the composer's manifest to match.
        self.ensure_manifest_schemas_match(original_schema, &mut new_lockfile)?;

        let mut result = UpgradeResult {
            old_lockfile: existing_lockfile,
            new_lockfile,
            store_path: None,
        };

        // SAFETY: serde_json::to_string_pretty is only documented to fail if
        // the "Serialize decides to fail, or if T contains a map with non-string keys",
        // neither of which should happen here.
        let lockfile_contents = serde_json::to_string_pretty(&result.new_lockfile).unwrap();

        let environment_lockfile_path = self.lockfile_path();

        if Some(&lockfile_contents) == existing_lockfile_contents.as_ref() {
            debug!(
                ?environment_lockfile_path,
                "lockfile is up to date, skipping write"
            );
            return Ok(result);
        }

        let store_path =
            self.transact_with_lockfile_contents(lockfile_contents, flox, out_link_prefix)?;
        result.store_path = Some(store_path);

        Ok(result)
    }

    /// Makes a temporary copy of the environment so modifications to the manifest
    /// can be applied without modifying the original environment.
    fn writable(
        &mut self,
        tempdir: impl AsRef<Path>,
    ) -> Result<CoreEnvironment<ReadWrite>, CoreEnvironmentError> {
        copy_dir_recursive(&self.env_dir, tempdir.as_ref(), true)
            .map_err(CoreEnvironmentError::MakeTemporaryEnv)?;

        Ok(CoreEnvironment {
            env_dir: tempdir.as_ref().to_path_buf(),
            include_fetcher: self.include_fetcher.clone(),
            _state: ReadWrite {},
        })
    }

    /// Replace the contents of this environment (e.g. `.flox/env`)
    /// with that of another environment.
    ///
    /// This will **not** set any out-links to updated versions of the environment.
    fn replace_with(
        &mut self,
        replacement: CoreEnvironment<ReadWrite>,
    ) -> Result<(), CoreEnvironmentError> {
        let transaction_backup = self.env_dir.with_extension("tmp");

        if transaction_backup.exists() {
            debug!(
                "transaction backup exists: {}",
                transaction_backup.display()
            );
            return Err(CoreEnvironmentError::PriorTransaction(transaction_backup));
        }
        debug!(
            "backing up env: from={}, to={}",
            self.env_dir.display(),
            transaction_backup.display()
        );
        move_dir(&self.env_dir, &transaction_backup)
            .map_err(CoreEnvironmentError::BackupTransaction)?;
        // try to restore the backup if the move fails
        debug!(
            "replacing original env: from={}, to={}",
            replacement.env_dir.display(),
            self.env_dir.display()
        );
        if let Err(err) = copy_dir_recursive(&replacement.env_dir, &self.env_dir, true) {
            debug!(
                "failed to replace env ({}), restoring backup: from={}, to={}",
                err,
                transaction_backup.display(),
                self.env_dir.display(),
            );
            fs::remove_dir_all(&self.env_dir).map_err(CoreEnvironmentError::AbortTransaction)?;
            move_dir(&transaction_backup, &self.env_dir)
                .map_err(CoreEnvironmentError::AbortTransaction)?;
            return Err(CoreEnvironmentError::Move(err));
        }
        debug!("removing backup: path={}", transaction_backup.display());
        fs::remove_dir_all(transaction_backup).map_err(CoreEnvironmentError::RemoveBackup)?;
        Ok(())
    }

    /// Attempt to transactionally replace the manifest contents.
    ///
    /// Passes `out_link_prefix` to the nix build so activation symlinks are
    /// created as part of the single build inside this transaction rather than
    /// requiring a second `build()` call from the caller.
    ///
    /// Note: symlinks are created during the temp-dir build before the directory
    /// swap completes.  If `replace_with` fails after a successful build the
    /// symlinks will have been updated to point at the new store path.  A
    /// follow-up (#4339) replaces the directory-swap model with a file-level
    /// transaction that eliminates this window.
    ///
    /// Pass `precomputed_lockfile` when the caller has already locked
    /// `manifest` (e.g. to validate it before committing) to avoid locking it a
    /// second time here. The caller is responsible for ensuring the lockfile
    /// was produced from `manifest`. Pass `None` to lock within the transaction.
    #[must_use = "don't discard the store path of built environments"]
    fn transact_with_manifest(
        &mut self,
        manifest: &Manifest<Migrated>,
        flox: &Flox,
        out_link_prefix: Option<&Path>,
        precomputed_lockfile: Option<Lockfile>,
    ) -> Result<(BuildEnvOutputs, Lockfile), EnvironmentError> {
        debug!("transaction: validating services block");
        // Deliberately not `validate_depends_on_targets`: `manifest` is the
        // composer's own, and its includes are not merged in until the lock
        // below, so a target contributed by an included environment is absent
        // here and would be reported as a misspelling. The composed manifest is
        // checked when the service config is generated.
        manifest.as_latest_schema().services.validate()?;

        let tempdir =
            tempfile::tempdir_in(&flox.temp_dir).map_err(CoreEnvironmentError::MakeSandbox)?;

        debug!(
            "transaction: making temporary environment in {}",
            tempdir.path().display()
        );
        let mut temp_env = self.writable(&tempdir)?;

        let mut lockfile: Lockfile = match precomputed_lockfile {
            Some(lockfile) => {
                debug!("transaction: reusing precomputed lockfile");
                lockfile
            },
            None => {
                debug!("transaction: locking environment");
                let existing_lockfile = temp_env.existing_lockfile()?;
                temp_env
                    .lock_without_writing(flox, manifest, existing_lockfile.as_ref())?
                    .into()
            },
        };

        debug!("transaction: ensuring manifest schemas match");
        if lockfile.manifest.get_schema_version() != manifest.original_schema()
            && let Some(compose) = lockfile.compose.as_mut()
        {
            compose.composer = manifest.as_migrated_typed_only().as_typed_only();
        }

        debug!("transaction: writing manifest and lockfile");
        let writable_manifest =
            manifest.as_writable_maybe_in_original_schema_with_lockfile(Some(&lockfile))?;
        temp_env.write_manifest_lockfile_pair(&writable_manifest, &lockfile)?;

        debug!("transaction: building environment");
        let store_path = temp_env.build(flox, out_link_prefix)?;

        debug!("transaction: replacing environment");
        self.replace_with(temp_env)?;
        Ok((store_path, lockfile))
    }

    /// Attempt to transactionally replace the lockfile contents
    ///
    /// TODO: this is separate from transact_with_manifest_contents because it
    /// shouldn't have to call lock. Currently build calls lock, but we
    /// shouldn't have to lock a second time.
    #[must_use = "don't discard the store path of built environments"]
    fn transact_with_lockfile_contents(
        &mut self,
        lockfile_contents: impl AsRef<str>,
        flox: &Flox,
        out_link_prefix: Option<&Path>,
    ) -> Result<BuildEnvOutputs, CoreEnvironmentError> {
        let tempdir =
            tempfile::tempdir_in(&flox.temp_dir).map_err(CoreEnvironmentError::MakeSandbox)?;

        debug!(
            "transaction: making temporary environment in {}",
            tempdir.path().display()
        );
        let mut temp_env = self.writable(&tempdir)?;

        debug!("transaction: updating lockfile");
        temp_env.update_lockfile_with_contents(&lockfile_contents)?;

        debug!("transaction: building environment");
        let store_path = temp_env.build(flox, out_link_prefix)?;

        debug!("transaction: replacing environment");
        self.replace_with(temp_env)?;
        Ok(store_path)
    }
}

/// A writable view of an environment directory
///
/// Typically within a temporary directory created by [CoreEnvironment::writable].
/// This is not public to enforce that environments are only edited atomically.
impl CoreEnvironment<ReadWrite> {
    /// Updates the environment manifest with the provided contents
    fn update_manifest(
        &mut self,
        manifest: &Manifest<Writable>,
    ) -> Result<(), CoreEnvironmentError> {
        debug!("writing new manifest to {}", self.manifest_path().display());
        manifest.write_to_file(self.manifest_path())?;
        Ok(())
    }

    /// Updates the environment lockfile with the provided contents
    fn update_lockfile_with_contents(
        &mut self,
        contents: impl AsRef<str>,
    ) -> Result<(), CoreEnvironmentError> {
        debug!("writing lockfile to {}", self.lockfile_path().display());
        let mut contents_with_newline = contents.as_ref().to_string();
        contents_with_newline.push('\n');
        std::fs::write(self.lockfile_path(), contents_with_newline)
            .map_err(CoreEnvironmentError::WriteLockfile)?;
        Ok(())
    }

    /// Updates the environment lockfile with the provided contents
    fn update_lockfile(&mut self, lockfile: &Lockfile) -> Result<(), CoreEnvironmentError> {
        debug!("writing lockfile to {}", self.lockfile_path().display());
        let mut contents =
            serde_json::to_string_pretty(lockfile).expect("lockfile contents should be valid JSON");
        contents.push('\n');
        write_atomically(self.lockfile_path(), contents)
            .map_err(CoreEnvironmentError::WriteLockfileAtomically)?;
        Ok(())
    }

    fn write_manifest_lockfile_pair(
        &mut self,
        manifest: &Manifest<Writable>,
        lockfile: &Lockfile,
    ) -> Result<(), CoreEnvironmentError> {
        self.update_manifest(manifest)?;
        self.update_lockfile(lockfile)?;

        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum EditResult {
    /// The manifest was not modified.
    Unchanged,
    /// The manifest was modified, although the change could be as minimal as
    /// whitespace
    Changed {
        old_lockfile: Box<Option<Lockfile>>,
        new_lockfile: Box<Lockfile>,
        built_environment_store_paths: BuildEnvOutputs,
        /// When the manifest's schema-version was bumped to bring it in line
        /// with the latest supported schema, the (from, to) versions are stored
        /// here so the caller can display a warning to the user.
        schema_bumped: Option<(KnownSchemaVersion, KnownSchemaVersion)>,
        /// Whether `options.systems` were removed from the edited manifest
        /// because they were the former default systems.
        former_default_systems_removed: bool,
    },
}

impl EditResult {
    /// The user needs to re-activate to have changes made to the environment
    /// take effect
    pub fn reactivate_required(&self) -> Result<bool, ManifestError> {
        match self {
            Self::Unchanged => Ok(false),
            Self::Changed {
                old_lockfile,
                new_lockfile,
                ..
            } => {
                let new_migrated = new_lockfile.migrated_manifest()?;
                let new_manifest = new_migrated.as_latest_schema();

                let old_migrated = old_lockfile
                    .as_ref()
                    .as_ref()
                    .map(|lockfile| lockfile.migrated_manifest())
                    .transpose()?;
                let old_manifest = old_migrated.as_ref().map(|m| m.as_latest_schema());

                let hook_changed =
                    old_manifest.and_then(|m| m.hook.as_ref()) != new_manifest.hook.as_ref();
                let vars_changed =
                    old_manifest.map(|m| m.vars.clone()).unwrap_or_default() != new_manifest.vars;
                let profile_changed =
                    old_manifest.and_then(|m| m.profile.as_ref()) != new_manifest.profile.as_ref();

                Ok(hook_changed || vars_changed || profile_changed)
            },
        }
    }
}

#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
pub struct UpgradeResult {
    pub old_lockfile: Option<Lockfile>,
    pub new_lockfile: Lockfile,
    pub store_path: Option<BuildEnvOutputs>,
}

/// Packages that have upgrades in the format
/// packages[install_id][system] = (old_package, new_package)
pub type UpgradeDiff = BTreeMap<String, BTreeMap<String, (LockedPackage, LockedPackage)>>;

/// Packages for a single system that have upgrades in the format
/// packages[install_id] = (old_package, new_package)
pub type SingleSystemUpgradeDiff = BTreeMap<String, (LockedPackage, LockedPackage)>;

impl UpgradeResult {
    /// The groups that some of their packages keep from upgrading, when this
    /// upgrade found nothing to upgrade, found by resolving them once more.
    /// An upgrade that found something sends no request.
    ///
    /// `groups_or_iids` is what the upgrade was asked to upgrade, which
    /// leaves the groups it unlocked to be resolved again. See [HeldBackGroup].
    ///
    /// This only explains an upgrade that found nothing, so a failure to find
    /// the groups is logged and treated as finding none.
    pub fn find_held_back_groups(
        &self,
        flox: &Flox,
        groups_or_iids: &[&str],
    ) -> Vec<HeldBackGroup> {
        if !self.diff().is_empty() {
            return vec![];
        }
        let seed_lockfile = self.old_lockfile.clone().map(|mut lockfile| {
            LockManifest::unlock_specified_packages_or_groups(&mut lockfile, groups_or_iids);
            lockfile
        });
        self.new_lockfile
            .migrated_manifest()
            .map_err(ResolveError::from)
            .and_then(|merged| {
                async {
                    // Memoized by the lock, so this sends no second request.
                    let resolution =
                        LockManifest::resolution_manifest(flox, merged.as_latest_schema()).await?;
                    LockManifest::find_held_back_groups(
                        &resolution,
                        seed_lockfile.as_ref(),
                        &flox.floxhub_client,
                    )
                    .await
                }
                .block_on()
            })
            .unwrap_or_else(|err| {
                tracing::debug!(%err, "couldn't find the packages holding a group back");
                vec![]
            })
    }

    /// Return an iterator over sorted install IDs that have an upgrade
    pub fn packages(&self) -> impl Iterator<Item = String> {
        self.diff().into_keys().sorted()
    }

    /// Return a map of packages that have upgrades in the format
    /// packages[install_id][system] = (old_package, new_package)
    pub fn diff(&self) -> UpgradeDiff {
        diff_lockfiles(self.old_lockfile.as_ref(), &self.new_lockfile)
    }

    /// Return a map of packages that have upgrades in the format
    /// packages[install_id] = (old_package, new_package)
    pub fn diff_for_system(&self, system: &str) -> SingleSystemUpgradeDiff {
        diff_lockfiles_for_system(self.old_lockfile.as_ref(), &self.new_lockfile, system)
    }

    /// Returns the names of includes that were changed
    ///
    /// If an include exists in new_lockfile but not old_lockfile, that is
    /// treated as changed
    pub fn include_diff(&self) -> Vec<String> {
        let old_include = self
            .old_lockfile
            .as_ref()
            .and_then(|old_lockfile| old_lockfile.compose.as_ref())
            .map(|old_compose| &old_compose.include);

        let Some(new_compose) = &self.new_lockfile.compose else {
            return vec![];
        };
        let new_include = &new_compose.include;

        // If there aren't any old locked includes, all includes have been
        // changed
        let Some(old_include) = old_include else {
            return new_include
                .iter()
                .map(|locked_include| locked_include.name.clone())
                .collect();
        };

        new_include
            .iter()
            .filter(|new_locked_include| !old_include.contains(new_locked_include))
            .map(|locked_include| locked_include.name.clone())
            .collect()
    }
}

/// Return the packages whose locked derivation differs between two lockfiles,
/// in the format packages[install_id][system] = (old_package, new_package).
///
/// Shared by `flox upgrade` and `flox install`, which both report how a
/// re-lock moved packages that were already locked.
pub(crate) fn diff_lockfiles(
    old_lockfile: Option<&Lockfile>,
    new_lockfile: &Lockfile,
) -> UpgradeDiff {
    // Record a nested map where you retrieve the locked package
    // via pkgs[install_id][system]
    let previous_packages = if let Some(lockfile) = old_lockfile {
        let mut pkgs_by_id = BTreeMap::new();
        lockfile.packages.iter().for_each(|pkg| {
            let by_system = pkgs_by_id
                .entry(pkg.install_id().to_owned())
                .or_insert(BTreeMap::new());
            by_system.entry(pkg.system().clone()).or_insert(pkg.clone());
        });
        pkgs_by_id
    } else {
        BTreeMap::new()
    };

    let mut pkgs_after_upgrade = {
        let mut pkgs_by_id = BTreeMap::new();
        new_lockfile.packages.iter().for_each(|pkg| {
            let by_system = pkgs_by_id
                .entry(pkg.install_id().to_owned())
                .or_insert(BTreeMap::new());
            by_system.entry(pkg.system().clone()).or_insert(pkg.clone());
        });
        pkgs_by_id
    };

    let mut packages_with_upgrades: UpgradeDiff = BTreeMap::new();

    // In some cases you may encounter a package that was in the old lockfile
    // and isn't in the new lockfile (or isn't present for a certain system).
    // We've encountered this in production, which most likely means that the
    // manifest that was present when initiating the upgrade check was out of
    // sync with its lockfile (i.e. someone edited the manifest through means
    // other than `flox edit`). In those cases we silently ignore the packages
    // (or packages for a certain system) that are no longer present.
    for (prev_install_id, prev_packages_by_system) in previous_packages.into_iter() {
        if let Some(mut after_packages_by_system) = pkgs_after_upgrade.remove(&prev_install_id) {
            for (prev_system, prev_package) in prev_packages_by_system {
                if let Some(after_package) = after_packages_by_system.remove(&prev_system) {
                    // Store paths return None for the derivation,
                    // and we shouldn't say store paths have an upgrade.
                    if prev_package.derivation().is_some()
                        && after_package.derivation().is_some()
                        && prev_package.derivation() != after_package.derivation()
                    {
                        let by_system = packages_with_upgrades
                            .entry(prev_install_id.to_owned())
                            .or_default();
                        by_system.insert(prev_system.to_owned(), (prev_package, after_package));
                    }
                }
            }
        }
    }

    packages_with_upgrades
}

/// Like [diff_lockfiles], restricted to one system, in the format
/// packages[install_id] = (old_package, new_package)
pub fn diff_lockfiles_for_system(
    old_lockfile: Option<&Lockfile>,
    new_lockfile: &Lockfile,
    system: &str,
) -> SingleSystemUpgradeDiff {
    diff_lockfiles(old_lockfile, new_lockfile)
        .into_iter()
        .filter_map(|(install_id, mut by_system)| {
            by_system
                .remove(system)
                .map(|(old_package, new_package)| (install_id, (old_package, new_package)))
        })
        .collect()
}

#[derive(Debug, Error)]
pub enum CoreEnvironmentError {
    #[error(transparent)]
    Manifest(#[from] ManifestError),
    #[error(transparent)]
    Lockfile(#[from] LockfileError),
    // region: immutable manifest errors
    #[error("could not modify manifest")]
    ModifyToml(#[source] TomlEditError),
    #[error("could not deserialize manifest")]
    DeserializeManifest(#[source] toml::de::Error),
    // endregion

    // region: transaction errors
    #[error("could not make temporary directory for transaction")]
    MakeSandbox(#[source] std::io::Error),

    #[error("couldn't write new lockfile contents")]
    WriteLockfileAtomically(#[source] WriteError),
    #[error("couldn't write new lockfile contents")]
    WriteLockfile(#[source] std::io::Error),

    #[error("could not make temporary copy of environment")]
    MakeTemporaryEnv(#[source] std::io::Error),
    /// Thrown when a .flox/env.tmp directory already exists
    #[error("prior transaction in progress -- delete {0} to discard")]
    PriorTransaction(PathBuf),
    #[error("could not create backup for transaction")]
    BackupTransaction(#[source] std::io::Error),
    #[error("Failed to abort transaction; backup could not be moved back into place")]
    AbortTransaction(#[source] std::io::Error),
    #[error("Failed to move modified environment into place")]
    Move(#[source] std::io::Error),
    #[error("Failed to remove transaction backup")]
    RemoveBackup(#[source] std::io::Error),

    // endregion

    // region: mutable manifest errors
    #[error("could not open manifest")]
    OpenManifest(#[source] std::io::Error),
    #[error("could not write manifest")]
    UpdateManifest(#[source] std::io::Error),
    // endregion
    #[error(transparent)]
    Resolve(ResolveError),

    #[error(transparent)]
    BadLockfilePath(CanonicalizeError),

    // todo: refactor upgrade to use `LockedManifest`
    #[error("failed to upgrade environment")]
    UpgradeFailedCatalog(#[source] UpgradeError),
    // endregion
    #[error("could not automatically migrate manifest to version 1")]
    MigrateManifest(#[source] toml_edit::de::Error),

    #[error("failed to create version 1 lock")]
    LockForMigration(#[source] Box<CoreEnvironmentError>),

    #[error(transparent)]
    Services(#[from] ServiceError),

    #[error(transparent)]
    BuildEnv(#[from] BuildEnvError),

    // region: lockfile errors
    #[error("could not open lockfile")]
    ReadLockfile(#[source] std::io::Error),

    /// when parsing the contents of a lockfile into a [LockedManifest]
    #[error("could not parse lockfile")]
    ParseLockfile(#[source] serde_json::Error),

    #[error("authentication error")]
    Auth(#[source] AuthError),
    // endregion
    #[error(transparent)]
    EnvError(#[from] Box<EnvironmentError>),
}

impl CoreEnvironmentError {
    pub fn is_incompatible_system_error(&self) -> bool {
        // incompatible system errors during resolution
        let is_lock_incompatible_system_error = matches!(
            self,
            CoreEnvironmentError::Resolve(ResolveError::ResolutionFailed(failures))
             if failures.0.iter().any(|f| matches!(f, ResolutionFailure::PackageUnavailableOnSomeSystems { .. })));

        // Incompatible system errors during build:
        // either the lockfile explicitly specifies systems and the current
        // system is not in the list, or the lockfile contains packages but
        // none locked for the current system.
        let is_build_incompatible_system_error = matches!(
            self,
            CoreEnvironmentError::BuildEnv(
                BuildEnvError::LockfileIncompatible { .. }
                    | BuildEnvError::LockfileMissingCurrentSystem { .. }
            )
        );

        is_lock_incompatible_system_error || is_build_incompatible_system_error
    }
}

#[cfg(any(test, feature = "tests"))]
pub mod test_helpers {
    use flox_manifest::test_helpers::with_schema;
    use indoc::indoc;

    use super::*;
    use crate::flox::Flox;
    use crate::models::environment::fetcher::test_helpers::mock_include_fetcher;

    pub fn manifest_contents_with_incompatible_system(schema: KnownSchemaVersion) -> String {
        #[cfg(target_os = "macos")]
        let contents = with_schema(schema, indoc! {r#"
            [options]
            systems = [ "x86_64-linux" ]
        "#});
        #[cfg(target_os = "linux")]
        let contents = with_schema(schema, indoc! {r#"
            [options]
            systems = [ "aarch64-darwin" ]
        "#});
        contents
    }

    pub fn manifest_contents_with_latest_schema_and_incompatible_system() -> String {
        manifest_contents_with_incompatible_system(KnownSchemaVersion::latest())
    }

    pub fn manifest_contents_with_schema_and_incompatible_system(
        schema: KnownSchemaVersion,
    ) -> String {
        manifest_contents_with_incompatible_system(schema)
    }

    pub fn manifest_with_incompatible_system() -> Manifest<Validated> {
        Manifest::parse_toml_typed(manifest_contents_with_latest_schema_and_incompatible_system())
            .unwrap()
    }

    pub fn manifest_with_incompatible_system_v1() -> Manifest<Validated> {
        Manifest::parse_toml_typed(manifest_contents_with_schema_and_incompatible_system(
            KnownSchemaVersion::V1,
        ))
        .unwrap()
    }

    pub fn new_core_environment(flox: &Flox, contents: &str) -> CoreEnvironment {
        let env_path = tempfile::tempdir_in(&flox.temp_dir).unwrap().keep();
        fs::write(env_path.join(MANIFEST_FILENAME), contents).unwrap();

        CoreEnvironment::new(&env_path, mock_include_fetcher())
    }

    pub fn new_core_environment_with_lockfile(
        flox: &Flox,
        manifest_contents: &str,
        lockfile_contents: &str,
    ) -> CoreEnvironment {
        let env_path = tempfile::tempdir_in(&flox.temp_dir).unwrap().keep();
        fs::write(env_path.join(MANIFEST_FILENAME), manifest_contents).unwrap();
        fs::write(env_path.join(LOCKFILE_FILENAME), lockfile_contents).unwrap();

        CoreEnvironment::new(&env_path, mock_include_fetcher())
    }

    pub fn new_core_environment_from_env_files(
        flox: &Flox,
        env_files_dir: impl AsRef<Path>,
    ) -> CoreEnvironment {
        let env_files_dir = env_files_dir.as_ref();
        let manifest_contents = fs::read_to_string(env_files_dir.join(MANIFEST_FILENAME)).unwrap();
        let lockfile_contents = fs::read_to_string(env_files_dir.join(LOCKFILE_FILENAME)).unwrap();
        new_core_environment_with_lockfile(flox, &manifest_contents, &lockfile_contents)
    }
}

/// Move the directory at `from` to `to` on the same filesystem.
///
/// On overlayfs, which Docker's overlay2 driver and podman use for container
/// filesystems, renaming a directory that comes from a lower image layer fails
/// with EXDEV unless the mount has `redirect_dir=on`. That is the case for
/// `.flox/env` when `flox init` ran in an earlier image layer or the project
/// was copied into the image. Fall back to copying the directory and removing
/// the original, as `mv` does.
fn move_dir(from: &Path, to: &Path) -> Result<(), std::io::Error> {
    move_dir_with(from, to, |from, to| fs::rename(from, to))
}

/// [move_dir] with the rename it tries first passed in, so tests can make it
/// fail the way overlayfs does.
fn move_dir_with(
    from: &Path,
    to: &Path,
    rename: impl Fn(&Path, &Path) -> Result<(), std::io::Error>,
) -> Result<(), std::io::Error> {
    match rename(from, to) {
        Err(err) if err.kind() == std::io::ErrorKind::CrossesDevices => {
            debug!(
                from = %from.display(),
                to = %to.display(),
                "rename crosses devices, copying instead"
            );
        },
        result => return result,
    }

    // Copy, and leave nothing half-copied behind if that fails.
    if let Err(err) = copy_dir_recursive(from, to, true) {
        let _ = fs::remove_dir_all(to);
        return Err(err);
    }

    // Removing the source may fail after deleting some contents.
    // Preserve the complete destination copy for recovery on failure.
    fs::remove_dir_all(from)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;
    use std::fs::OpenOptions;
    use std::io::Write;
    use std::os::unix::fs::PermissionsExt;
    use std::time::{Duration, SystemTime};

    use flox_core::activate::mode::ActivateMode;
    use flox_manifest::interfaces::AsLatestSchema;
    use flox_manifest::parsed::Inner;
    use flox_manifest::raw::CatalogPackage;
    use flox_manifest::test_helpers::{with_latest_schema, with_schema};
    use flox_test_utils::{GENERATED_DATA, MANUALLY_GENERATED};
    use floxhub_client::FloxhubClient;
    use floxhub_client::client::test_helpers::client_config;
    use httpmock::MockServer;
    use indoc::{formatdoc, indoc};
    use pretty_assertions::assert_eq;
    use tempfile::{TempDir, tempdir_in};
    use test_helpers::{new_core_environment_from_env_files, new_core_environment_with_lockfile};

    use self::test_helpers::new_core_environment;
    use super::*;
    use crate::flox::test_helpers::flox_instance;
    use crate::models::environment::Environment;
    use crate::models::environment::path_environment::PathEnvironment;
    use crate::models::environment::path_environment::test_helpers::new_path_environment_in;
    use crate::models::environment::test_helpers::manifest_with_incompatible_system;
    use crate::providers::catalog::test_helpers::{
        catalog_replay_client,
        recorded_resolve_responses,
    };
    use crate::providers::lock_manifest::{BuildChange, HolderSystems};
    use crate::providers::services::process_compose::SERVICE_CONFIG_FILENAME;
    use crate::utils::serialize_json_with_newline;

    /// Create a CoreEnvironment with an empty manifest (with version = 1)
    fn empty_core_environment() -> (CoreEnvironment, Flox, TempDir) {
        let (flox, tempdir) = flox_instance();

        (new_core_environment(&flox, "version = 1"), flox, tempdir)
    }

    /// Check that `edit` updates the manifest and creates a lockfile
    #[tokio::test(flavor = "multi_thread")]
    #[cfg(feature = "impure-unit-tests")]
    async fn edit_env_creates_manifest_and_lockfile() {
        use crate::providers::catalog::test_helpers::catalog_replay_client;

        let (mut flox, tempdir) = flox_instance();

        let env_path = tempfile::tempdir_in(&tempdir).unwrap();
        fs::write(
            env_path.path().join(MANIFEST_FILENAME),
            with_latest_schema(""),
        )
        .unwrap();

        let mut env_view = CoreEnvironment::new(&env_path, IncludeFetcher {
            base_directory: None,
        });

        let new_env_str = with_latest_schema(&formatdoc! {r#"
            [install]
            hello.pkg-path = "hello"
        "#});

        flox.floxhub_client =
            catalog_replay_client(GENERATED_DATA.join("resolve/hello.yaml")).await;
        env_view.edit(&flox, new_env_str.to_string(), None).unwrap();

        assert_eq!(
            env_view
                .manifest_without_migrating()
                .unwrap()
                .as_writable()
                .to_string(),
            new_env_str
        );
        assert!(env_view.env_dir.join(LOCKFILE_FILENAME).exists());
    }

    /// A no-op with edit against a locked environment returns EditResult::Unchanged
    #[test]
    fn edit_no_op_locked_returns_unchanged() {
        let (flox, _temp_dir_handle) = flox_instance();

        let same_manifest = with_latest_schema("");
        let mut env_view = new_core_environment(&flox, &same_manifest);
        env_view.lock(&flox).unwrap(); // Explicit lock

        let result = env_view.edit(&flox, same_manifest, None).unwrap();
        assert_eq!(result, EditResult::Unchanged);
    }

    /// A no-op with edit against a locked environment with an old schema version
    /// returns EditResult::Unchanged
    #[test]
    fn edit_no_op_locked_old_schema_returns_unchanged() {
        let (flox, _temp_dir_handle) = flox_instance();

        let same_manifest = "version = 1";
        let mut env_view = new_core_environment(&flox, same_manifest);
        env_view.lock(&flox).unwrap(); // Explicit lock

        let result = env_view
            .edit(&flox, same_manifest.to_string(), None)
            .unwrap();
        assert_eq!(result, EditResult::Unchanged);
    }

    /// A no-op with edit against an unlocked environment returns EditResult::Changed
    #[test]
    fn edit_no_op_unlocked_returns_changed() {
        let (flox, _temp_dir_handle) = flox_instance();

        let same_manifest = "version = 1";
        let mut env_view = new_core_environment(&flox, same_manifest);

        let result = env_view
            .edit(&flox, same_manifest.to_string(), None)
            .unwrap();
        assert!(matches!(result, EditResult::Changed { .. }));
    }

    /// Trying to build a manifest with a system other than the current one
    /// results in an error that is_incompatible_system_error()
    #[test]
    fn build_incompatible_system() {
        let (flox, _temp_dir_handle) = flox_instance();
        let mut env_view = new_core_environment(&flox, "");
        let mut temp_env = env_view
            .writable(tempdir_in(&flox.temp_dir).unwrap().keep())
            .unwrap();
        let manifest = manifest_with_incompatible_system().migrate(None).unwrap();
        let maybe_original_schema = manifest.as_writable_maybe_in_original_schema().unwrap();
        temp_env.update_manifest(&maybe_original_schema).unwrap();
        temp_env.lock(&flox).unwrap();
        env_view.replace_with(temp_env).unwrap();

        let result = env_view.build(&flox, None).unwrap_err();

        assert!(result.is_incompatible_system_error());
    }

    #[test]
    fn built_environments_generate_service_config() {
        let (flox, _dir) = flox_instance();

        // Manifest with a services section
        let contents = indoc! {r#"
        version = 1

        [services.foo]
        command = "start foo"
        "#};

        let mut env = new_core_environment(&flox, contents);
        env.lock(&flox).unwrap();

        // Build the environment and verify that the config file exists
        let store_path = env.build(&flox, None).unwrap();
        let config_path = store_path.dev.join(SERVICE_CONFIG_FILENAME);
        assert!(config_path.exists());
    }

    /// Installing hello with edit returns EditResult::Changed and
    /// reactivate_required() returns false
    #[cfg_attr(
        all(target_os = "macos", target_arch = "x86_64"),
        ignore = "catalog recordings don't cover x86_64-darwin"
    )]
    #[tokio::test(flavor = "multi_thread")]
    async fn edit_adding_package_returns_changed() {
        let (mut env_view, mut flox, _temp_dir_handle) = empty_core_environment();

        let new_env_str = formatdoc! {r#"
            version = 1

            [install]
            hello.pkg-path = "hello"
        "#};

        flox.floxhub_client =
            catalog_replay_client(GENERATED_DATA.join("resolve/hello.yaml")).await;
        let result = env_view.edit(&flox, new_env_str.to_string(), None).unwrap();

        assert!(matches!(result, EditResult::Changed { .. }));
        assert!(!result.reactivate_required().unwrap());
    }

    /// After adding a hook with edit, reactivate_required returns true
    #[test]
    fn edit_adding_hook_returns_reactivate_required() {
        let (mut env_view, flox, _temp_dir_handle) = empty_core_environment();

        let new_env_str = r#"
        version = 1

        [hook]
        on-activate = ""
        "#;

        let result = env_view.edit(&flox, new_env_str.to_string(), None).unwrap();

        assert!(result.reactivate_required().unwrap());
    }

    /// Check that with an empty list of packages to upgrade, all packages are upgraded
    #[cfg_attr(
        all(target_os = "macos", target_arch = "x86_64"),
        ignore = "catalog recordings don't cover x86_64-darwin"
    )]
    #[tokio::test(flavor = "multi_thread")]
    async fn upgrade_with_empty_list_upgrades_all() {
        let (mut env_view, mut flox, _temp_dir_handle) = empty_core_environment();

        flox.floxhub_client =
            catalog_replay_client(GENERATED_DATA.join("resolve/old_hello.yaml")).await;
        env_view
            .install(
                &[PackageToInstall::Catalog(
                    CatalogPackage::from_str("hello").unwrap(),
                )],
                &flox,
                None,
            )
            .unwrap();

        flox.floxhub_client =
            catalog_replay_client(GENERATED_DATA.join("resolve/hello.yaml")).await;

        let manifest = env_view.manifest(&flox).unwrap();
        let upgraded_packages = env_view
            .upgrade_with_catalog_client(&flox, &[], &manifest)
            .unwrap()
            .diff();

        assert!(upgraded_packages.len() == 1);
    }

    /// With fd 8.3.1 keeping the group on the 2022-01-25 revision, nothing
    /// upgrades, and resolving the group once more, asking for candidate pages,
    /// shows that the newest revision has no build of fd that the environment
    /// can use.
    ///
    /// Serves the two responses recorded for this environment. The recording
    /// keeps both requests without their query strings, so the second response
    /// is only served to the request that asks for candidate pages.
    #[cfg_attr(
        all(target_os = "macos", target_arch = "x86_64"),
        ignore = "catalog recordings don't cover x86_64-darwin"
    )]
    #[tokio::test(flavor = "multi_thread")]
    async fn find_held_back_groups_finds_package_holding_group_back() {
        let (mut flox, _temp_dir_handle) = flox_instance();
        let mut responses = recorded_resolve_responses(
            GENERATED_DATA.join("resolve/upgrade_dry_run_fd_8_3_1_hello.yaml"),
        );
        let upgraded = responses.remove(1);
        let locked = responses.remove(0);
        let server = MockServer::start_async().await;
        let with_candidate_page = server.mock(|when, then| {
            when.method("POST")
                .path("/api/v1/catalog/resolve")
                .query_param("candidate_pages", "1");
            then.status(200).json_body(upgraded);
        });
        let without_candidate_page = server.mock(|when, then| {
            when.method("POST").path("/api/v1/catalog/resolve");
            then.status(200).json_body(locked);
        });
        flox.floxhub_client = FloxhubClient::new(client_config(&server.base_url())).unwrap();
        let mut env_view = new_core_environment_from_env_files(
            &flox,
            GENERATED_DATA.join("envs/fd_8_3_1_hello_before_upgrade"),
        );
        let result = env_view.upgrade(&flox, &[], false, None).unwrap();
        without_candidate_page.assert_calls(1);
        with_candidate_page.assert_calls(0);

        let held_back_groups = result.find_held_back_groups(&flox, &[]);

        without_candidate_page.assert_calls(1);
        with_candidate_page.assert_calls(1);
        assert_eq!(held_back_groups, vec![HeldBackGroup {
            group: "toplevel".to_string(),
            holding_back: BTreeMap::from([("fd".to_string(), HolderSystems {
                without_build: BTreeSet::from([
                    "aarch64-darwin".to_string(),
                    "aarch64-linux".to_string(),
                    "x86_64-linux".to_string(),
                ]),
                with_build: BTreeSet::new(),
            })]),
            different_builds: BTreeMap::from([(
                "hello".to_string(),
                BTreeMap::from([
                    ("aarch64-darwin".to_string(), BuildChange {
                        version: "2.10".to_string(),
                        newest_version: "2.12.3".to_string(),
                    }),
                    ("aarch64-linux".to_string(), BuildChange {
                        version: "2.10".to_string(),
                        newest_version: "2.12.3".to_string(),
                    }),
                    ("x86_64-linux".to_string(), BuildChange {
                        version: "2.10".to_string(),
                        newest_version: "2.12.3".to_string(),
                    }),
                ])
            )]),
        }]);
    }

    /// The explanation is optional: when the second resolve fails, there are
    /// no groups to report.
    #[cfg_attr(
        all(target_os = "macos", target_arch = "x86_64"),
        ignore = "catalog recordings don't cover x86_64-darwin"
    )]
    #[tokio::test(flavor = "multi_thread")]
    async fn find_held_back_groups_finds_none_when_second_resolve_fails() {
        let (mut flox, _temp_dir_handle) = flox_instance();
        let server = MockServer::start_async().await;
        let with_candidate_page = server.mock(|when, then| {
            when.method("POST")
                .path("/api/v1/catalog/resolve")
                .query_param("candidate_pages", "1");
            then.status(500);
        });
        server.mock(|when, then| {
            when.method("POST").path("/api/v1/catalog/resolve");
            then.status(200).json_body(
                recorded_resolve_responses(GENERATED_DATA.join("resolve/curl_hello.yaml"))
                    .remove(0),
            );
        });
        flox.floxhub_client = FloxhubClient::new(client_config(&server.base_url())).unwrap();
        let mut env_view = new_core_environment(&flox, indoc! {r#"
            version = 1

            [install]
            curl.pkg-path = "curl"
            hello.pkg-path = "hello"
        "#});
        env_view.lock(&flox).unwrap();
        let result = env_view.upgrade(&flox, &[], false, None).unwrap();

        let held_back_groups = result.find_held_back_groups(&flox, &[]);

        with_candidate_page.assert_calls(1);
        assert_eq!(held_back_groups, vec![]);
    }

    /// An upgrade that found something has nothing left to explain, so no
    /// request is sent, even for a group of several packages.
    #[cfg_attr(
        all(target_os = "macos", target_arch = "x86_64"),
        ignore = "catalog recordings don't cover x86_64-darwin"
    )]
    #[tokio::test(flavor = "multi_thread")]
    async fn find_held_back_groups_sends_nothing_when_something_upgrades() {
        let (mut flox, _temp_dir_handle) = flox_instance();
        let mut env_view = new_core_environment(&flox, indoc! {r#"
            version = 1

            [install]
            curl.pkg-path = "curl"
            hello.pkg-path = "hello"
        "#});
        flox.floxhub_client =
            catalog_replay_client(GENERATED_DATA.join("resolve/curl_hello.yaml")).await;
        env_view.lock(&flox).unwrap();
        let upgrade_server = MockServer::start_async().await;
        upgrade_server.mock(|when, then| {
            when.method("POST").path("/api/v1/catalog/resolve");
            then.status(200).json_body(
                recorded_resolve_responses(
                    GENERATED_DATA.join("resolve/curl_three_systems_after_hello.yaml"),
                )
                .remove(0),
            );
        });
        flox.floxhub_client =
            FloxhubClient::new(client_config(&upgrade_server.base_url())).unwrap();
        let result = env_view.upgrade(&flox, &[], false, None).unwrap();
        assert!(!result.diff().is_empty());
        let server = MockServer::start_async().await;
        let any_resolve = server.mock(|when, then| {
            when.method("POST").path("/api/v1/catalog/resolve");
            then.status(500);
        });
        flox.floxhub_client = FloxhubClient::new(client_config(&server.base_url())).unwrap();

        let held_back_groups = result.find_held_back_groups(&flox, &[]);

        any_resolve.assert_calls(0);
        assert_eq!(held_back_groups, vec![]);
    }

    /// replacing an environment should fail if a backup exists
    #[test]
    fn detects_existing_backup() {
        let (_flox, tempdir) = flox_instance();

        let env_path = tempfile::tempdir_in(&tempdir).unwrap();
        let sandbox_path = tempfile::tempdir_in(&tempdir).unwrap();
        fs::create_dir(env_path.path().with_extension("tmp")).unwrap();

        let mut env_view = CoreEnvironment::new(&env_path, IncludeFetcher {
            base_directory: None,
        });
        let temp_env = env_view.writable(&sandbox_path).unwrap();

        let err = env_view
            .replace_with(temp_env)
            .expect_err("Should fail if backup exists");

        assert!(matches!(err, CoreEnvironmentError::PriorTransaction(_)));
    }

    /// On overlayfs, as in Docker and podman containers, renaming a directory
    /// that comes from a lower image layer fails with EXDEV. Moving the
    /// environment out of the way for a transaction must still work there.
    /// Simulates that rename failure and checks the directory and its
    /// contents end up at the destination and are gone from the source.
    #[test]
    fn move_dir_falls_back_to_copy_on_cross_device_rename() {
        let tempdir = tempfile::tempdir().unwrap();
        let from = tempdir.path().join("env");
        let to = tempdir.path().join("env.tmp");
        fs::create_dir_all(from.join("subdir")).unwrap();
        fs::write(from.join(MANIFEST_FILENAME), "version = 1\n").unwrap();
        fs::write(from.join("subdir").join("file"), "contents").unwrap();

        move_dir_with(&from, &to, |_, _| {
            Err(std::io::Error::from(std::io::ErrorKind::CrossesDevices))
        })
        .unwrap();

        assert!(!from.exists(), "the source should be removed");
        assert_eq!(
            fs::read_to_string(to.join(MANIFEST_FILENAME)).unwrap(),
            "version = 1\n"
        );
        assert_eq!(
            fs::read_to_string(to.join("subdir").join("file")).unwrap(),
            "contents"
        );
    }

    /// creating backup should fail if env is readonly
    #[test]
    #[ignore = "On Ubuntu github runners this moving a read only directory succeeds.
        thread 'models::environment::core_environment::tests::fails_to_create_backup' panicked at 'Should fail to create backup: dir is readonly: 40555: ()'"]
    fn fails_to_create_backup() {
        let (_flox, tempdir) = flox_instance();

        let env_path = tempfile::tempdir_in(&tempdir).unwrap();
        let sandbox_path = tempfile::tempdir_in(&tempdir).unwrap();

        let mut env_path_permissions = fs::metadata(env_path.path()).unwrap().permissions();
        env_path_permissions.set_readonly(true);

        // force fail by setting dir readonly
        fs::set_permissions(&env_path, env_path_permissions.clone()).unwrap();

        let mut env_view = CoreEnvironment::new(&env_path, IncludeFetcher {
            base_directory: None,
        });
        let temp_env = env_view.writable(&sandbox_path).unwrap();

        let err = env_view.replace_with(temp_env).expect_err(&format!(
            "Should fail to create backup: dir is readonly: {:o}",
            env_path_permissions.mode()
        ));

        assert!(
            matches!(err, CoreEnvironmentError::BackupTransaction(err) if err.kind() == std::io::ErrorKind::PermissionDenied)
        );
    }

    /// linking an environment should set a gc-root
    #[tokio::test(flavor = "multi_thread")]
    #[cfg(feature = "impure-unit-tests")]
    async fn build_flox_environment_and_links() {
        let (mut flox, tempdir) = flox_instance();

        let env_path = tempfile::tempdir_in(&tempdir).unwrap();
        fs::write(env_path.path().join(MANIFEST_FILENAME), formatdoc! {r#"
                version = 1

                [install]
                hello.pkg-path = "hello"
            "#})
        .unwrap();

        let mut env_view = CoreEnvironment::new(&env_path, IncludeFetcher {
            base_directory: None,
        });

        flox.floxhub_client =
            catalog_replay_client(GENERATED_DATA.join("resolve/hello.yaml")).await;

        let out_link = env_path.path().with_extension("out-link");
        std::fs::create_dir_all(&out_link).expect("create out-link dir");
        let out_link = CanonicalPath::new(&out_link).expect("canonicalize out-link dir");

        env_view.lock(&flox).expect("locking should succeed");
        // Use a prefix so nix writes <prefix>-dev and <prefix>-run symlinks.
        let prefix = out_link.join("env");
        env_view
            .build(&flox, Some(&prefix))
            .expect("build should succeed");

        // very rudimentary check that the environment manifest built correctly
        // and linked to the out-link.
        assert!(out_link.join("env-dev").join("bin/hello").exists());
    }

    #[test]
    fn v1_does_not_need_relock() {
        let (flox, _temp_dir_handle) = flox_instance();
        let environment =
            new_core_environment_from_env_files(&flox, GENERATED_DATA.join("envs/hello"));
        assert!(environment.lockfile_if_up_to_date().unwrap().is_some());
    }

    #[test]
    fn modified_v1_needs_relock() {
        let (flox, _temp_dir_handle) = flox_instance();
        let manifest_contents =
            fs::read_to_string(MANUALLY_GENERATED.join("empty").join(MANIFEST_FILENAME)).unwrap();
        let lockfile_contents =
            fs::read_to_string(GENERATED_DATA.join("envs/hello").join(LOCKFILE_FILENAME)).unwrap();
        let environment =
            new_core_environment_with_lockfile(&flox, &manifest_contents, &lockfile_contents);
        assert!(environment.lockfile_if_up_to_date().unwrap().is_none());
    }

    /// Set the mtime of `path` to an hour ago and return the mtime as stored.
    ///
    /// Filesystem timestamps can be coarser than the gap between two writes,
    /// so a rewrite straight after an edit may keep the same mtime.
    /// Backdating first means any rewrite shows up as a changed mtime.
    /// The filesystem may also truncate the time it stores, so read it back
    /// rather than returning the requested time.
    fn backdate_mtime(path: &Path) -> SystemTime {
        fs::File::options()
            .write(true)
            .open(path)
            .unwrap()
            .set_modified(SystemTime::now() - Duration::from_secs(60 * 60))
            .unwrap();
        path.metadata().unwrap().modified().unwrap()
    }

    #[test]
    fn lock_does_not_write_lockfile_if_unchanged() {
        let (flox, _temp_dir_handle) = flox_instance();
        let mut environment =
            new_core_environment_from_env_files(&flox, GENERATED_DATA.join("envs/hello"));

        let mtime_original = backdate_mtime(&environment.lockfile_path());

        let _ = environment.lock(&flox).unwrap();

        let mtime_after = environment
            .lockfile_path()
            .metadata()
            .unwrap()
            .modified()
            .unwrap();

        assert_eq!(mtime_after, mtime_original);
    }

    /// Locking an environment should not write a lockfile if the contents are
    /// semantically equivalent to the existing lockfile.
    #[test]
    fn lock_skips_write_if_formatting_changes() {
        let (flox, _temp_dir_handle) = flox_instance();
        let mut environment =
            new_core_environment_from_env_files(&flox, GENERATED_DATA.join("envs/hello"));

        // add some whitespace to the file
        {
            let mut lockfile = OpenOptions::new()
                .read(true)
                .append(true)
                .open(environment.lockfile_path())
                .unwrap();

            writeln!(lockfile, "\n\n\n",).unwrap();
        }

        let mtime_original = backdate_mtime(&environment.lockfile_path());

        let _ = environment.lock(&flox).unwrap();

        let mtime_after = environment
            .lockfile_path()
            .metadata()
            .unwrap()
            .modified()
            .unwrap();

        assert_eq!(mtime_after, mtime_original);
    }

    /// Locking an environment should write a lockfile if the contents change
    /// semantically compared to the existing lockfile
    #[test]
    fn lock_writes_if_modified() {
        let (flox, _temp_dir_handle) = flox_instance();
        let mut environment =
            new_core_environment_from_env_files(&flox, GENERATED_DATA.join("envs/hello"));

        // Make a non-formatting change to the lock
        {
            let mut lockfile = environment.existing_lockfile().unwrap().unwrap();
            let mut manifest = lockfile.migrated_manifest().unwrap();
            manifest.as_latest_schema_mut().options.activate.mode = Some(ActivateMode::Dev);
            lockfile.manifest = manifest.into();
            let lockfile_contents = serialize_json_with_newline(&lockfile).unwrap();
            let lockfile_path = environment.lockfile_path();
            let mut file = OpenOptions::new().write(true).open(lockfile_path).unwrap();
            file.write_all(lockfile_contents.as_bytes()).unwrap();
        }

        let mtime_original = backdate_mtime(&environment.lockfile_path());

        let _ = environment.lock(&flox).unwrap();

        let mtime_after = environment
            .lockfile_path()
            .metadata()
            .unwrap()
            .modified()
            .unwrap();

        assert_ne!(mtime_after, mtime_original);
    }

    #[test]
    fn edit_fails_when_daemon_has_no_shutdown_command() {
        let (flox, _dir) = flox_instance();
        let initial_manifest = with_latest_schema("");
        let mut env = new_core_environment(&flox, &initial_manifest);
        let bad_manifest = with_latest_schema(indoc! {r#"
            [services.bad]
            command = "cmd"
            is-daemon = true
            shutdown.command = "cmd" # we're going to delete this
        "#});
        let mut manifest = Manifest::parse_and_migrate(bad_manifest, None).unwrap();
        manifest
            .as_latest_schema_mut()
            .services
            .inner_mut()
            .get_mut("bad")
            .unwrap()
            .shutdown = None;
        let res = env.transact_with_manifest(&manifest, &flox, None, None);
        assert!(matches!(
            res,
            Err(EnvironmentError::ManifestError(
                ManifestError::InvalidServiceConfig(_)
            ))
        ));
    }

    #[test]
    fn lock_doesnt_migrate_backwards_compatible_manifest() {
        let (flox, tmpdir) = flox_instance();
        let manifest_contents = with_schema(KnownSchemaVersion::V1, "");
        let original_manifest = Manifest::parse_toml_typed(&manifest_contents).unwrap();
        let mut env = new_core_environment(&flox, &manifest_contents);
        let mut writable_env = env.writable(tmpdir.path()).unwrap();
        writable_env
            .update_manifest(&original_manifest.as_writable())
            .unwrap();
        writable_env.lock(&flox).unwrap();
        let post_lock_manifest = writable_env.manifest_without_migrating().unwrap();
        assert_eq!(
            original_manifest.as_writable().to_string(),
            post_lock_manifest.as_writable().to_string()
        );
    }

    // -------------------------------------------------------------------------
    // Cross-release coverage: a lockfile produced by an earlier Flox release
    // must still be honored by the current release. Two guarantees are tested:
    //
    //   - the up-to-date predicate accepts a prior-release lockfile as-is, so
    //     upgrading Flox does not force a spurious re-lock; and
    //   - re-locking the same manifest reproduces the prior-release lockfile
    //     byte-for-byte, so lockfile serialization stays stable across releases.
    //
    // Fixtures live in test_data/manually_generated/prior_release_baselines/
    // and are captured by the `regen-prior-release-fixtures` Justfile recipe.
    // -------------------------------------------------------------------------

    /// The up-to-date predicate must accept a v1-schema lockfile produced by an
    /// older Flox release. Reuses `migration_baselines/v1/hello` as that input,
    /// the oldest schema the current release still supports.
    #[test]
    fn lockfile_if_up_to_date_accepts_prior_release_v1_schema() {
        let (flox, _temp) = flox_instance();

        let lockfile_path = MANUALLY_GENERATED.join("migration_baselines/v1/hello/manifest.lock");
        let lockfile_contents = fs::read_to_string(&lockfile_path).expect(
            "migration_baselines/v1/hello/manifest.lock must exist; \
             this is the v1-schema prior-release fixture",
        );

        // The v1/hello lockfile embeds:
        //   version = 1
        //   [install]
        //   hello.pkg-path = "hello"
        //
        // Explicit [hook] and [profile] sections are needed because the
        // lockfile JSON serialises those fields as `{}` rather than omitting
        // them, so the TOML deserialization must produce the same
        // Option<T>::Some(T::default()) values.
        let manifest_contents = indoc! {r#"
            version = 1

            [install]
            hello.pkg-path = "hello"

            [hook]

            [profile]
        "#};

        let environment =
            new_core_environment_with_lockfile(&flox, manifest_contents, &lockfile_contents);

        let result = environment
            .lockfile_if_up_to_date()
            .expect("lockfile_if_up_to_date must not error on the v1/hello fixture");

        assert!(
            result.is_some(),
            "the current predicate classified the v1-schema prior-release lockfile \
             as stale; either the predicate regressed or the lockfile schema \
             changed and the fixture needs refreshing",
        );
    }

    /// The up-to-date predicate must accept a plain (single, uncomposed)
    /// prior-release lockfile paired with its manifest, without forcing a
    /// re-lock.
    ///
    /// The fixture keeps the `options.systems` that `flox init` wrote before
    /// x86_64-darwin was retired, so this also covers such an environment
    /// activating without its manifest being rewritten.
    #[test]
    fn lockfile_if_up_to_date_accepts_prior_release_plain() {
        let (flox, _temp) = flox_instance();

        let base = MANUALLY_GENERATED
            .join("prior_release_baselines")
            .join("plain");
        let manifest_contents =
            fs::read_to_string(base.join("manifest.toml")).expect("plain manifest.toml must exist");
        let lockfile_contents = fs::read_to_string(base.join("manifest.lock")).expect(
            "plain manifest.lock must exist; \
             run 'just regen-prior-release-fixtures' to capture it",
        );

        let environment =
            new_core_environment_with_lockfile(&flox, &manifest_contents, &lockfile_contents);

        let result = environment
            .lockfile_if_up_to_date()
            .expect("lockfile_if_up_to_date must not error on the plain fixture");

        assert!(
            result.is_some(),
            "the current predicate classified a plain prior-release lockfile as \
             stale, which would force a spurious re-lock on activate",
        );
    }

    /// The up-to-date predicate must accept a composed (one include)
    /// prior-release lockfile without forcing a re-lock.
    ///
    /// The prior pin must be >= v1.12.0: earlier releases had the
    /// `compose.composer` schema-version drift bug (fixed in #4180), which
    /// stored the composer as `schema-version: "1.11.0"` instead of preserving
    /// `version = 1`, causing the predicate to classify it stale.
    #[test]
    fn lockfile_if_up_to_date_accepts_prior_release_with_include() {
        let (flox, _temp) = flox_instance();

        let base = MANUALLY_GENERATED
            .join("prior_release_baselines")
            .join("with_include")
            .join("parent");
        let manifest_contents = fs::read_to_string(base.join("manifest.toml"))
            .expect("with_include parent manifest.toml must exist");
        let lockfile_contents = fs::read_to_string(base.join("manifest.lock")).expect(
            "with_include parent manifest.lock must exist; \
             run 'just regen-prior-release-fixtures' to capture it",
        );

        let environment =
            new_core_environment_with_lockfile(&flox, &manifest_contents, &lockfile_contents);

        let result = environment
            .lockfile_if_up_to_date()
            .expect("lockfile_if_up_to_date must not error on the with_include fixture");

        assert!(
            result.is_some(),
            "the current predicate classified a composed prior-release lockfile \
             as stale, which would force a spurious re-lock on activate",
        );
    }

    /// Re-locking a plain manifest under the current release must reproduce
    /// the prior-release lockfile byte-for-byte (lockfile serialization
    /// stability).
    ///
    /// This uses the plain shape without `options.systems`: the `plain`
    /// fixture has the former default systems, which locking now removes.
    /// The fixture installs no packages, so locking makes no catalog requests
    /// and runs offline; no replay client is needed.
    #[tokio::test(flavor = "multi_thread")]
    async fn locking_matches_prior_release_plain() {
        let (flox, _temp) = flox_instance();

        let base = MANUALLY_GENERATED
            .join("prior_release_baselines")
            .join("plain_default_systems");

        let manifest_contents = fs::read_to_string(base.join("manifest.toml"))
            .expect("plain_default_systems manifest.toml must exist");
        let expected_lockfile_bytes = fs::read(base.join("manifest.lock")).expect(
            "plain_default_systems manifest.lock must exist; run 'just regen-prior-release-fixtures'",
        );

        // Create an env with only the manifest (no lockfile) so lock() runs.
        let mut env = new_core_environment(&flox, &manifest_contents);
        env.lock(&flox)
            .expect("lock should succeed offline (no packages to resolve)");

        let produced = fs::read(env.lockfile_path()).expect("lockfile must exist after lock");

        assert_eq!(
            produced, expected_lockfile_bytes,
            "re-locking the plain manifest did not reproduce the prior-release \
             lockfile byte-for-byte; lockfile serialization changed across \
             releases",
        );
    }

    /// Re-locking a composed environment under the current release must
    /// reproduce the prior-release lockfile byte-for-byte.
    ///
    /// Set up as a real `PathEnvironment` composer with a sibling `included`
    /// env (matching the fixture's `dir = "../included"` layout) so the include
    /// resolves. Neither env installs packages, so locking runs offline.
    ///
    /// The prior pin must be >= v1.12.0: earlier releases had the
    /// `compose.composer` schema-version drift bug (fixed in #4180), whose
    /// lockfile output the current release cannot reproduce byte-for-byte.
    #[test]
    fn locking_matches_prior_release_with_include() {
        let (flox, _temp) = flox_instance();

        let base = MANUALLY_GENERATED
            .join("prior_release_baselines")
            .join("with_include");

        let parent_manifest = fs::read_to_string(base.join("parent").join("manifest.toml"))
            .expect("with_include parent manifest.toml must exist");
        let included_manifest = fs::read_to_string(base.join("included").join("manifest.toml"))
            .expect("with_include included manifest.toml must exist");
        let expected_lockfile_bytes = fs::read(base.join("parent").join("manifest.lock")).expect(
            "with_include parent manifest.lock must exist; \
             run 'just regen-prior-release-fixtures'",
        );

        // `composer` and `included` must be siblings so `../included` resolves.
        let workdir = tempdir_in(&flox.temp_dir).unwrap();
        let mut included =
            new_path_environment_in(&flox, &included_manifest, workdir.path().join("included"));
        included
            .lockfile(&flox)
            .expect("included env should lock offline (no packages)");

        let mut composer =
            new_path_environment_in(&flox, &parent_manifest, workdir.path().join("composer"));
        composer
            .lockfile(&flox)
            .expect("composed env should lock offline (no packages)");

        let produced = fs::read(
            composer
                .lockfile_path(&flox)
                .expect("composer lockfile path"),
        )
        .expect("composer lockfile must exist after lock");

        assert_eq!(
            produced, expected_lockfile_bytes,
            "locking the composed environment under the current release did not \
             byte-match the prior-release lockfile. The prior pin must be >= v1.12.0 \
             (post-#4180 composer-drift fix); re-capture via \
             'just regen-prior-release-fixtures'."
        );
    }

    /// The `options.systems` line `flox init` used to write into every
    /// manifest.
    const FORMER_DEFAULT_SYSTEMS_LINE: &str =
        r#"systems = ["aarch64-darwin", "aarch64-linux", "x86_64-darwin", "x86_64-linux"]"#;

    /// A lockfile that is up to date with `manifest_contents` and has no
    /// packages, as a Flox that still supported x86_64-darwin would write it.
    fn lockfile_without_packages(manifest_contents: &str) -> String {
        let lockfile = Lockfile {
            manifest: Manifest::parse_toml_typed(manifest_contents)
                .unwrap()
                .as_typed_only(),
            ..Default::default()
        };
        serialize_json_with_newline(&lockfile).unwrap()
    }

    /// The message of the error that locking failed with.
    fn resolve_error_message(err: EnvironmentError) -> String {
        match err {
            EnvironmentError::Core(CoreEnvironmentError::Resolve(err)) => err.to_string(),
            err => panic!("expected a resolve error, got {err:?}"),
        }
    }

    /// Locking removes the former default systems from manifest.toml, keeping
    /// the comment above them, and records a lockfile that stays up to date
    /// with the rewritten manifest, so later activations don't lock again.
    #[test]
    fn lock_removes_former_default_systems() {
        let (flox, _tempdir) = flox_instance();
        let mut env = new_core_environment(
            &flox,
            &with_latest_schema(formatdoc! {"
                [options]
                # Systems that environment is compatible with
                {FORMER_DEFAULT_SYSTEMS_LINE}
            "}),
        );

        env.lock(&flox).unwrap();

        expect_test::expect![[r#"
            schema-version = "1.19.0"

            [options]
            # Systems that environment is compatible with

        "#]]
        .assert_eq(&fs::read_to_string(env.manifest_path()).unwrap());
        assert!(env.lockfile_if_up_to_date().unwrap().is_some());
    }

    /// Activating an environment whose lockfile is up to date doesn't lock it,
    /// so the former default systems neither change nor fail.
    #[test]
    fn ensure_locked_keeps_former_default_systems_of_up_to_date_lockfile() {
        let (flox, _tempdir) = flox_instance();
        let manifest_contents = with_latest_schema(formatdoc! {"
            [options]
            {FORMER_DEFAULT_SYSTEMS_LINE}
        "});
        let mut env = new_core_environment_with_lockfile(
            &flox,
            &manifest_contents,
            &lockfile_without_packages(&manifest_contents),
        );

        let result = env.ensure_locked(&flox).unwrap();

        assert!(matches!(result, LockResult::Unchanged(_)));
        assert_eq!(
            fs::read_to_string(env.manifest_path()).unwrap(),
            manifest_contents
        );
    }

    /// Locking again with an up to date lockfile, as install and uninstall do
    /// before changing the manifest, leaves the manifest alone, so that a
    /// managed environment's checkout still matches its generation.
    #[test]
    fn lock_keeps_former_default_systems_of_up_to_date_lockfile() {
        let (flox, _tempdir) = flox_instance();
        let manifest_contents = with_latest_schema(formatdoc! {"
            [options]
            {FORMER_DEFAULT_SYSTEMS_LINE}
        "});
        let mut env = new_core_environment_with_lockfile(
            &flox,
            &manifest_contents,
            &lockfile_without_packages(&manifest_contents),
        );

        env.lock(&flox).unwrap();

        assert_eq!(
            fs::read_to_string(env.manifest_path()).unwrap(),
            manifest_contents
        );
    }

    /// Any other mention of x86_64-darwin fails to lock, says what to remove,
    /// and leaves the manifest alone.
    #[test]
    fn lock_rejects_retired_system() {
        let cases = [
            (
                indoc! {r#"
                    [options]
                    systems = ["aarch64-darwin", "x86_64-darwin"]
                "#},
                indoc! {"
                    Flox no longer supports 'x86_64-darwin', but 'options.systems' includes it.
                    Remove 'x86_64-darwin' from 'options.systems' with 'flox edit'."},
            ),
            (
                indoc! {r#"
                    [install]
                    hello.pkg-path = "hello"
                    hello.systems = ["x86_64-darwin"]
                "#},
                indoc! {"
                    Flox no longer supports 'x86_64-darwin', but 'install.hello.systems' includes it.
                    Remove 'x86_64-darwin' from 'install.hello.systems' with 'flox edit'."},
            ),
            (
                indoc! {r#"
                    [install]
                    hello.flake = "github:NixOS/nixpkgs#hello"
                    hello.systems = ["aarch64-darwin", "x86_64-darwin"]
                "#},
                indoc! {"
                    Flox no longer supports 'x86_64-darwin', but 'install.hello.systems' includes it.
                    Remove 'x86_64-darwin' from 'install.hello.systems' with 'flox edit'."},
            ),
        ];
        for (manifest_body, expected_message) in cases {
            let (flox, _tempdir) = flox_instance();
            let manifest_contents = with_latest_schema(manifest_body);
            let mut env = new_core_environment(&flox, &manifest_contents);

            let err = env.lock(&flox).unwrap_err();

            assert_eq!(resolve_error_message(err), expected_message);
            assert_eq!(
                fs::read_to_string(env.manifest_path()).unwrap(),
                manifest_contents
            );
        }
    }

    /// An edit that keeps the former default systems of the manifest it edits
    /// removes them, and reports that it did.
    #[test]
    fn edit_removes_former_default_systems_the_edit_kept() {
        let (flox, _tempdir) = flox_instance();
        let manifest_contents = with_latest_schema(formatdoc! {"
            [options]
            {FORMER_DEFAULT_SYSTEMS_LINE}
        "});
        let mut env = new_core_environment_with_lockfile(
            &flox,
            &manifest_contents,
            &lockfile_without_packages(&manifest_contents),
        );
        let edited = with_latest_schema(formatdoc! {r#"
            [vars]
            FOO = "bar"

            [options]
            {FORMER_DEFAULT_SYSTEMS_LINE}
        "#});

        let result = env.edit(&flox, edited, None).unwrap();

        let EditResult::Changed {
            former_default_systems_removed,
            ..
        } = result
        else {
            panic!("expected the edit to change the environment");
        };
        assert!(former_default_systems_removed);
        expect_test::expect![[r#"
            schema-version = "1.19.0"

            [vars]
            FOO = "bar"

            [options]

        "#]]
        .assert_eq(&fs::read_to_string(env.manifest_path()).unwrap());
    }

    /// Systems an edit adds are the user's choice, so x86_64-darwin in them
    /// fails to lock, even as the former default systems.
    #[test]
    fn edit_rejects_retired_system_the_edit_adds() {
        let systems_lines = [
            FORMER_DEFAULT_SYSTEMS_LINE,
            r#"systems = ["aarch64-darwin", "x86_64-darwin"]"#,
        ];
        for systems_line in systems_lines {
            let (mut env, flox, _tempdir) = empty_core_environment();
            let edited = with_latest_schema(formatdoc! {"
                [options]
                {systems_line}
            "});

            let err = env.edit(&flox, edited, None).unwrap_err();

            assert_eq!(resolve_error_message(err), indoc! {"
                Flox no longer supports 'x86_64-darwin', but 'options.systems' includes it.
                Remove 'x86_64-darwin' from 'options.systems' with 'flox edit'."});
        }
    }

    /// Write an environment that a composer next to it includes as
    /// `../included`, locked as a Flox that still supported x86_64-darwin
    /// would lock it.
    fn included_locked_before_retirement(flox: &Flox, workdir: &Path, manifest_contents: &str) {
        let included = new_path_environment_in(flox, manifest_contents, workdir.join("included"));
        fs::write(
            included.lockfile_path(flox).unwrap(),
            lockfile_without_packages(manifest_contents),
        )
        .unwrap();
    }

    /// A composer in `workdir` that includes `../included`.
    fn composer_of_included(flox: &Flox, workdir: &Path) -> PathEnvironment {
        new_path_environment_in(
            flox,
            &with_latest_schema(indoc! {r#"
                [include]
                environments = [{ dir = "../included" }]
            "#}),
            workdir.join("composer"),
        )
    }

    /// The composer can't rewrite an included environment, so it merges the
    /// include's former default systems as if they were unset.
    #[test]
    fn lock_merges_former_default_systems_of_include_as_unset() {
        let (flox, _tempdir) = flox_instance();
        let workdir = tempdir_in(&flox.temp_dir).unwrap();
        let included_manifest = with_latest_schema(formatdoc! {"
            [options]
            {FORMER_DEFAULT_SYSTEMS_LINE}
        "});
        included_locked_before_retirement(&flox, workdir.path(), &included_manifest);
        let mut composer = composer_of_included(&flox, workdir.path());

        let lockfile: Lockfile = composer.lockfile(&flox).unwrap().into();

        assert_eq!(
            lockfile
                .migrated_manifest()
                .unwrap()
                .as_latest_schema()
                .options
                .systems,
            None
        );
    }

    /// Any other mention of x86_64-darwin in an included environment fails to
    /// lock the composer, naming the included environment.
    #[test]
    fn lock_rejects_retired_system_of_include() {
        let cases = [
            (
                indoc! {r#"
                    [options]
                    systems = ["aarch64-darwin", "x86_64-darwin"]
                "#},
                indoc! {"
                    Flox no longer supports 'x86_64-darwin', but 'options.systems' of included environment 'included' includes it.
                    Change it in that environment, or override it with 'flox edit'."},
            ),
            (
                indoc! {r#"
                    [install]
                    hello.pkg-path = "hello"
                    hello.systems = ["x86_64-darwin"]
                "#},
                indoc! {"
                    Flox no longer supports 'x86_64-darwin', but 'install.hello.systems' of included environment 'included' includes it.
                    Change it in that environment, or override it with 'flox edit'."},
            ),
        ];
        for (included_body, expected_message) in cases {
            let (flox, _tempdir) = flox_instance();
            let workdir = tempdir_in(&flox.temp_dir).unwrap();
            let included_manifest = with_latest_schema(included_body);
            included_locked_before_retirement(&flox, workdir.path(), &included_manifest);
            let mut composer = composer_of_included(&flox, workdir.path());

            let err = composer.lockfile(&flox).unwrap_err();

            assert_eq!(resolve_error_message(err), expected_message);
        }
    }

    #[test]
    fn corrupt_lockfile_heals_on_read_and_relock() {
        let (flox, _temp_dir_handle) = flox_instance();
        let manifest_contents = with_latest_schema("");
        let mut env =
            new_core_environment_with_lockfile(&flox, &manifest_contents, "{not valid json");

        assert_eq!(env.existing_lockfile().unwrap(), None);
        assert_eq!(env.lockfile_if_up_to_date().unwrap(), None);

        env.lock(&flox).unwrap();
        let healed = env
            .existing_lockfile()
            .unwrap()
            .expect("lock should replace corrupt manifest.lock");
        assert_eq!(env.lockfile_if_up_to_date().unwrap(), Some(healed));
    }

    #[test]
    fn unsupported_lockfile_version_is_not_treated_as_absent() {
        let (flox, _temp_dir_handle) = flox_instance();
        let env = new_core_environment(&flox, &with_latest_schema(""));
        fs::write(env.lockfile_path(), r#"{"lockfile-version": 2}"#).unwrap();

        let err = env.existing_lockfile().unwrap_err();
        assert!(
            matches!(
                err,
                CoreEnvironmentError::Lockfile(LockfileError::ParseJson(_))
            ),
            "expected ParseJson error, got: {err:?}"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn corrupt_lockfile_heals_on_upgrade() {
        let (flox, _temp_dir_handle) = flox_instance();
        let manifest_contents = with_latest_schema("");
        let mut env = new_core_environment(&flox, &manifest_contents);
        let manifest = env.manifest(&flox).unwrap();
        fs::write(env.lockfile_path(), "{not valid json").unwrap();

        let result = env
            .upgrade_with_catalog_client(&flox, &[], &manifest)
            .unwrap();
        assert_eq!(result.old_lockfile, None);
    }

    #[test]
    fn parse_existing_lockfile_contents_heals_corrupt_json() {
        let (flox, _temp_dir_handle) = flox_instance();
        let mut env = new_core_environment(&flox, &with_latest_schema(""));
        env.lock(&flox).unwrap();
        let valid_contents = env.existing_lockfile_contents().unwrap().unwrap();
        let expected_lockfile = env.existing_lockfile().unwrap();

        assert_eq!(
            CoreEnvironment::<ReadOnly>::parse_existing_lockfile_contents(None).unwrap(),
            None
        );
        assert_eq!(
            CoreEnvironment::<ReadOnly>::parse_existing_lockfile_contents(Some("{corrupt"))
                .unwrap(),
            None
        );
        assert_eq!(
            CoreEnvironment::<ReadOnly>::parse_existing_lockfile_contents(Some(&valid_contents))
                .unwrap(),
            expected_lockfile
        );
    }

    #[test]
    fn transact_with_manifest_does_not_leak_sandbox_tempdir_on_failure() {
        let (flox, _dir) = flox_instance();
        let initial_manifest = with_latest_schema("");
        let mut env = new_core_environment(&flox, &initial_manifest);

        let before_entries: BTreeSet<_> = fs::read_dir(&flox.temp_dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();

        // Trigger a failure inside `transact_with_manifest` after the sandbox
        // TempDir is created (via `BuildEnv` stub failure / lock failure).
        let failing_manifest = with_latest_schema(indoc! {r#"
            [include]
            environments = [{ dir = "missing-include" }]
        "#});
        let migrated = Manifest::parse_and_migrate(failing_manifest, None).unwrap();
        let err = env
            .transact_with_manifest(&migrated, &flox, None, None)
            .unwrap_err();
        assert!(
            matches!(err, EnvironmentError::Recoverable(_)),
            "unexpected error: {err:?}"
        );

        let after_entries: BTreeSet<_> = fs::read_dir(&flox.temp_dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        assert_eq!(after_entries, before_entries);
    }
}
