use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fmt::Display;
use std::path::PathBuf;
use std::str::FromStr;

use flox_core::Version;
use flox_core::data::System;
use flox_manifest::compose::shallow::ShallowMerger;
use flox_manifest::compose::{CompositeManifest, ManifestMerger, MergeError};
use flox_manifest::interfaces::{
    AsLatestSchema,
    AsTypedOnlyManifest,
    OriginalSchemaVersion,
    PackageLookup,
    SchemaVersion,
};
use flox_manifest::lockfile::{
    Compose,
    LockedInclude,
    LockedPackage,
    LockedPackageCatalog,
    LockedPackageFlake,
    LockedPackageStorePath,
    Lockfile,
};
use flox_manifest::parsed::common::{
    Allows,
    DEFAULT_GROUP_NAME,
    DEFAULT_PRIORITY,
    IncludeDescriptor,
    KnownSchemaVersion,
};
use flox_manifest::parsed::latest::{
    ManifestLatest,
    ManifestPackageDescriptor,
    PackageDescriptorCatalog,
    PkgGroups,
};
use flox_manifest::parsed::{Inner, latest};
use flox_manifest::raw::{
    MANIFEST_INSTALL_KEY,
    MANIFEST_OPTIONS_KEY,
    MANIFEST_SYSTEMS_KEY,
    RETIRED_SYSTEM,
    is_former_default_systems,
};
use flox_manifest::{Manifest, ManifestError, MigratedTypedOnly};
use floxhub_client::{
    CatalogPage,
    FloxhubClientError,
    MessageLevel,
    MsgAttrPathNotFoundNotFoundForAllSystems,
    MsgAttrPathNotFoundNotInCatalog,
    MsgAttrPathNotFoundSystemsNotOnSamePage,
    MsgConstraintsTooTight,
    MsgUnknown,
    MsgVersionNotFound,
    PackageGroup,
    PackageResolutionInfo,
    ResolutionMessage,
    ResolvedPackageGroup,
    StabilityAvailability,
};
use indent::{indent_all_by, indent_by};
use indoc::formatdoc;
use itertools::{Either, Itertools};
use reqwest::StatusCode;
use serde::{Deserialize, Serialize};
use tracing::{debug, instrument};

use crate::flox::Flox;
use crate::models::environment::fetcher::IncludeFetcher;
use crate::models::environment::{CoreEnvironmentError, EnvironmentError};
use crate::providers::catalog::{UnknownStabilityError, check_stability_available};
use crate::providers::default_systems::DefaultSystemsError;
use crate::providers::flake_installable_locker::{
    FlakeInstallableError,
    FlakeInstallableToLock,
    InstallableLocker,
};

#[derive(Debug, thiserror::Error)]
pub enum ResolveError {
    #[error("failed to resolve packages")]
    CatalogResolve(#[from] floxhub_client::ResolveError),

    #[error(transparent)]
    DefaultSystems(#[from] DefaultSystemsError),

    // todo: this should probably part of some validation logic of the manifest file
    //       rather than occurring during the locking process creation
    #[error("unrecognized system type: {0}")]
    UnrecognizedSystem(String),

    #[error("resolution failed: {0}")]
    ResolutionFailed(ResolutionFailures),

    #[error("{}", unknown_stability_message(setting, stability, available, *in_include))]
    UnknownStability {
        setting: StabilitySetting,
        stability: String,
        available: Vec<String>,
        /// Whether an included environment, rather than the manifest being
        /// locked, sets the stability.
        in_include: bool,
    },

    #[error("{}", retired_system_message(setting, include.as_deref()))]
    RetiredSystem {
        setting: RetiredSystemSetting,
        /// The included environment the setting comes from, if the manifest
        /// being locked doesn't set it.
        include: Option<String>,
    },

    /// Never raised for [RETIRED_SYSTEM], which [ResolveError::RetiredSystem]
    /// reports before resolution, so this never advises adding it.
    // todo: this should probably part of some validation logic of the manifest file
    //       rather than occurring during the locking process creation
    #[error(
        "'{install_id}' specifies disabled or unknown system '{system}' (enabled systems: {enabled_systems}).\n\nAdd '{system}' to 'options.systems' in manifest.toml",
        enabled_systems=enabled_systems.join(", ")
    )]
    SystemUnavailableInManifest {
        install_id: String,
        system: String,
        enabled_systems: Vec<String>,
    },

    #[error(
        "The package '{0}' has license '{1}' which is not in the list of allowed licenses.\n\nAllow this license by adding it to 'options.allow.licenses' in manifest.toml"
    )]
    LicenseNotAllowed(String, String),
    #[error(
        "The package '{0}' is marked as broken.\n\nAllow broken packages by setting 'options.allow.broken = true' in manifest.toml"
    )]
    BrokenNotAllowed(String),
    #[error(
        "The package '{0}' has an unfree license.\n\nAllow unfree packages by setting 'options.allow.unfree = true' in manifest.toml"
    )]
    UnfreeNotAllowed(String),

    #[error("Corrupt manifest; couldn't find flake package descriptor for locked install_id '{0}'")]
    MissingPackageDescriptor(String),

    #[error(transparent)]
    LockFlakeNixError(FlakeInstallableError),
    #[error("catalog returned install id not in manifest: {0}")]
    InstallIdNotInManifest(String),

    #[error(transparent)]
    Manifest(#[from] ManifestError),
}

/// Where a pkg-group's stability is set.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum StabilitySetting {
    /// `pkg-groups.<group>.stability`
    PkgGroup(String),
    /// `options.stability`, which applies to every pkg-group that doesn't
    /// set its own.
    Options,
}

impl StabilitySetting {
    /// The setting that decides the stability of `group` in `manifest`.
    fn for_group(manifest: &ManifestLatest, group: &str) -> Self {
        if manifest.group_stability_override(group).is_some() {
            Self::PkgGroup(group.to_string())
        } else {
            Self::Options
        }
    }

    /// The table of the manifest that holds the setting, with the group name
    /// quoted if it isn't a bare key, e.g. `pkg-groups."v1.2"`.
    fn table(&self) -> String {
        match self {
            Self::PkgGroup(group) => PkgGroups::key_path(group),
            Self::Options => "options".to_string(),
        }
    }

    /// Whether an included environment, rather than `composer`, sets this
    /// setting to `stability`. The composer's settings win over its
    /// includes', so it sets the stability if it has any value for the
    /// setting.
    fn is_set_by_include(&self, stability: &str, composer: &ManifestLatest) -> bool {
        let composer_stability = match self {
            Self::PkgGroup(group) => composer.group_stability_override(group),
            Self::Options => composer.options.stability.as_deref(),
        };
        composer_stability != Some(stability)
    }
}

/// What to do about a stability that an included environment sets, ending
/// without punctuation so that the caller can continue the sentence.
///
/// The composer's settings win over its includes', so it can override a
/// stability that an include sets.
fn included_stability_step(location: &str) -> String {
    formatdoc! {"
        An included environment sets {location}.
        Change it in that environment, or override it with 'flox edit'"}
}

fn unknown_stability_message(
    setting: &StabilitySetting,
    stability: &str,
    available: &[String],
    in_include: bool,
) -> String {
    let (subject, location) = match setting {
        StabilitySetting::PkgGroup(group) => (
            format!("for pkg-group '{group}'"),
            format!("'{}.stability'", PkgGroups::key_path(group)),
        ),
        StabilitySetting::Options => (
            "in 'options.stability'".to_string(),
            "'options.stability'".to_string(),
        ),
    };
    let next_step = if in_include {
        format!("{}.", included_stability_step(&location))
    } else {
        format!("Change {location} with 'flox edit'.")
    };
    formatdoc! {"
        Stability '{stability}' {subject} does not exist.
        Available stabilities are: {available}
        {next_step}",
        available = available.join(", "),
    }
}

/// A setting that names [RETIRED_SYSTEM].
#[derive(Debug, Clone, PartialEq)]
pub enum RetiredSystemSetting {
    /// `options.systems`
    Options,
    /// `install.<INSTALL_ID>.systems`
    Package(String),
}

impl RetiredSystemSetting {
    fn key_path(&self) -> String {
        match self {
            Self::Options => format!("{MANIFEST_OPTIONS_KEY}.{MANIFEST_SYSTEMS_KEY}"),
            Self::Package(install_id) => format!(
                "{MANIFEST_INSTALL_KEY}.{}.{MANIFEST_SYSTEMS_KEY}",
                toml_edit::Key::new(install_id.as_str())
            ),
        }
    }

    /// The first setting of `manifest` that names [RETIRED_SYSTEM].
    ///
    /// Store paths are left out: a store path is built for exactly the system
    /// its `systems` names, so there is nothing to remove from that list short
    /// of the package itself.
    fn find(manifest: &ManifestLatest) -> Option<Self> {
        let names_retired = |systems: Option<&Vec<String>>| {
            systems.is_some_and(|s| s.iter().any(|s| s == RETIRED_SYSTEM))
        };
        if names_retired(manifest.options.systems.as_ref()) {
            return Some(Self::Options);
        }
        manifest
            .install
            .inner()
            .iter()
            .find(|(_, descriptor)| {
                let systems = match descriptor {
                    ManifestPackageDescriptor::Catalog(descriptor) => &descriptor.systems,
                    ManifestPackageDescriptor::FlakeRef(descriptor) => &descriptor.systems,
                    ManifestPackageDescriptor::StorePath(_) => return false,
                };
                names_retired(systems.as_ref())
            })
            .map(|(install_id, _)| Self::Package(install_id.clone()))
    }

    /// Whether `manifest` contributes this setting's value to `merged`.
    fn is_set_by(&self, manifest: &ManifestLatest, merged: &ManifestLatest) -> bool {
        match self {
            Self::Options => manifest.options.systems == merged.options.systems,
            Self::Package(install_id) => {
                let descriptor = manifest.install.inner().get(install_id);
                descriptor.is_some() && descriptor == merged.install.inner().get(install_id)
            },
        }
    }
}

fn retired_system_message(setting: &RetiredSystemSetting, include: Option<&str>) -> String {
    let location = format!("'{}'", setting.key_path());
    match include {
        None => formatdoc! {"
            Flox no longer supports '{RETIRED_SYSTEM}', but {location} includes it.
            Remove '{RETIRED_SYSTEM}' from {location} with 'flox edit'."},
        Some(include) => formatdoc! {"
            Flox no longer supports '{RETIRED_SYSTEM}', but {location} of included environment '{include}' includes it.
            Change it in that environment, or override it with 'flox edit'."},
    }
}

/// Drop `merged.options.systems` if it came from an included environment and
/// is the systems `flox init` used to write into every manifest.
///
/// This runs after the merge, on the merged value, so each include's
/// `options.systems` keeps the priority it was written with. The composer's
/// own systems are left alone: [CoreEnvironment::lock] removes those, and an
/// edit that adds them is an error.
///
/// [CoreEnvironment::lock]: crate::models::environment::CoreEnvironment::lock
///
/// The composer can't rewrite an included environment's manifest, so the
/// former default systems are dropped only for the merge, with no message.
fn without_included_former_default_systems(
    mut merged: ManifestLatest,
    composer: &ManifestLatest,
) -> ManifestLatest {
    if composer.options.systems.is_none()
        && is_former_default_systems(merged.options.systems.as_deref())
    {
        merged.options.systems = None;
    }
    merged
}

/// Errors that occur during merging a manifest that flox edit can recover from
#[derive(Debug, thiserror::Error)]
pub enum RecoverableMergeError {
    #[error(transparent)]
    Merge(MergeError),

    #[error("failed to fetch environment '{include}'")]
    Fetch {
        include: IncludeDescriptor,
        #[source]
        err: Box<EnvironmentError>,
    },

    #[error(
        "cannot include environment since its manifest and lockfile are out of sync\n\
         \n\
         To resolve this issue run 'flox edit -d {0}' and retry\n"
    )]
    PathOutOfSync(PathBuf),

    #[error(
        "cannot include environment since it has changes not yet synced to a generation.\n\
         \n\
         To resolve this issue, run either\n\
         * 'flox edit -d {0} --sync' to commit your local changes to a new generation\n\
         * 'flox edit -d {0} --reset' to discard your local changes and reset to the latest generation\n"
    )]
    ManagedOutOfSync(PathBuf),

    /// Use this error when we don't need an error type to reuse in multiple places
    #[error("{0}")]
    Catchall(String),

    #[error("remote environments cannot include local environments")]
    RemoteCannotIncludeLocal,

    #[error("internal error: failed to migrate manifest: {0}")]
    Migration(#[source] ManifestError),
}

#[derive(Debug, Clone)]
pub enum LockResult {
    /// Locking produced a new Lockfile.
    /// The change could be a minimal as whitespace.
    Changed(Lockfile),
    /// Locking did not produce a new Lockfile.
    Unchanged(Lockfile),
}

impl From<LockResult> for Lockfile {
    fn from(result: LockResult) -> Self {
        match result {
            LockResult::Changed(lockfile) => lockfile,
            LockResult::Unchanged(lockfile) => lockfile,
        }
    }
}

/// A package group that resolved to an older catalog revision than the
/// newest one available to it, because of some of its packages.
///
/// The newest revision available to a group is the newest page of the group's
/// stability that has a candidate for at least one of its packages
/// (`get_candidate_derivations` in flox/floxhub at
/// src/catalog-server/catalog_server/db/catalog_db.py).
/// A group resolves to the newest page that lists every package of the group
/// on every system it is resolved for (`GroupResolver` in the same
/// repository's src/catalog-server/catalog_server/core/resolver.py), so the
/// packages a newer page doesn't list keep all the others on the older page.
/// The catalog lists a package on a page only if it passes every check there:
/// missing builds, version, unfree, broken, insecure and license. A package
/// that isn't listed is therefore not necessarily unknown to the catalog.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HeldBackGroup {
    pub group: String,
    /// The packages that the newest revision available to the group doesn't
    /// list on some or all of the systems the group resolved them on, by
    /// install ID.
    pub holding_back: BTreeMap<String, HolderSystems>,
    /// The group's other packages that the newest revision lists with a
    /// different build than the resolved one, by install ID and system.
    ///
    /// A different build can be an upgrade, a rebuild of the same version, or
    /// an older version.
    pub different_builds: BTreeMap<String, BTreeMap<System, BuildChange>>,
}

/// The systems a package resolved on, split by whether the newest revision
/// lists it for them.
///
/// These are the systems the package was requested for, so a `systems` list
/// on the package in the manifest has already limited them.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct HolderSystems {
    /// Systems the newest revision doesn't list the package for.
    pub without_build: BTreeSet<System>,
    /// Systems the newest revision lists the package for.
    pub with_build: BTreeSet<System>,
}

/// The versions of a package's resolved build and of its different build on
/// the newest revision, on one system.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BuildChange {
    pub version: String,
    pub newest_version: String,
}

/// Whether the catalog flags `package` as lacking a confirmed pre-built copy
/// where it expects one.
///
/// The catalog sets `missing_builds` on a package that is unfree, insecure or
/// broken as well, but it expects a build only for one that is none of those
/// (a flag it hasn't set counts as false)
/// (`Checker.check_missing_builds` in flox/floxhub at
/// src/catalog-server/catalog_server/core/resolver.py).
fn expects_build_missing(package: &PackageResolutionInfo) -> bool {
    package.missing_builds == Some(true)
        && !package.unfree.unwrap_or(false)
        && !package.insecure.unwrap_or(false)
        && !package.broken.unwrap_or(false)
}

/// The packages a page lists, by install ID and system.
fn packages_by_install_id_and_system(
    page: &CatalogPage,
) -> BTreeMap<(&str, System), &PackageResolutionInfo> {
    page.packages
        .iter()
        .flatten()
        .map(|package| {
            (
                (package.install_id.as_str(), package.system.to_string()),
                package,
            )
        })
        .collect()
}

impl HeldBackGroup {
    /// Compare the page `group` resolved to with the newest page the catalog
    /// sent for it, by install ID and system.
    ///
    /// Returns `None` unless the newest page doesn't list a package that the
    /// resolved page has and lists a different build of another. That includes
    /// when the catalog sent no page newer than the resolved one, which is
    /// also the case when the resolved page is the newest.
    ///
    /// Also returns `None` when the newest page lists a package with an
    /// expected build missing ([expects_build_missing]). The catalog passes
    /// such a package only when no page passed the strict resolution of the
    /// whole group (`GroupResolver.smart_resolver` in flox/floxhub at
    /// src/catalog-server/catalog_server/core/resolver.py), so the group
    /// without its holders needn't resolve to that page.
    fn find(group: &ResolvedPackageGroup) -> Option<Self> {
        let resolved = group.page.as_ref()?;
        let newest = group
            .candidate_pages
            .iter()
            .filter(|candidate| candidate.page > resolved.page)
            .max_by_key(|candidate| candidate.page)?;
        let resolved = packages_by_install_id_and_system(resolved);
        let newest = packages_by_install_id_and_system(newest);
        if newest
            .values()
            .any(|package| expects_build_missing(package))
        {
            return None;
        }

        let mut holding_back: BTreeMap<String, HolderSystems> = BTreeMap::new();
        for (install_id, system) in resolved.keys() {
            let systems = holding_back.entry(install_id.to_string()).or_default();
            if newest.contains_key(&(*install_id, system.clone())) {
                systems.with_build.insert(system.clone());
            } else {
                systems.without_build.insert(system.clone());
            }
        }
        holding_back.retain(|_, systems| !systems.without_build.is_empty());

        let mut different_builds: BTreeMap<String, BTreeMap<System, BuildChange>> = BTreeMap::new();
        for ((install_id, system), package) in &resolved {
            let Some(newer) = newest.get(&(*install_id, system.clone())) else {
                continue;
            };
            if holding_back.contains_key(*install_id) || newer.derivation == package.derivation {
                continue;
            }
            different_builds
                .entry(install_id.to_string())
                .or_default()
                .insert(system.clone(), BuildChange {
                    version: package.version.clone(),
                    newest_version: newer.version.clone(),
                });
        }

        (!holding_back.is_empty() && !different_builds.is_empty()).then(|| Self {
            group: group.name.clone(),
            holding_back,
            different_builds,
        })
    }
}

/// A provider responsible for operations responsible for locking manifests,
/// which includes extracting and organizing constraints from the manifest
/// and an optionally pre-existing lockfile.
pub struct LockManifest;

/// The merged manifest, unchanged, with the systems resolution locks for.
#[derive(Debug, Clone)]
pub struct ResolutionManifest {
    manifest: ManifestLatest,
    systems: Vec<String>,
}

impl ResolutionManifest {
    pub fn manifest(&self) -> &ManifestLatest {
        &self.manifest
    }

    /// `options.systems` if the manifest sets it, otherwise the catalog's
    /// default, or none for a manifest that installs nothing.
    pub fn systems(&self) -> &[String] {
        &self.systems
    }

    #[cfg(test)]
    pub(crate) fn with_systems(manifest: ManifestLatest, systems: Vec<String>) -> Self {
        Self { manifest, systems }
    }
}

impl LockManifest {
    /// The systems to lock `merged` for. The catalog is asked only when the
    /// manifest sets no `options.systems` and installs something.
    pub(crate) async fn resolution_manifest(
        flox: &Flox,
        merged: &ManifestLatest,
    ) -> Result<ResolutionManifest, ResolveError> {
        let systems = match &merged.options.systems {
            Some(systems) => systems.clone(),
            None if merged.install.inner().is_empty() => vec![],
            None => flox.default_systems().await?.to_vec(),
        };
        Ok(ResolutionManifest {
            manifest: merged.clone(),
            systems,
        })
    }

    #[allow(clippy::type_complexity)]
    fn seed_mapping(
        maybe_seed: Option<&Lockfile>,
    ) -> Result<
        HashMap<(&str, &str), (latest::ManifestPackageDescriptor, &LockedPackage)>,
        ManifestError,
    > {
        if let Some(lockfile) = maybe_seed {
            Self::make_seed_mapping(lockfile)
        } else {
            Ok(HashMap::new())
        }
    }

    /// Creates package groups from a flat map of (catalog) install descriptors
    ///
    /// A group is created for each unique combination of (`descriptor.package_group` ｘ `descriptor.systems``).
    /// If descriptor.systems is [None], a group for each of `resolution.systems()` is created for each `package_group`.
    /// Each group contains a list of package descriptors that belong to that group.
    ///
    /// `seed_lockfile` is used to provide existing derivations for packages that are already locked,
    /// e.g. by a previous lockfile.
    /// These packages are used to constrain the resolution.
    /// If a package in `manifest` does not have a corresponding package in `seed_lockfile`,
    /// that package will be unconstrained, allowing a first install.
    ///
    /// As package groups only apply to catalog descriptors,
    /// this function **ignores other [ManifestPackageDescriptor] variants**.
    /// Those are expected to be locked separately.
    ///
    /// Greenkeeping: this function seem to return a [Result]
    /// only due to parsing [System] strings to [PackageSystem].
    /// If we restricted systems earlier with a common `System` type,
    /// fallible conversions like that would be unnecessary,
    /// or would be pushed higher up.
    fn collect_resolution_package_groups(
        resolution: &ResolutionManifest,
        seed: Option<&Lockfile>,
    ) -> Result<impl Iterator<Item = PackageGroup>, ResolveError> {
        let manifest = resolution.manifest();
        let seed_locked_packages = Self::seed_mapping(seed)?;
        let seed_manifest = seed.map(Lockfile::migrated_manifest).transpose()?;
        let pkgs_by_group = manifest.catalog_pkgs_by_group();
        let maybe_licenses = manifest
            .options
            .allow
            .licenses
            .clone()
            .and_then(|licenses| {
                if licenses.is_empty() {
                    None
                } else {
                    Some(licenses)
                }
            });
        let pkg_systems = |install_id: &str, pkg: &PackageDescriptorCatalog| {
            let available_systems = resolution.systems();
            let package_systems = pkg.systems.as_deref();
            for system in package_systems.into_iter().flatten() {
                if !available_systems.contains(system) {
                    return Err(ResolveError::SystemUnavailableInManifest {
                        install_id: install_id.to_string(),
                        system: system.to_string(),
                        enabled_systems: available_systems.iter().map(|s| s.to_string()).collect(),
                    });
                }
            }
            package_systems
                .unwrap_or(available_systems)
                .iter()
                .sorted()
                .map(|s| {
                    floxhub_client::PackageSystem::from_str(s)
                        .map_err(|_| ResolveError::UnrecognizedSystem(s.to_string()))
                })
                .collect::<Result<Vec<_>, _>>()
        };

        let mut map: BTreeMap<String, PackageGroup> = BTreeMap::new();

        for (group_name, pkgs) in pkgs_by_group.iter() {
            let stability = manifest.group_stability(group_name);
            // Stability selects the catalog page that the whole group
            // resolves against, so changing it invalidates every package in
            // the group, not only those whose descriptors changed.
            let stability_changed = seed_manifest.as_ref().is_some_and(|seed_manifest| {
                seed_manifest.as_latest_schema().group_stability(group_name) != stability
            });
            let group = map
                .entry(group_name.clone())
                .or_insert_with(|| PackageGroup {
                    descriptors: vec![],
                    name: group_name.clone(),
                    stability: stability.map(str::to_string),
                });
            let group_descriptors = &mut group.descriptors;
            for (id, desc) in pkgs.iter() {
                let systems = pkg_systems(id.as_str(), desc)?;
                for system in systems {
                    // If the package was just added to the manifest, it will be missing in the seed,
                    // which is derived from the _previous_ lockfile.
                    // In this case, the derivation will be None, and the package will be unconstrained.
                    //
                    // If the package was already locked, but the descriptor has changed in a way
                    // that invalidates the existing resolution, the derivation will be None.
                    //
                    // If the package was locked from a flake installable before
                    // it needs to be re-resolved with the catalog, so the derivation will be None.
                    let locked_derivation = seed_locked_packages
                        .get(&(id.as_str(), system.to_string().as_str()))
                        .filter(|(descriptor, _)| {
                            !stability_changed
                                && !descriptor.invalidates_existing_resolution(&desc.into())
                        })
                        .and_then(|(_, locked_package)| locked_package.as_catalog_package_ref())
                        .map(|locked_package| locked_package.derivation.clone());

                    let descriptor = floxhub_client::PackageDescriptor {
                        install_id: id.clone(),
                        attr_path: desc.pkg_path.clone(),
                        derivation: locked_derivation,
                        version: desc.version.clone(),
                        allow_pre_releases: manifest.options.semver.allow_pre_releases,
                        allow_broken: manifest.options.allow.broken,
                        // TODO: add support for insecure
                        allow_insecure: None,
                        allow_unfree: manifest.options.allow.unfree,
                        allow_missing_builds: None,
                        allowed_licenses: maybe_licenses.clone(),
                        systems: vec![system],
                    };

                    group_descriptors.push(descriptor);
                }
            }
        }
        Ok(map.into_values())
    }

    /// Merge included environments, resolve the merged manifest, and return the resulting lockfile
    ///
    /// Already resolved packages will not be re-resolved,
    /// and already fetched includes will not be re-fetched.
    pub async fn lock_manifest(
        flox: &Flox,
        manifest: &Manifest<MigratedTypedOnly>,
        seed_lockfile: Option<&Lockfile>,
        include_fetcher: &IncludeFetcher,
    ) -> Result<Lockfile, EnvironmentError> {
        Self::lock_manifest_with_include_upgrades(
            flox,
            manifest,
            seed_lockfile,
            include_fetcher,
            None,
        )
        .await
    }

    /// Lock, upgrading the specified included environments if to_upgrade is
    /// Some.
    ///
    /// When the merged and locked manifest is backwards compatible, the
    /// `.manifest` and `.compose.composer` manifests will both be in the
    /// manifest's original schema, otherwise those fields will be in the
    /// latest schema. This is to say that the backwards compatibility
    /// test is done during this locking process.
    ///
    /// If to_upgrade is an empty vector, all included environments are
    /// re-fetched.
    /// If to_upgrade is None, only included environments not in the seed lockfile
    /// are fetched.
    pub async fn lock_manifest_with_include_upgrades(
        flox: &Flox,
        manifest: &Manifest<MigratedTypedOnly>,
        seed_lockfile: Option<&Lockfile>,
        include_fetcher: &IncludeFetcher,
        to_upgrade: Option<Vec<String>>,
    ) -> Result<Lockfile, EnvironmentError> {
        // Attempt the merge once, then do the backwards compatibility test
        let (merged, mut compose) = Self::merge_manifest(
            flox,
            manifest.as_latest_schema(), // returns the typed migrated manifest
            seed_lockfile,
            include_fetcher,
            ManifestMerger::Shallow(ShallowMerger),
            to_upgrade,
        )
        .map_err(EnvironmentError::Recoverable)?;

        Self::check_retired_system(&merged, manifest.as_latest_schema(), compose.as_ref())
            .map_err(|e| EnvironmentError::Core(CoreEnvironmentError::Resolve(e)))?;

        let resolution = Self::resolution_manifest(flox, &merged)
            .await
            .map_err(|e| EnvironmentError::Core(CoreEnvironmentError::Resolve(e)))?;

        let catalog = &flox.floxhub_client;
        let packages = Self::resolve_manifest(
            &resolution,
            seed_lockfile,
            catalog,
            &flox.installable_locker,
        )
        .await
        .map_err(|err| Self::mark_included_stability(err, manifest.as_latest_schema()))
        .map_err(|e| EnvironmentError::Core(CoreEnvironmentError::Resolve(e)))?;

        let proposed_lockfile = Lockfile {
            version: Version,
            manifest: merged.as_typed_only(),
            packages: packages.clone(),
            compose: compose.clone(),
        };

        let merged_maybe_backwards_compatible = merged
            .as_maybe_backwards_compatible(manifest.original_schema(), Some(&proposed_lockfile))?;

        // merge_manifest returns both a merged manifest and compose.composer as latest schema
        // If the original manifest was latest or the merged manifest must be latest, we can leave compose.composer as latest
        // If compose is None, we can't change it
        // Otherwise, we know that merged is backwards compatible as
        // original_schema(), and we want to set compose.composer to original schema version for consistency
        if manifest.original_schema() != KnownSchemaVersion::latest()
            && merged_maybe_backwards_compatible.get_schema_version()
                != KnownSchemaVersion::latest()
            && let Some(compose) = compose.as_mut()
        {
            compose.composer = manifest.pre_migration_manifest();
        }

        // Decide which schema we can write the manifest as.
        // The caller (CoreEnvironment::lock / include_upgrade) is responsible
        // for rewriting the user's on-disk manifest when the merged manifest
        // and compose.composer end up at a newer schema than the original.

        let lockfile = Lockfile {
            version: Version::<1>,
            manifest: merged_maybe_backwards_compatible,
            packages,
            compose,
        };

        Ok(lockfile)
    }

    /// Find the groups that some of their packages keep from upgrading.
    ///
    /// Resolves the groups of `manifest` that `seed_lockfile` leaves entirely
    /// unlocked once more, asking for the newest page too, which makes the
    /// catalog evaluate every page of those groups. Nothing is sent when there
    /// are none.
    ///
    /// A group with a single package has nothing to hold it back.
    /// A group with a locked package is resolved with that package's
    /// derivation as a constraint before the catalog relaxes any
    /// (`GroupResolver.smart_resolver` in flox/floxhub at
    /// src/catalog-server/catalog_server/core/resolver.py), so the page it
    /// resolves to need not be the page the group would choose unlocked, and
    /// comparing pages wouldn't show what keeps the group from upgrading.
    pub async fn find_held_back_groups(
        manifest: &ResolutionManifest,
        seed_lockfile: Option<&Lockfile>,
        client: &impl floxhub_client::CatalogClientTrait,
    ) -> Result<Vec<HeldBackGroup>, ResolveError> {
        let groups = Self::collect_resolution_package_groups(manifest, seed_lockfile)?
            .filter(|group| group.descriptors.iter().all(|d| d.derivation.is_none()))
            .filter(|group| {
                group
                    .descriptors
                    .iter()
                    .unique_by(|d| &d.install_id)
                    .count()
                    > 1
            })
            .collect::<Vec<_>>();
        if groups.is_empty() {
            return Ok(vec![]);
        }
        let resolved = client.resolve_with_candidate_pages(groups, 1).await?;
        Ok(resolved.iter().filter_map(HeldBackGroup::find).collect())
    }

    /// Fetch included environments and merge them with the manifest, returning
    /// the merged manifest and a Compose object with the contents of all fetched includes.
    ///
    /// If the manifest does not include any environments, None is returned
    /// instead of a Compose object.
    ///
    /// Any included environments already in the seed lockfile will not be
    /// re-fetched, unless they are in to_upgrade.
    ///
    /// All environments in to_upgrade will be re-fetched, and an error is
    /// returned if any environments in to_upgrade do not refer to an actual include.
    ///
    /// If to_upgrade is an empty vector, all included environments are
    /// re-fetched.
    /// If to_upgrade is None, only included environments not in the seed lockfile
    /// are fetched.
    #[instrument(skip_all, fields(progress = "Composing environments"))]
    fn merge_manifest(
        flox: &Flox,
        manifest: &ManifestLatest,
        seed_lockfile: Option<&Lockfile>,
        include_fetcher: &IncludeFetcher,
        merger: ManifestMerger,
        mut to_upgrade: Option<Vec<String>>,
    ) -> Result<(ManifestLatest, Option<Compose>), RecoverableMergeError> {
        if manifest.include.environments.is_empty() {
            if to_upgrade.is_some() {
                return Err(RecoverableMergeError::Catchall(
                    "environment has no included environments".to_string(),
                ));
            }
            return Ok((manifest.clone(), None));
        }

        debug!("composing included environments");

        // Fetch included manifests we don't already have in seed_lockfile.
        // Note that we have to preserve the order of the includes in the
        // manifest.
        let mut locked_includes: Vec<LockedInclude> = vec![];
        let upgrade_all = to_upgrade
            .as_ref()
            .map(|to_upgrade| to_upgrade.is_empty())
            .unwrap_or(false);
        for include_environment in &manifest.include.environments {
            debug!(
                name = include_environment.to_string(),
                "inspecting included environment"
            );
            let existing_locked_include = 'existing: {
                // Don't use existing locked includes if we're upgrading all
                // includes
                if upgrade_all {
                    break 'existing None;
                }

                // If there's a seed_lockfile
                let Some(seed_lockfile) = seed_lockfile else {
                    break 'existing None;
                };
                // And the seed lockfile was generated from a manifest with includes
                let Some(compose) = &seed_lockfile.compose else {
                    break 'existing None;
                };
                // And we can find an identical include descriptor in the seed lockfile
                // Then use the existing locked include
                compose
                    .include
                    .iter()
                    .find(|locked_include| &locked_include.descriptor == include_environment)
                    .cloned()
            };

            let locked_include = match existing_locked_include {
                Some(locked_include) => {
                    debug!("found existing locked include for {include_environment}");
                    // The following is a weird edge case,
                    // but I don't think it's too much of a problem:
                    // Suppose composer includes ./dir1 which has name A in
                    // env.json
                    // ./dir1 gets renamed A -> B
                    // A manual edit includes ./dir2 which has name A in
                    // env.json
                    // If we upgrade name A, if we loop over ./dir1 first, we'll
                    // fetch both ./dir1 and ./dir2.
                    // If we loop over ./dir2 first, we'll only fetch ./dir2.

                    // Check if the existing locked include needs to be upgraded
                    // If it does, remove it from to_upgrade to keep track of
                    // which includes have been upgraded.
                    let should_refetch = to_upgrade
                        .as_mut()
                        .map(|to_upgrade| {
                            Self::remove_matching_include(to_upgrade, &locked_include)
                        })
                        .unwrap_or(false);

                    if should_refetch {
                        debug!(
                            name = include_environment.to_string(),
                            "upgrading included environment"
                        );
                        include_fetcher
                            .fetch(flox, include_environment)
                            .map_err(|e| RecoverableMergeError::Fetch {
                                include: include_environment.clone(),
                                err: Box::new(e),
                            })?
                    } else {
                        debug!(
                            name = include_environment.to_string(),
                            "using existing locked include from lockfile"
                        );

                        locked_include
                    }
                },
                None => {
                    debug!(
                        name = include_environment.to_string(),
                        "fetching included environment"
                    );

                    let locked_include =
                        include_fetcher
                            .fetch(flox, include_environment)
                            .map_err(|e| RecoverableMergeError::Fetch {
                                include: include_environment.clone(),
                                err: Box::new(e),
                            })?;
                    // If this include needed to be upgraded, remove from
                    // to_upgrade to keep track that it was
                    if let Some(to_upgrade) = &mut to_upgrade {
                        Self::remove_matching_include(to_upgrade, &locked_include);
                    }
                    locked_include
                },
            };
            locked_includes.push(locked_include);
        }

        Self::check_locked_names_unique(&locked_includes)?;

        if let Some(to_upgrade) = &to_upgrade
            && let Some(unused_include_to_upgrade) = to_upgrade.first()
        {
            return Err(RecoverableMergeError::Catchall(format!(
                "unknown included environment to check for changes '{}'",
                unused_include_to_upgrade
            )));
        }

        let deps = locked_includes
            .iter()
            .map(|include| {
                include
                    .manifest
                    .migrate_typed_only(None)
                    .map(|manifest| (include.name.clone(), manifest.as_latest_schema().clone()))
            })
            .collect::<Result<Vec<_>, _>>()
            .map_err(RecoverableMergeError::Migration)?;

        // Call the merger with all the manifests
        let composite = CompositeManifest {
            composer: manifest.clone(),
            deps,
        };

        let (merged, warnings) = composite
            .merge_all(merger)
            .map_err(RecoverableMergeError::Merge)?;
        let merged = without_included_former_default_systems(merged, manifest);

        // Stitch everything together into a Compose object
        let compose = Compose {
            composer: manifest.as_typed_only(), // this always stores a ManifestLatest
            include: locked_includes,
            warnings,
        };

        Ok((merged, Some(compose)))
    }

    /// Error if `merged` names [RETIRED_SYSTEM], saying whether `composer` or
    /// which included environment in `compose` sets it.
    ///
    /// This runs before resolution, so that a request for the retired system
    /// never reaches the catalog.
    fn check_retired_system(
        merged: &ManifestLatest,
        composer: &ManifestLatest,
        compose: Option<&Compose>,
    ) -> Result<(), ResolveError> {
        let Some(setting) = RetiredSystemSetting::find(merged) else {
            return Ok(());
        };
        if setting.is_set_by(composer, merged) {
            return Err(ResolveError::RetiredSystem {
                setting,
                include: None,
            });
        }
        // Later includes take priority, so the last one that matches is the
        // one whose value was merged.
        let include = compose
            .into_iter()
            .flat_map(|compose| compose.include.iter().rev())
            .find(|include| {
                include
                    .manifest
                    .migrate_typed_only(None)
                    .is_ok_and(|manifest| setting.is_set_by(manifest.as_latest_schema(), merged))
            })
            .map(|include| include.name.clone());
        Err(ResolveError::RetiredSystem { setting, include })
    }

    /// Helper method that removes the first IncludeToUpgrade that matches a given
    /// LockedInclude.
    /// Used to keep track of what includes have been upgraded.
    fn remove_matching_include(
        to_upgrade: &mut Vec<String>,
        locked_include: &LockedInclude,
    ) -> bool {
        let position = to_upgrade
            .iter()
            .position(|name| &locked_include.name == name);
        match position {
            Some(position) => {
                to_upgrade.swap_remove(position);
                true
            },
            None => false,
        }
    }

    /// Check that all names in a list of locked includes are unique
    fn check_locked_names_unique(
        locked_includes: &[LockedInclude],
    ) -> Result<(), RecoverableMergeError> {
        let mut seen_names = HashSet::new();
        for locked_include in locked_includes {
            if !seen_names.insert(&locked_include.name) {
                return Err(RecoverableMergeError::Catchall(formatdoc! {
                "multiple environments in include.environments have the name '{}'
                 A unique name can be provided with the 'name' field.", locked_include.name}));
            }
        }
        Ok(())
    }

    /// Resolve packages for a given manifest
    ///
    /// Uses the catalog service to resolve [ManifestPackageDescriptorCatalog],
    /// and an [InstallableLocker] to lock [ManifestPackageDescriptorFlake] descriptors.
    ///
    /// If a seed lockfile is provided, packages that are already locked
    /// will constrain the resolution of catalog packages to the same derivation.
    /// Already locked flake installables will not be locked again,
    /// and copied from the seed lockfile as is.
    ///
    /// Catalog and flake installables are locked separately, using largely symmetric logic.
    /// Keeping the locking of each kind separate keeps the existing methods simpler
    /// and allows for potential parallelization in the future.
    #[instrument(skip_all, fields(progress = "Locking environment"))]
    async fn resolve_manifest(
        resolution: &ResolutionManifest,
        seed_lockfile: Option<&Lockfile>,
        client: &impl floxhub_client::CatalogClientTrait,
        installable_locker: &impl InstallableLocker,
    ) -> Result<Vec<LockedPackage>, ResolveError> {
        let manifest = resolution.manifest();
        let catalog_groups =
            Self::collect_resolution_package_groups(resolution, seed_lockfile)?.collect::<Vec<_>>();
        let catalog_order: Vec<(String, System)> = catalog_groups
            .iter()
            .flat_map(|group| &group.descriptors)
            .flat_map(|descriptor| {
                descriptor
                    .systems
                    .iter()
                    .map(move |system| (descriptor.install_id.clone(), system.to_string()))
            })
            .collect();
        let (mut already_locked_packages, groups_to_lock) =
            Self::split_fully_locked_groups(catalog_groups, seed_lockfile)?;

        let flake_installables = Self::collect_flake_installables(resolution).collect::<Vec<_>>();
        let flake_order: Vec<(String, System)> = flake_installables
            .iter()
            .map(|installable| (installable.install_id.clone(), installable.system.clone()))
            .collect();
        let (already_locked_installables, installables_to_lock) =
            Self::split_locked_flake_installables(flake_installables, seed_lockfile)?;

        // Store paths are locked by definition
        let locked_store_paths: Vec<LockedPackage> = Self::collect_store_paths(resolution)
            .into_iter()
            .map(LockedPackage::StorePath)
            .collect();

        // The manifest could have been edited since locking packages,
        // in which case there may be packages that aren't allowed.
        Self::check_packages_are_allowed(
            already_locked_packages
                .iter()
                .filter_map(LockedPackage::as_catalog_package_ref),
            &manifest.options.allow,
        )?;

        // Update the priority of already locked packages to match the manifest.
        Self::update_priority(&mut already_locked_packages, manifest);

        let (locked_packages, locked_installables) = if groups_to_lock.is_empty()
            && installables_to_lock.is_empty()
        {
            debug!("All packages are already locked, skipping resolution");
            (Vec::new(), Vec::new())
        } else {
            // lock packages
            let resolved = if !groups_to_lock.is_empty() {
                let stability_settings = groups_to_lock
                    .iter()
                    .filter_map(|group| {
                        let stability = group.stability.clone()?;
                        Some((
                            StabilitySetting::for_group(manifest, &group.name),
                            stability,
                        ))
                    })
                    .collect::<Vec<_>>();
                match client.resolve(groups_to_lock).await {
                    Ok(resolved) => resolved,
                    Err(err) => {
                        return Err(
                            Self::explain_resolve_error(err, &stability_settings, client).await,
                        );
                    },
                }
            } else {
                vec![]
            };

            // unpack locked packages from response
            let locked_packages: Vec<LockedPackage> =
                Self::locked_packages_from_resolution(resolution, resolved)?
                    .map(Into::into)
                    .collect();

            let locked_installables = if !installables_to_lock.is_empty() {
                Self::lock_flake_installables(installable_locker, installables_to_lock)?
                    .map(Into::into)
                    .collect()
            } else {
                vec![]
            };

            // The server should be checking this,
            // but double check
            Self::check_packages_are_allowed(
                locked_packages
                    .iter()
                    .filter_map(LockedPackage::as_catalog_package_ref),
                &manifest.options.allow,
            )?;

            (locked_packages, locked_installables)
        };

        let ordered_catalog_packages = Self::order_locked_packages(
            already_locked_packages.into_iter().chain(locked_packages),
            catalog_order,
        );

        let ordered_flake_packages = Self::order_locked_packages(
            already_locked_installables
                .into_iter()
                .chain(locked_installables),
            flake_order,
        );

        let mut all_locked = locked_store_paths;
        all_locked.reserve(ordered_catalog_packages.len() + ordered_flake_packages.len());
        all_locked.extend(ordered_catalog_packages);
        all_locked.extend(ordered_flake_packages);
        Ok(all_locked)
    }

    /// Order locked packages to match the `(install_id, system)` sequence derived
    /// from the manifest, keeping duplicates or unmatched remainders in a
    /// deterministic order.
    fn order_locked_packages(
        packages: impl IntoIterator<Item = LockedPackage>,
        expected_order: impl IntoIterator<Item = (String, System)>,
    ) -> Vec<LockedPackage> {
        let mut ordered: Vec<_> = packages.into_iter().collect();
        if ordered.len() <= 1 {
            return ordered;
        }

        let expected_order: Vec<_> = expected_order.into_iter().collect();
        let mut order_index = HashMap::with_capacity(expected_order.len());
        for (idx, (install_id, system)) in expected_order.iter().enumerate() {
            order_index
                .entry((install_id.as_str(), system.as_str()))
                .or_insert(idx);
        }

        ordered.sort_by_cached_key(|pkg| {
            let key = (pkg.install_id(), pkg.system().as_str());
            match order_index.get(&key) {
                Some(&idx) => (idx, None),
                None => (usize::MAX, Some((key.0.to_string(), key.1.to_string()))),
            }
        });
        ordered
    }

    /// Explain a failed resolve request that set a stability the Flox Catalog
    /// doesn't provide.
    ///
    /// The catalog rejects such a request as unprocessable, so the available
    /// stabilities are only fetched for that status, and only when a
    /// pkg-group sets a stability. Otherwise, or if they can't be fetched,
    /// the catalog's error is returned as is.
    ///
    /// Only the first unknown stability is reported, so a bad
    /// `options.stability` is reported once rather than for each pkg-group
    /// that inherits it.
    async fn explain_resolve_error(
        err: floxhub_client::ResolveError,
        stability_settings: &[(StabilitySetting, String)],
        client: &impl floxhub_client::CatalogClientTrait,
    ) -> ResolveError {
        let floxhub_client::ResolveError::FloxhubClientError(FloxhubClientError::APIError(
            api_error,
        )) = &err
        else {
            return ResolveError::CatalogResolve(err);
        };
        if stability_settings.is_empty()
            || api_error.status() != Some(StatusCode::UNPROCESSABLE_ENTITY)
        {
            return ResolveError::CatalogResolve(err);
        }
        let Ok(base_catalog_info) = client.get_base_catalog_info().await else {
            return ResolveError::CatalogResolve(err);
        };
        stability_settings
            .iter()
            .find_map(|(setting, stability)| {
                let UnknownStabilityError {
                    stability,
                    available,
                } = check_stability_available(stability, &base_catalog_info).err()?;
                Some(ResolveError::UnknownStability {
                    setting: setting.clone(),
                    stability,
                    available,
                    in_include: false,
                })
            })
            .unwrap_or(ResolveError::CatalogResolve(err))
    }

    /// Mark a stability that `composer` doesn't set as coming from an
    /// included environment, so that the error points to the manifest that
    /// sets it.
    fn mark_included_stability(mut err: ResolveError, composer: &ManifestLatest) -> ResolveError {
        match &mut err {
            ResolveError::UnknownStability {
                setting,
                stability,
                in_include,
                ..
            } => *in_include = setting.is_set_by_include(stability, composer),
            ResolveError::ResolutionFailed(ResolutionFailures(failures)) => {
                for failure in failures {
                    if let ResolutionFailure::UnavailableAtStability(unavailable) = failure {
                        unavailable.in_include = unavailable
                            .setting
                            .is_set_by_include(&unavailable.stability, composer);
                    }
                }
            },
            _ => {},
        }
        err
    }

    /// Given locked packages and manifest options allows, verify that the
    /// locked packages are allowed.
    fn check_packages_are_allowed<'a>(
        locked_packages: impl IntoIterator<Item = &'a LockedPackageCatalog>,
        allow: &Allows,
    ) -> Result<(), ResolveError> {
        for package in locked_packages {
            if let Some(ref licenses) = allow.licenses {
                // If licenses is empty, allow any license.
                // There isn't any reason to disallow all licenses,
                // and setting licenses to [] is the only way with composition
                // currently to allow all licenses if an included environment has licenses.
                if !licenses.is_empty() {
                    let Some(ref license) = package.license else {
                        continue;
                    };

                    if !licenses.iter().any(|allowed| allowed == license) {
                        return Err(ResolveError::LicenseNotAllowed(
                            package.install_id.to_string(),
                            license.to_string(),
                        ));
                    }
                }
            }

            // Don't allow broken by default
            if !allow.broken.unwrap_or(false) {
                // Assume a package isn't broken
                if package.broken.unwrap_or(false) {
                    return Err(ResolveError::BrokenNotAllowed(
                        package.install_id.to_owned(),
                    ));
                }
            }

            // Allow unfree by default
            if !allow.unfree.unwrap_or(true) {
                // Assume a package isn't unfree
                if package.unfree.unwrap_or(false) {
                    return Err(ResolveError::UnfreeNotAllowed(
                        package.install_id.to_owned(),
                    ));
                }
            }
        }

        Ok(())
    }

    /// Update the priority of already locked packages to match the manifest.
    ///
    /// The `priority` field is originally set when constructing in [LockedPackageCatalog::from_parts],
    /// after resolution.
    /// Already locked packages are not re-resolved for priority changes
    /// as priority is not a constraint for resolution.
    /// The priority in the manifest may have changed since the package was locked,
    /// so we update the priority of already locked packages to match the manifest.
    fn update_priority<'a>(
        already_locked_packages: impl IntoIterator<Item = &'a mut LockedPackage>,
        manifest: &ManifestLatest,
    ) {
        for locked_package in already_locked_packages {
            let LockedPackage::Catalog(LockedPackageCatalog {
                install_id,
                priority,
                ..
            }) = locked_package
            else {
                // `already_locked_packages`` should only contain catalog packages to begin with
                // and locked flake installables do not have a priority (yet?),
                // so this shouldn't occur.
                return;
            };

            let new_priority = manifest
                .install
                .inner()
                .get(install_id)
                .and_then(|descriptor| descriptor.as_catalog_descriptor_ref())
                .and_then(|descriptor| descriptor.priority)
                .unwrap_or(DEFAULT_PRIORITY);

            *priority = new_priority;
        }
    }

    /// Transform a lockfile into a mapping that is easier to query:
    /// Lockfile -> { (install_id, system): (package_descriptor, locked_package) }
    #[allow(clippy::type_complexity)]
    fn make_seed_mapping(
        seed: &Lockfile,
    ) -> Result<
        HashMap<(&str, &str), (latest::ManifestPackageDescriptor, &LockedPackage)>,
        ManifestError,
    > {
        let migrated = seed.manifest.migrate_typed_only(Some(seed))?;
        let manifest = migrated.as_latest_schema().clone();
        Ok(seed
            .packages
            .iter()
            .filter_map(move |locked| {
                let system = locked.system().as_str();
                let install_id = locked.install_id();
                let descriptor = manifest.install.inner().get(locked.install_id()).cloned()?;
                Some(((install_id, system), (descriptor, locked)))
            })
            .collect())
    }

    /// Eliminate groups that are already fully locked
    /// by extracting them into a separate list of locked packages.
    ///
    /// This is used to avoid re-resolving packages that are already locked.
    fn split_fully_locked_groups(
        groups: impl IntoIterator<Item = PackageGroup>,
        seed_lockfile: Option<&Lockfile>,
    ) -> Result<(Vec<LockedPackage>, Vec<PackageGroup>), ResolveError> {
        let seed_locked_packages = Self::seed_mapping(seed_lockfile)?;

        let (already_locked_groups, groups_to_lock): (Vec<_>, Vec<_>) =
            groups.into_iter().partition(|group| {
                group
                    .descriptors
                    .iter()
                    .all(|descriptor| descriptor.derivation.is_some())
            });

        // convert already locked groups back to locked packages
        let already_locked_packages = already_locked_groups
            .iter()
            .flat_map(|group| &group.descriptors)
            .flat_map(|descriptor| {
                std::iter::repeat(&descriptor.install_id).zip(&descriptor.systems)
            })
            .filter_map(|(install_id, system)| {
                seed_locked_packages
                    .get(&(install_id.as_str(), system.to_string().as_str()))
                    .map(|(_, locked_package)| (*locked_package).to_owned())
            })
            .collect::<Vec<_>>();

        Ok((already_locked_packages, groups_to_lock))
    }

    /// Convert resolution results into a list of locked packages
    ///
    /// * Flattens `Group(Page(PackageResolutionInfo+)+)` into `LockedPackageCatalog+`
    /// * Adds a `system` field to each locked package.
    /// * Converts [serde_json::Value] based `outputs` and `outputs_to_install` fields
    ///   into [`IndexMap<String, String>`] and [`Vec<String>`] respectively.
    ///
    /// TODO: handle results from multiple pages
    ///       currently there is no api to request packages from specific pages
    /// TODO: handle json value conversion earlier in the shim (or the upstream spec)
    fn locked_packages_from_resolution<'manifest>(
        resolution: &'manifest ResolutionManifest,
        groups: impl IntoIterator<Item = ResolvedPackageGroup> + 'manifest,
    ) -> Result<impl Iterator<Item = LockedPackageCatalog> + 'manifest, ResolveError> {
        let manifest = resolution.manifest();
        let groups = groups.into_iter().collect::<Vec<_>>();
        let failed_group_indices = Self::detect_failed_resolutions(&groups);
        let failures = if failed_group_indices.is_empty() {
            tracing::debug!("no resolution failures detected");
            None
        } else {
            tracing::debug!("resolution failures detected");
            let failed_groups = failed_group_indices
                .iter()
                .map(|&i| groups[i].clone())
                .collect::<Vec<_>>();
            let failures = Self::collect_failures(&failed_groups, resolution)?;
            Some(failures)
        };
        if let Some(failures) = failures
            && !failures.is_empty()
        {
            tracing::debug!(n = failures.len(), "returning resolution failures");
            return Err(ResolveError::ResolutionFailed(ResolutionFailures(failures)));
        }
        let locked_pkg_iter = groups
            .into_iter()
            .flat_map(|group| {
                group
                    .page
                    .and_then(|p| p.packages.clone())
                    .map(|pkgs| pkgs.into_iter())
                    .ok_or(ResolveError::ResolutionFailed(
                        // This should be unreachable, otherwise we would have detected
                        // it as a failure
                        ResolutionFailure::FallbackMessage {
                            msg: "catalog page wasn't complete".into(),
                        }
                        .into(),
                    ))
            })
            .flatten()
            .filter_map(|resolved_pkg| {
                manifest
                    .catalog_descriptor_with_id(&resolved_pkg.install_id)
                    .map(|descriptor| LockedPackageCatalog::from_parts(resolved_pkg, descriptor))
            });
        Ok(locked_pkg_iter)
    }

    /// Constructs [ResolutionFailure]s from the failed groups
    fn collect_failures(
        failed_groups: &[ResolvedPackageGroup],
        resolution: &ResolutionManifest,
    ) -> Result<Vec<ResolutionFailure>, ResolveError> {
        let manifest = resolution.manifest();
        let mut failures = Vec::new();
        for group in failed_groups {
            tracing::debug!(
                name = group.name,
                "collecting failures from unresolved group"
            );
            let versions_at_other_stabilities =
                Self::versions_at_other_stabilities(&group.msgs, manifest);
            for res_msg in group.msgs.iter() {
                tracing::debug!(
                    level = res_msg.level().to_string(),
                    msg = res_msg.msg(),
                    "handling resolution message"
                );
                // If it's not an error, skip this message
                if res_msg.level() != MessageLevel::Error {
                    continue;
                }
                let failure = match res_msg {
                    ResolutionMessage::General(inner) => {
                        tracing::debug!(kind = "general");
                        ResolutionFailure::FallbackMessage {
                            msg: inner.msg.clone(),
                        }
                    },
                    ResolutionMessage::AttrPathNotFoundNotInCatalog(inner) => {
                        tracing::debug!(kind = "attr_path_not_found.not_in_catalog",);
                        ResolutionFailure::PackageNotFound(inner.clone())
                    },
                    ResolutionMessage::AttrPathNotFoundNotOnCurrentStability(inner) => {
                        tracing::debug!(kind = "attr_path_not_found.not_on_current_stability",);
                        let at_other_stability = UnavailableAtStability::new(
                            &inner.install_id,
                            &inner.attr_path,
                            &inner.stability_availability,
                            manifest,
                        );
                        match at_other_stability {
                            Some(failure) => ResolutionFailure::UnavailableAtStability(failure),
                            None => ResolutionFailure::FallbackMessage {
                                msg: inner.msg.clone(),
                            },
                        }
                    },
                    ResolutionMessage::VersionNotFound(inner) => {
                        tracing::debug!(kind = "version_not_found");
                        let Some(failure) = versions_at_other_stabilities.get(&inner.install_id)
                        else {
                            Self::record_version_unavailable(&mut failures, inner, resolution);
                            continue;
                        };
                        // The catalog sends one message per system; report
                        // them once.
                        let reported = failures.iter().any(|f| {
                            matches!(f, ResolutionFailure::UnavailableAtStability(reported)
                                if reported.install_id == failure.install_id)
                        });
                        if reported {
                            continue;
                        }
                        ResolutionFailure::UnavailableAtStability(failure.clone())
                    },
                    ResolutionMessage::AttrPathNotFoundNotFoundForAllSystems(inner) => {
                        tracing::debug!(kind = "attr_path_not_found.not_found_for_all_systems",);
                        ResolutionFailure::PackageUnavailableOnSomeSystems {
                            catalog_message: inner.clone(),
                            invalid_systems: Self::determine_invalid_systems(inner, resolution)?,
                        }
                    },
                    ResolutionMessage::AttrPathNotFoundSystemsNotOnSamePage(inner) => {
                        tracing::debug!(kind = "attr_path_not_found.systems_not_on_same_page");
                        ResolutionFailure::SystemsNotOnSamePage(inner.clone())
                    },
                    ResolutionMessage::ConstraintsTooTight(inner) => {
                        tracing::debug!(kind = "constraints_too_tight",);
                        ResolutionFailure::ConstraintsTooTight {
                            catalog_message: inner.clone(),
                            group: group.name.clone(),
                        }
                    },
                    ResolutionMessage::Unknown(inner) => {
                        tracing::debug!(
                            kind = "unknown",
                            msg_type = inner.msg_type,
                            context = serde_json::to_string(&inner.context).unwrap(),
                            "handling unknown resolution message"
                        );
                        ResolutionFailure::UnknownServiceMessage(inner.clone())
                    },
                };
                failures.push(failure);
            }
        }
        Ok(failures)
    }

    /// Adds the system a version is missing on to the failure for its install
    /// ID, starting one if there is none.
    ///
    /// The catalog reports a missing version once per system, and its message
    /// names the system, so those messages can't be shown as they are without
    /// repeating the failure for each system. A message that doesn't name a
    /// system has nothing to merge on, so it is kept as the catalog sent it.
    fn record_version_unavailable(
        failures: &mut Vec<ResolutionFailure>,
        msg: &MsgVersionNotFound,
        resolution: &ResolutionManifest,
    ) {
        if msg.system.is_empty() {
            failures.push(ResolutionFailure::FallbackMessage {
                msg: msg.msg.clone(),
            });
            return;
        }
        let reported = failures.iter_mut().find_map(|f| match f {
            ResolutionFailure::VersionUnavailable(reported)
                if reported.install_id == msg.install_id =>
            {
                Some(reported)
            },
            _ => None,
        });
        if let Some(reported) = reported {
            reported.add_system(&msg.system);
            return;
        }
        let failure = match VersionUnavailable::new(msg, resolution) {
            Some(failure) => ResolutionFailure::VersionUnavailable(failure),
            None => ResolutionFailure::FallbackMessage {
                msg: msg.msg.clone(),
            },
        };
        failures.push(failure);
    }

    /// Versions that a group's stability lacks but another stability has,
    /// keyed by install ID.
    ///
    /// The catalog reports a missing version once per system, so this keeps
    /// the stabilities with a build on every system. A version that no
    /// stability has on every system is left out, and is reported without
    /// stability advice. So is a version with a message that doesn't name
    /// stabilities: stability advice would hide that system's failure.
    fn versions_at_other_stabilities(
        msgs: &[ResolutionMessage],
        manifest: &ManifestLatest,
    ) -> HashMap<String, UnavailableAtStability> {
        let mut merged: HashMap<&str, (&MsgVersionNotFound, StabilityAvailability)> =
            HashMap::new();
        let mut unannotated: HashSet<&str> = HashSet::new();
        for msg in msgs {
            let ResolutionMessage::VersionNotFound(inner) = msg else {
                continue;
            };
            if inner.level != MessageLevel::Error {
                continue;
            }
            let Some(availability) = &inner.stability_availability else {
                unannotated.insert(inner.install_id.as_str());
                continue;
            };
            merged
                .entry(inner.install_id.as_str())
                .and_modify(|(_, common)| {
                    common
                        .available
                        .retain(|s| availability.available.contains(s))
                })
                .or_insert_with(|| (inner, availability.clone()));
        }
        merged
            .into_values()
            .filter(|(inner, _)| !unannotated.contains(inner.install_id.as_str()))
            .filter_map(|(inner, availability)| {
                UnavailableAtStability::new(
                    &inner.install_id,
                    &inner.attr_path,
                    &availability,
                    manifest,
                )
            })
            .map(|failure| (failure.install_id.clone(), failure))
            .collect()
    }

    /// Determines which systems a package was requested on that it is not
    /// available for
    fn determine_invalid_systems(
        r_msg: &MsgAttrPathNotFoundNotFoundForAllSystems,
        resolution: &ResolutionManifest,
    ) -> Result<Vec<System>, ResolveError> {
        let valid_systems = HashSet::<_>::from_iter(&r_msg.valid_systems);
        let manifest_systems = HashSet::<_>::from_iter(resolution.systems());
        let pkg_descriptor = resolution
            .manifest()
            .catalog_descriptor_with_id(&r_msg.install_id)
            .ok_or(ResolveError::InstallIdNotInManifest(
                r_msg.install_id.clone(),
            ))?;
        let pkg_systems = pkg_descriptor.systems.as_ref().map(HashSet::from_iter);
        let requested_systems = pkg_systems.unwrap_or(manifest_systems);
        let difference = &requested_systems - &valid_systems;
        Ok(Vec::from_iter(difference.into_iter().cloned()))
    }

    /// Detects whether any groups failed to resolve
    fn detect_failed_resolutions(groups: &[ResolvedPackageGroup]) -> Vec<usize> {
        groups
            .iter()
            .enumerate()
            .filter_map(|(idx, group)| {
                if group.page.is_none() {
                    tracing::debug!(name = group.name, "detected unresolved group");
                    Some(idx)
                } else if group.page.as_ref().is_some_and(|p| !p.complete) {
                    tracing::debug!(name = group.name, "detected incomplete page");
                    Some(idx)
                } else {
                    None
                }
            })
            .collect::<Vec<_>>()
    }

    /// Split a list of flake installables into already Locked packages ([LockedPackage])
    /// and yet to lock [FlakeInstallableToLock].
    ///
    /// This is equivalent to [Self::split_fully_locked_groups] but for flake installables.
    /// where `installables` are the flake installables found in a lockfile,
    /// with [Self::collect_flake_installables].
    fn split_locked_flake_installables(
        installables: impl IntoIterator<Item = FlakeInstallableToLock>,
        seed_lockfile: Option<&Lockfile>,
    ) -> Result<(Vec<LockedPackage>, Vec<FlakeInstallableToLock>), ResolveError> {
        // todo: consider computing once and passing a reference to the consumer functions.
        //       we now compute this 3 times during a single lock operation
        let seed_locked_packages = Self::seed_mapping(seed_lockfile)?;

        let by_id = installables.into_iter().chunk_by(|i| i.install_id.clone());

        let (already_locked, to_lock): (Vec<Vec<LockedPackage>>, Vec<Vec<FlakeInstallableToLock>>) =
            by_id.into_iter().partition_map(|(_, group)| {
                let unlocked = group.collect::<Vec<_>>();
                let mut locked = Vec::new();

                for installable in unlocked.iter() {
                    let Some((locked_descriptor, in_lockfile @ LockedPackage::Flake(_))) =
                        seed_locked_packages
                            .get(&(installable.install_id.as_str(), installable.system.as_str()))
                    else {
                        return Either::Right(unlocked);
                    };

                    if ManifestPackageDescriptor::from(installable.descriptor.clone())
                        .invalidates_existing_resolution(locked_descriptor)
                    {
                        return Either::Right(unlocked);
                    }

                    locked.push((*in_lockfile).to_owned());
                }
                Either::Left(locked)
            });

        let already_locked = already_locked.into_iter().flatten().collect();
        let to_lock = to_lock.into_iter().flatten().collect();

        Ok((already_locked, to_lock))
    }

    /// Lock a set of flake installables and return the locked packages.
    /// Errors are collected into [ResolutionFailures] and returned as a single error.
    ///
    /// This is the eequivalent to
    /// [catalog::CatalogClientTrait::resolve] and passing the result to [Self::locked_packages_from_resolution]
    /// in the context of flake installables.
    /// At this point flake installables are resolved sequentially.
    /// In further iterations we may want to resolve them in parallel,
    /// either here, through a method of [InstallableLocker],
    /// or the underlying `lock-flake-installable` primop itself.
    ///
    /// Todo: [ResolutionFailures] may be caught downstream and used to provide suggestions.
    ///       Those suggestions are invalid for the flake installables case.
    fn lock_flake_installables<'locking>(
        locking: &'locking impl InstallableLocker,
        installables: impl IntoIterator<Item = FlakeInstallableToLock> + 'locking,
    ) -> Result<impl Iterator<Item = LockedPackageFlake> + 'locking, ResolveError> {
        let mut ok = Vec::new();
        for installable in installables.into_iter() {
            match locking
                .lock_flake_installable(&installable.system, &installable.descriptor)
                .map(|locked_installable| {
                    LockedPackageFlake::from_parts(installable.install_id, locked_installable)
                }) {
                Ok(locked) => ok.push(locked),
                Err(e) => {
                    if let FlakeInstallableError::NixError(_) = e {
                        return Err(ResolveError::LockFlakeNixError(e));
                    }
                    let failure = ResolutionFailure::FallbackMessage { msg: e.to_string() };
                    return Err(ResolveError::ResolutionFailed(ResolutionFailures(vec![
                        failure,
                    ])));
                },
            }
        }
        Ok(ok.into_iter())
    }

    /// Collect store paths from the manifest and create a list of [LockedPackageStorePath].
    /// Since store paths are locked by definition,
    /// collection can directly map the descriptor to a locked package.
    fn collect_store_paths(resolution: &ResolutionManifest) -> Vec<LockedPackageStorePath> {
        resolution
            .manifest()
            .install
            .inner()
            .iter()
            .filter_map(|(install_id, descriptor)| {
                descriptor
                    .as_store_path_descriptor_ref()
                    .map(|d| (install_id, d))
            })
            .flat_map(|(install_id, descriptor)| {
                let systems = descriptor
                    .systems
                    .as_deref()
                    .unwrap_or(resolution.systems());

                systems.iter().map(move |system| LockedPackageStorePath {
                    install_id: install_id.clone(),
                    store_path: descriptor.store_path.clone(),
                    system: system.clone(),
                    priority: descriptor.priority.unwrap_or(DEFAULT_PRIORITY),
                })
            })
            .collect()
    }

    /// Filter out packages from the locked manifest by install_id or group
    /// If groups_or_iids is empty, all packages are unlocked.
    ///
    /// This is used to create a seed lockfile to upgrade a subset of packages,
    /// as packages that are not in the seed lockfile will be re-resolved unconstrained.
    pub fn unlock_specified_packages_or_groups(lockfile: &mut Lockfile, groups_or_iids: &[&str]) {
        if groups_or_iids.is_empty() {
            lockfile.packages = Vec::new();
        } else {
            lockfile.packages = std::mem::take(&mut lockfile.packages)
                .into_iter()
                .filter(|package| {
                    if groups_or_iids.contains(&package.install_id()) {
                        return false;
                    }

                    if let Some(catalog_package) = package.as_catalog_package_ref() {
                        return !groups_or_iids.contains(&catalog_package.group.as_str());
                    }

                    true
                })
                .collect();
        }
    }

    /// Collect flake installable descriptors from the manifest and create a list of
    /// [FlakeInstallableToLock] to be resolved.
    /// Each descriptor is resolved once per system supported by the manifest,
    /// or otherwise for each of [ResolutionManifest::systems].
    ///
    /// Unlike catalog packages, [FlakeInstallableToLock] are not affected by a seed lockfile.
    /// Already locked flake installables are split from the list in the second step using
    /// [Self::split_locked_flake_installables], based on the descriptor alone,
    /// no additional "marking" is needed.
    fn collect_flake_installables(
        resolution: &ResolutionManifest,
    ) -> impl Iterator<Item = FlakeInstallableToLock> + '_ {
        resolution
            .manifest()
            .install
            .inner()
            .iter()
            .filter_map(|(install_id, descriptor)| {
                descriptor
                    .as_flake_descriptor_ref()
                    .map(|d| (install_id, d))
            })
            .flat_map(|(iid, d)| {
                let systems = d.systems.as_deref().unwrap_or(resolution.systems());
                systems.iter().map(move |s| FlakeInstallableToLock {
                    install_id: iid.clone(),
                    descriptor: d.clone(),
                    system: s.clone(),
                })
            })
            .collect::<Vec<_>>()
            .into_iter()
    }
}

/// All the resolution failures for a single resolution request
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ResolutionFailures(pub Vec<ResolutionFailure>);

impl FromIterator<ResolutionFailure> for ResolutionFailures {
    fn from_iter<T: IntoIterator<Item = ResolutionFailure>>(iter: T) -> Self {
        ResolutionFailures(iter.into_iter().collect())
    }
}

/// Data relevant for formatting a resolution failure
///
/// This may wrap messages returned from the catalog with additional information
/// extracted from the manifest.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub enum ResolutionFailure {
    PackageNotFound(MsgAttrPathNotFoundNotInCatalog),
    UnavailableAtStability(UnavailableAtStability),
    PackageUnavailableOnSomeSystems {
        catalog_message: MsgAttrPathNotFoundNotFoundForAllSystems,
        invalid_systems: Vec<String>,
    },
    SystemsNotOnSamePage(MsgAttrPathNotFoundSystemsNotOnSamePage),
    VersionUnavailable(VersionUnavailable),
    ConstraintsTooTight {
        catalog_message: MsgConstraintsTooTight,
        group: String,
    },
    UnknownServiceMessage(MsgUnknown),
    FallbackMessage {
        msg: String,
    },
}

/// A package with no build that satisfies its version constraint, on one or
/// more of the systems requested for it.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct VersionUnavailable {
    pub install_id: String,
    pub pkg_path: String,
    /// The version constraint from the manifest
    pub version: Option<String>,
    /// The systems the catalog reported the failure on, sorted
    pub systems: Vec<String>,
    /// The systems requested for the package, sorted
    pub requested_systems: Vec<String>,
}

impl VersionUnavailable {
    /// `None` when the manifest doesn't have the package.
    fn new(msg: &MsgVersionNotFound, resolution: &ResolutionManifest) -> Option<Self> {
        let descriptor = resolution
            .manifest()
            .catalog_descriptor_with_id(&msg.install_id)?;
        let mut requested_systems = descriptor
            .systems
            .as_deref()
            .unwrap_or(resolution.systems())
            .to_vec();
        requested_systems.sort();
        Some(Self {
            install_id: msg.install_id.clone(),
            pkg_path: descriptor.pkg_path,
            version: descriptor.version,
            systems: vec![msg.system.clone()],
            requested_systems,
        })
    }

    fn add_system(&mut self, system: &str) {
        if let Err(position) = self.systems.binary_search_by(|s| s.as_str().cmp(system)) {
            self.systems.insert(position, system.to_string());
        }
    }

    /// The systems to name, which is none when the failure is on every
    /// system requested: the message would then only list what the user
    /// asked for.
    fn named_systems(&self) -> Option<&[String]> {
        let on_every_requested_system = self
            .requested_systems
            .iter()
            .all(|requested| self.systems.contains(requested));
        (!on_every_requested_system).then_some(self.systems.as_slice())
    }
}

impl Display for VersionUnavailable {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let pkg_path = &self.pkg_path;
        let on = self
            .named_systems()
            .map(|systems| {
                format!(
                    " on {}",
                    systems.iter().map(|s| format!("'{s}'")).join(", ")
                )
            })
            .unwrap_or_default();
        match &self.version {
            Some(version) => write!(
                f,
                "No version compatible with '{version}' found for '{pkg_path}'{on}."
            )?,
            None => write!(f, "No version of '{pkg_path}' found{on}.")?,
        }
        write!(
            f,
            "\nRun 'flox show {pkg_path}' to see the versions that exist."
        )
    }
}

/// A package, or a version of one, that has no build at the stability its
/// pkg-group resolves at, but does at another stability.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct UnavailableAtStability {
    pub install_id: String,
    pub pkg_path: String,
    pub pkg_group: String,
    /// The version constraint from the manifest
    pub version: Option<String>,
    /// The stability the pkg-group resolves at
    pub stability: String,
    /// Where `stability` is set
    pub setting: StabilitySetting,
    /// Whether an included environment, rather than the manifest being
    /// locked, sets the stability.
    pub in_include: bool,
    /// The strictest stability with a build of the package
    pub strictest_available: String,
    /// The other stabilities with a build of the package, strictest first
    pub other_available: Vec<String>,
}

impl UnavailableAtStability {
    /// `None` when no stability has a build, since changing the stability
    /// wouldn't help; the catalog's own message describes that better.
    fn new(
        install_id: &str,
        attr_path: &str,
        availability: &StabilityAvailability,
        manifest: &ManifestLatest,
    ) -> Option<Self> {
        let (strictest_available, other_available) = availability.available.split_first()?;
        let descriptor = manifest.catalog_descriptor_with_id(install_id);
        let pkg_group = descriptor
            .as_ref()
            .and_then(|d| d.pkg_group.clone())
            .unwrap_or_else(|| DEFAULT_GROUP_NAME.to_string());
        Some(Self {
            install_id: install_id.to_string(),
            pkg_path: descriptor
                .as_ref()
                .map_or_else(|| attr_path.to_string(), |d| d.pkg_path.clone()),
            setting: StabilitySetting::for_group(manifest, &pkg_group),
            pkg_group,
            version: descriptor.and_then(|d| d.version),
            stability: availability.stability.clone(),
            // Marked by `mark_included_stability`, which knows the composer.
            in_include: false,
            strictest_available: strictest_available.clone(),
            other_available: other_available.to_vec(),
        })
    }

    /// The package as `flox install` takes it, e.g. `python3@3.12`
    fn pkg(&self) -> String {
        match &self.version {
            Some(version) => format!("{}@{version}", self.pkg_path),
            None => self.pkg_path.clone(),
        }
    }

    fn summary(&self) -> String {
        let available = std::iter::once(&self.strictest_available)
            .chain(&self.other_available)
            .join(", ");
        formatdoc! {"
            Package '{pkg}' has no build at stability '{stability}'.
            It has builds at: {available}.",
            pkg = self.pkg(),
            stability = self.stability,
        }
    }
}

impl Display for UnavailableAtStability {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let table = self.setting.table();
        let next_step = if self.in_include {
            format!(
                "{}:",
                included_stability_step(&format!("'{table}.stability'"))
            )
        } else {
            "Use 'flox edit' to set a stability that has it:".to_string()
        };
        // The edit also moves every other package that resolves at the
        // setting's stability.
        let scope = match &self.setting {
            StabilitySetting::PkgGroup(group) => {
                format!("This applies to every package in pkg-group '{group}'.")
            },
            StabilitySetting::Options => {
                "This applies to every pkg-group that doesn't set its own stability.".to_string()
            },
        };
        let guidance = formatdoc! {"
            {next_step}

              [{table}]
              stability = \"{stability}\"

            {scope}",
            stability = self.strictest_available,
        };
        write!(f, "{}\n{guidance}", self.summary())
    }
}

// Convenience for when you just have a single message
impl From<ResolutionFailure> for ResolutionFailures {
    fn from(value: ResolutionFailure) -> Self {
        ResolutionFailures::from_iter([value])
    }
}

impl Display for ResolutionFailures {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let formatted = if self.0.len() > 1 {
            format_multiple_resolution_failures(&self.0)
        } else {
            format_single_resolution_failure(&self.0[0], false)
        };
        write!(f, "{formatted}")
    }
}

/// Formats a single resolution failure in a nice way
fn format_single_resolution_failure(failure: &ResolutionFailure, is_one_of_many: bool) -> String {
    match failure {
        ResolutionFailure::PackageNotFound(MsgAttrPathNotFoundNotInCatalog {
            attr_path, ..
        }) => {
            // Note: for `flox install`, this variant will be formatted with the
            // "didyoumean" mechanism.
            format!("could not find package '{attr_path}'.")
        },
        ResolutionFailure::PackageUnavailableOnSomeSystems {
            catalog_message:
                MsgAttrPathNotFoundNotFoundForAllSystems {
                    attr_path,
                    valid_systems,
                    ..
                },
            invalid_systems,
            ..
        } => {
            let extra_indent = if is_one_of_many { 2 } else { 0 };
            let indented_invalid = invalid_systems
                .iter()
                .sorted()
                .map(|s| indent_all_by(4, format!("- {s}")))
                .join("\n");
            let indented_valid = valid_systems
                .iter()
                .sorted()
                .map(|s| indent_all_by(4, format!("- {s}")))
                .join("\n");
            let listed = [
                format!("package '{attr_path}' not available for"),
                indented_invalid,
                indent_all_by(2, "but it is available for"),
                indented_valid,
            ]
            .join("\n");
            let with_doc_link = formatdoc! {"
            {listed}

            For more on managing system-specific packages, visit the documentation:
            https://flox.dev/docs/tutorials/multi-arch-environments/#handling-unsupported-packages"};
            indent_by(extra_indent, with_doc_link)
        },
        ResolutionFailure::ConstraintsTooTight { group, .. } => {
            let extra_indent = if is_one_of_many { 2 } else { 3 };
            let base_msg = format!("constraints for group '{group}' are too tight");
            let msg = formatdoc! {"
            {base_msg}

            Use 'flox edit' to adjust version constraints in the [install] section,
            or isolate dependencies in a new group with '<pkg>.pkg-group = \"newgroup\"'"};
            indent_by(extra_indent, msg)
        },
        ResolutionFailure::UnavailableAtStability(failure) => {
            if is_one_of_many {
                indent_by(2, failure.to_string())
            } else {
                format!("\n{failure}")
            }
        },
        ResolutionFailure::VersionUnavailable(failure) => {
            if is_one_of_many {
                indent_by(2, failure.to_string())
            } else {
                format!("\n{failure}")
            }
        },
        ResolutionFailure::SystemsNotOnSamePage(MsgAttrPathNotFoundSystemsNotOnSamePage {
            msg,
            ..
        })
        | ResolutionFailure::UnknownServiceMessage(MsgUnknown { msg, .. })
        | ResolutionFailure::FallbackMessage { msg } => {
            if is_one_of_many {
                indent_by(2, msg.to_string())
            } else {
                format!("\n{}", msg)
            }
        },
    }
}

/// Formats several resolution messages in a more legible way than just one per line
fn format_multiple_resolution_failures(failures: &[ResolutionFailure]) -> String {
    let msgs = failures
        .iter()
        .map(|f| format!("- {}", format_single_resolution_failure(f, true)))
        .collect::<Vec<_>>()
        .join("\n");
    format!("multiple resolution failures:\n{msgs}")
}

#[cfg(test)]
mod tests {
    use std::sync::{LazyLock, OnceLock};

    use flox_core::data::environment_ref::RemoteEnvironmentRef;
    use flox_manifest::lockfile::LockedInstallable;
    use flox_manifest::lockfile::test_helpers::{
        fake_catalog_package_lock,
        fake_flake_installable_lock,
        fake_store_path_lock,
    };
    use flox_manifest::parsed::common::{DEFAULT_GROUP_NAME, Include, KnownSchemaVersion, Vars};
    use flox_manifest::parsed::latest::{Options, PackageDescriptorFlake, PkgGroup};
    use flox_manifest::raw::test_helpers::{
        empty_test_migrated_manifest,
        mk_test_manifest_from_contents,
    };
    use flox_manifest::test_helpers::with_latest_schema;
    use flox_manifest::{Migrated, TypedOnly};
    use flox_test_utils::GENERATED_DATA;
    use floxhub_client::{
        ApiErrorResponse,
        BaseCatalogInfo,
        BuildCoordinate,
        CatalogPage,
        MsgAttrPathNotFoundNotOnCurrentStability,
        MsgVersionNotFound,
        PackageDescriptor,
        PackageOutput,
        PackageOutputs,
        PackageResolutionInfo,
        PackageSystem,
        REPLAY_DEFAULT_SYSTEMS,
    };
    use indoc::indoc;
    use pollster::FutureExt;
    use pretty_assertions::assert_eq;
    use proptest::prelude::*;

    use super::*;
    use crate::flox::test_helpers::{flox_instance, flox_instance_with_optional_floxhub};
    use crate::models::environment::Environment;
    use crate::models::environment::fetcher::test_helpers::mock_include_fetcher;
    use crate::models::environment::path_environment::test_helpers::{
        new_named_path_environment_in,
        new_path_environment,
        new_path_environment_in,
    };
    use crate::models::environment::path_environment::tests::generate_path_environments_without_install_or_include;
    use crate::models::environment::remote_environment::test_helpers::mock_remote_environment;
    use crate::providers::catalog::test_helpers::{
        auto_recording_catalog_client,
        catalog_replay_client,
        reset_mocks,
    };
    use crate::providers::catalog::{GenericResponse, MockClient, Response};
    use crate::providers::flake_installable_locker::{InstallableLocker, InstallableLockerMock};

    static TEST_MANIFEST_CONTENTS: &str = indoc! {r#"
          version = 1

          [install]
          hello_install_id.pkg-path = "hello"
          hello_install_id.pkg-group = "group"

          [options]
          systems = ["aarch64-darwin"]
        "#};

    static TEST_MANIFEST_LATEST_CONTENTS: &str = indoc! {r#"
          schema-version = "1.14.0"

          [install]
          hello_install_id.pkg-path = "hello"
          hello_install_id.pkg-group = "group"

          [options]
          systems = ["aarch64-darwin"]
        "#};

    static TEST_TYPED_MANIFEST: LazyLock<Manifest<TypedOnly>> =
        LazyLock::new(|| toml_edit::de::from_str(TEST_MANIFEST_CONTENTS).unwrap());

    static TEST_TYPED_MANIFEST_LATEST: LazyLock<ManifestLatest> =
        LazyLock::new(|| toml_edit::de::from_str(TEST_MANIFEST_LATEST_CONTENTS).unwrap());

    static TEST_LOCKED_MANIFEST: LazyLock<Lockfile> = LazyLock::new(|| Lockfile {
        version: Version::<1>,
        manifest: TEST_TYPED_MANIFEST.clone(),
        packages: vec![
            LockedPackageCatalog {
                attr_path: "hello".to_string(),
                broken: Some(false),
                derivation: "derivation".to_string(),
                description: Some("description".to_string()),
                install_id: "hello_install_id".to_string(),
                license: Some("license".to_string()),
                locked_url: "locked_url".to_string(),
                name: "hello".to_string(),
                outputs: [("name".to_string(), "store_path".to_string())]
                    .into_iter()
                    .collect(),
                build_coordinate: None,
                source_is_base_catalog: None,
                outputs_to_install: Some(vec!["name".to_string()]),
                pname: "pname".to_string(),
                rev: "rev".to_string(),
                rev_count: 1,
                rev_date: chrono::DateTime::parse_from_rfc3339("2021-08-31T00:00:00Z")
                    .unwrap()
                    .with_timezone(&chrono::offset::Utc),
                scrape_date: chrono::DateTime::parse_from_rfc3339("2021-08-31T00:00:00Z")
                    .unwrap()
                    .with_timezone(&chrono::offset::Utc),
                stabilities: Some(vec!["stability".to_string()]),
                unfree: Some(false),
                version: "version".to_string(),
                system: PackageSystem::Aarch64Darwin.to_string(),
                group: "group".to_string(),
                priority: 5,
            }
            .into(),
        ],
        compose: None,
    });

    struct PanickingLocker;
    impl InstallableLocker for PanickingLocker {
        fn lock_flake_installable(
            &self,
            _: impl AsRef<str>,
            _: &PackageDescriptorFlake,
        ) -> Result<LockedInstallable, FlakeInstallableError> {
            panic!("this flake locker always panics")
        }
    }

    static TEST_RESOLUTION_PARAMS: LazyLock<Vec<PackageGroup>> = LazyLock::new(|| {
        vec![PackageGroup {
            name: "group".to_string(),
            descriptors: vec![PackageDescriptor {
                install_id: "hello_install_id".to_string(),
                attr_path: "hello".to_string(),
                derivation: None,
                version: None,
                allow_pre_releases: None,
                allow_broken: None,
                allow_insecure: None,
                allow_unfree: None,
                allowed_licenses: None,
                allow_missing_builds: None,
                systems: vec![floxhub_client::PackageSystem::Aarch64Darwin],
            }],
            stability: None,
        }]
    });

    #[test]
    fn make_params_smoke() {
        let manifest = &*TEST_TYPED_MANIFEST_LATEST;

        let params = LockManifest::collect_resolution_package_groups(&resolution(manifest), None)
            .unwrap()
            .collect::<Vec<_>>();
        assert_eq!(&params, &*TEST_RESOLUTION_PARAMS);
    }

    /// When `options.systems` defines multiple systems,
    /// request groups for each system separately.
    #[test]
    fn make_params_multiple_systems() {
        let manifest_str = with_latest_schema(indoc! {r#"
            [install]
            vim.pkg-path = "vim"
            emacs.pkg-path = "emacs"

            [options]
            systems = ["aarch64-darwin", "x86_64-linux"]
        "#});
        let manifest = toml_edit::de::from_str::<ManifestLatest>(&manifest_str).unwrap();

        let expected_params = vec![PackageGroup {
            name: DEFAULT_GROUP_NAME.to_string(),
            descriptors: vec![
                PackageDescriptor {
                    allow_pre_releases: None,
                    attr_path: "emacs".to_string(),
                    derivation: None,
                    install_id: "emacs".to_string(),
                    version: None,
                    allow_broken: None,
                    allow_insecure: None,
                    allow_unfree: None,
                    allowed_licenses: None,
                    allow_missing_builds: None,
                    systems: vec![floxhub_client::PackageSystem::Aarch64Darwin],
                },
                PackageDescriptor {
                    allow_pre_releases: None,
                    attr_path: "emacs".to_string(),
                    derivation: None,
                    install_id: "emacs".to_string(),
                    version: None,
                    allow_broken: None,
                    allow_insecure: None,
                    allow_unfree: None,
                    allowed_licenses: None,
                    allow_missing_builds: None,
                    systems: vec![floxhub_client::PackageSystem::X8664Linux],
                },
                PackageDescriptor {
                    allow_pre_releases: None,
                    attr_path: "vim".to_string(),
                    derivation: None,
                    install_id: "vim".to_string(),
                    version: None,
                    allow_broken: None,
                    allow_insecure: None,
                    allow_unfree: None,
                    allowed_licenses: None,
                    allow_missing_builds: None,
                    systems: vec![floxhub_client::PackageSystem::Aarch64Darwin],
                },
                PackageDescriptor {
                    allow_pre_releases: None,
                    attr_path: "vim".to_string(),
                    derivation: None,
                    install_id: "vim".to_string(),
                    version: None,
                    allow_broken: None,
                    allow_insecure: None,
                    allow_unfree: None,
                    allowed_licenses: None,
                    allow_missing_builds: None,
                    systems: vec![floxhub_client::PackageSystem::X8664Linux],
                },
            ],
            stability: None,
        }];

        let actual_params =
            LockManifest::collect_resolution_package_groups(&resolution(&manifest), None)
                .unwrap()
                .collect::<Vec<_>>();

        assert_eq!(actual_params, expected_params);
    }

    /// When `options.systems` defines multiple systems,
    /// request groups for each system separately.
    /// If a package specifies systems, use those instead.
    #[test]
    fn make_params_limit_systems() {
        let manifest_str = with_latest_schema(indoc! {r#"
            [install]
            vim.pkg-path = "vim"
            emacs.pkg-path = "emacs"
            emacs.systems = ["aarch64-darwin" ]

            [options]
            systems = ["aarch64-darwin", "x86_64-linux"]
        "#});
        let manifest = toml_edit::de::from_str::<ManifestLatest>(&manifest_str).unwrap();

        let expected_params = vec![PackageGroup {
            name: DEFAULT_GROUP_NAME.to_string(),
            descriptors: vec![
                PackageDescriptor {
                    allow_pre_releases: None,
                    attr_path: "emacs".to_string(),
                    install_id: "emacs".to_string(),
                    derivation: None,
                    version: None,
                    allow_broken: None,
                    allow_insecure: None,
                    allow_unfree: None,
                    allowed_licenses: None,
                    allow_missing_builds: None,
                    systems: vec![PackageSystem::Aarch64Darwin],
                },
                PackageDescriptor {
                    allow_pre_releases: None,
                    attr_path: "vim".to_string(),
                    derivation: None,
                    install_id: "vim".to_string(),
                    version: None,
                    allow_broken: None,
                    allow_insecure: None,
                    allow_unfree: None,
                    allowed_licenses: None,
                    allow_missing_builds: None,
                    systems: vec![PackageSystem::Aarch64Darwin],
                },
                PackageDescriptor {
                    allow_pre_releases: None,
                    attr_path: "vim".to_string(),
                    derivation: None,
                    install_id: "vim".to_string(),
                    version: None,
                    allow_broken: None,
                    allow_insecure: None,
                    allow_unfree: None,
                    allowed_licenses: None,
                    allow_missing_builds: None,
                    systems: vec![PackageSystem::X8664Linux],
                },
            ],
            stability: None,
        }];

        let actual_params =
            LockManifest::collect_resolution_package_groups(&resolution(&manifest), None)
                .unwrap()
                .collect::<Vec<_>>();

        assert_eq!(actual_params, expected_params);
    }

    /// If a package specifies a system not in `options.systems`,
    /// return an error.
    #[test]
    fn descriptor_system_required_in_options() {
        let manifest_str = indoc! {r#"
            schema-version = "1.10.0"

            [install]
            vim.pkg-path = "vim"
            emacs.pkg-path = "emacs"
            emacs.systems = ["aarch64-darwin" ]

            [options]
            systems = ["x86_64-linux"]
        "#};

        let migrated = Manifest::parse_toml_typed(manifest_str)
            .unwrap()
            .as_typed_only()
            .migrate_typed_only(None)
            .unwrap();
        let manifest = migrated.as_latest_schema();

        let resolved = resolution(manifest);
        let actual_result = LockManifest::collect_resolution_package_groups(&resolved, None);

        assert!(
            matches!(actual_result, Err(ResolveError::SystemUnavailableInManifest {
                install_id,
                system,
                enabled_systems
            }) if install_id == "emacs" && system == "aarch64-darwin" && enabled_systems == vec!["x86_64-linux"])
        );
    }

    /// If packages specify different groups,
    /// create request groups for each group.
    #[test]
    fn make_params_groups() {
        let manifest_str = with_latest_schema(indoc! {r#"
            [install]
            vim.pkg-path = "vim"
            vim.pkg-group = "group1"

            emacs.pkg-path = "emacs"
            emacs.pkg-group = "group2"

            [options]
            systems = ["aarch64-darwin"]
        "#});

        let manifest = toml_edit::de::from_str::<ManifestLatest>(&manifest_str).unwrap();

        let expected_params = vec![
            PackageGroup {
                name: "group1".to_string(),
                descriptors: vec![PackageDescriptor {
                    allow_pre_releases: None,
                    attr_path: "vim".to_string(),
                    derivation: None,
                    install_id: "vim".to_string(),
                    version: None,
                    allow_broken: None,
                    allow_insecure: None,
                    allow_unfree: None,
                    allowed_licenses: None,
                    allow_missing_builds: None,
                    systems: vec![PackageSystem::Aarch64Darwin],
                }],
                stability: None,
            },
            PackageGroup {
                name: "group2".to_string(),
                descriptors: vec![PackageDescriptor {
                    allow_pre_releases: None,
                    attr_path: "emacs".to_string(),
                    derivation: None,
                    install_id: "emacs".to_string(),
                    version: None,
                    allow_broken: None,
                    allow_insecure: None,
                    allow_unfree: None,
                    allowed_licenses: None,
                    allow_missing_builds: None,
                    systems: vec![PackageSystem::Aarch64Darwin],
                }],
                stability: None,
            },
        ];

        let actual_params =
            LockManifest::collect_resolution_package_groups(&resolution(&manifest), None)
                .unwrap()
                .collect::<Vec<_>>();

        assert_eq!(actual_params, expected_params);
    }

    /// If a seed mapping is provided, use the derivations from the seed where possible
    #[test]
    fn make_params_seeded() {
        let mut manifest = TEST_TYPED_MANIFEST_LATEST.clone();

        // Add a package to the manifest that is not already locked
        manifest.install.inner_mut().insert(
            "unlocked".to_string(),
            PackageDescriptorCatalog {
                pkg_path: "unlocked".to_string(),
                pkg_group: Some("group".to_string()),
                systems: None,
                version: None,
                priority: None,
                outputs: None,
            }
            .into(),
        );

        let actual_params = LockManifest::collect_resolution_package_groups(
            &resolution(&manifest),
            Some(&*TEST_LOCKED_MANIFEST),
        )
        .unwrap()
        .collect::<Vec<_>>();

        let expected_params = vec![PackageGroup {
            name: "group".to_string(),
            descriptors: vec![
                // 'hello' was already locked, so it should have a derivation
                PackageDescriptor {
                    allow_pre_releases: None,
                    attr_path: "hello".to_string(),
                    derivation: Some("derivation".to_string()),
                    install_id: "hello_install_id".to_string(),
                    version: None,
                    allow_broken: None,
                    allow_insecure: None,
                    allow_unfree: None,
                    allowed_licenses: None,
                    allow_missing_builds: None,
                    systems: vec![PackageSystem::Aarch64Darwin],
                },
                // The unlocked package should not have a derivation
                PackageDescriptor {
                    allow_pre_releases: None,
                    attr_path: "unlocked".to_string(),
                    derivation: None,
                    install_id: "unlocked".to_string(),
                    version: None,
                    allow_broken: None,
                    allow_insecure: None,
                    allow_unfree: None,
                    allowed_licenses: None,
                    allow_missing_builds: None,
                    systems: vec![PackageSystem::Aarch64Darwin],
                },
            ],
            stability: None,
        }];

        assert_eq!(actual_params, expected_params);
    }

    /// If a seed mapping is provided, use the derivations from the seed where possible
    /// 1) If the package is unchanged, it should not be re-resolved.
    #[test]
    fn make_params_seeded_unchanged() {
        let (foo_before_iid, foo_before_descriptor, foo_before_locked) =
            fake_catalog_package_lock("foo", None);
        let mut manifest_before = ManifestLatest::default();
        manifest_before
            .install
            .inner_mut()
            .insert(foo_before_iid.clone(), foo_before_descriptor.clone());

        let seed = Lockfile {
            version: Version::<1>,
            manifest: manifest_before.as_typed_only(),
            packages: vec![foo_before_locked.clone().into()],
            compose: None,
        };

        // ---------------------------------------------------------------------

        let actual_params = LockManifest::collect_resolution_package_groups(
            &resolution(&manifest_before),
            Some(&seed),
        )
        .unwrap()
        .collect::<Vec<_>>();

        // the original derivation should be present and unchanged
        assert_eq!(
            actual_params[0].descriptors[0].derivation.as_ref(),
            Some(&foo_before_locked.derivation)
        );
    }

    /// If a seed mapping is provided, use the derivations from the seed where possible
    /// 2) Changes that invalidate the locked package should cause it to be re-resolved.
    ///    Here, the package path is changed.
    #[test]
    fn make_params_seeded_unlock_if_invalidated() {
        let (foo_before_iid, foo_before_descriptor, foo_before_locked) =
            fake_catalog_package_lock("foo", None);
        let mut manifest_before = ManifestLatest::default();
        manifest_before
            .install
            .inner_mut()
            .insert(foo_before_iid.clone(), foo_before_descriptor.clone());

        let seed = Lockfile {
            version: Version::<1>,
            manifest: manifest_before.as_typed_only(),
            packages: vec![foo_before_locked.into()],
            compose: None,
        };

        // ---------------------------------------------------------------------

        let (foo_after_iid, mut foo_after_descriptor, _) = fake_catalog_package_lock("foo", None);

        if let ManifestPackageDescriptor::Catalog(ref mut descriptor) = foo_after_descriptor {
            descriptor.pkg_path = "bar".to_string();
        } else {
            panic!("Expected a catalog descriptor");
        };

        assert!(foo_after_descriptor.invalidates_existing_resolution(&foo_before_descriptor));

        let mut manifest_after = ManifestLatest::default();
        manifest_after
            .install
            .inner_mut()
            .insert(foo_after_iid.clone(), foo_after_descriptor.clone());

        let actual_params = LockManifest::collect_resolution_package_groups(
            &resolution(&manifest_after),
            Some(&seed),
        )
        .unwrap()
        .collect::<Vec<_>>();

        // if the package changed, it should be re-resolved
        // i.e. the derivation should be None
        assert_eq!(actual_params[0].descriptors[0].derivation.as_ref(), None);
    }

    /// If a seed mapping is provided, use the derivations from the seed where possible
    /// 3) Changes to the descriptor that do not invalidate the derivation
    ///    should not cause it to be re-resolved.
    ///    Here, the priority is changed.
    #[test]
    fn make_params_seeded_changed_no_invalidation() {
        let (foo_before_iid, foo_before_descriptor, foo_before_locked) =
            fake_catalog_package_lock("foo", None);
        let mut manifest_before = ManifestLatest::default();
        manifest_before
            .install
            .inner_mut()
            .insert(foo_before_iid.clone(), foo_before_descriptor.clone());

        let seed = Lockfile {
            version: Version::<1>,
            manifest: manifest_before.as_typed_only(),
            packages: vec![foo_before_locked.clone().into()],
            compose: None,
        };

        // ---------------------------------------------------------------------

        let (foo_after_iid, mut foo_after_descriptor, _) = fake_catalog_package_lock("foo", None);
        if let ManifestPackageDescriptor::Catalog(ref mut descriptor) = foo_after_descriptor {
            descriptor.priority = Some(10);
        } else {
            panic!("Expected a catalog descriptor");
        };

        assert!(!foo_after_descriptor.invalidates_existing_resolution(&foo_before_descriptor));

        let mut manifest_after = ManifestLatest::default();
        manifest_after
            .install
            .inner_mut()
            .insert(foo_after_iid.clone(), foo_after_descriptor.clone());

        let actual_params = LockManifest::collect_resolution_package_groups(
            &resolution(&manifest_after),
            Some(&seed),
        )
        .unwrap()
        .collect::<Vec<_>>();

        assert_eq!(
            actual_params[0].descriptors[0].derivation.as_ref(),
            Some(&foo_before_locked.derivation)
        );
    }

    /// If a seed mapping is provided, use the derivations from the seed where possible
    /// 4) Changing a group's stability re-resolves every package in that
    ///    group, even though none of their descriptors changed, and leaves
    ///    other groups locked.
    #[test]
    fn make_params_seeded_unlock_group_if_stability_changed() {
        let (foo_iid, foo_descriptor, foo_locked) = fake_catalog_package_lock("foo", Some("tools"));
        let (bar_iid, bar_descriptor, bar_locked) = fake_catalog_package_lock("bar", Some("tools"));
        let (baz_iid, baz_descriptor, baz_locked) = fake_catalog_package_lock("baz", Some("other"));
        let mut manifest_before = ManifestLatest::default();
        manifest_before.install.inner_mut().extend([
            (foo_iid, foo_descriptor),
            (bar_iid, bar_descriptor),
            (baz_iid, baz_descriptor),
        ]);

        let seed = Lockfile {
            version: Version::<1>,
            manifest: manifest_before.as_typed_only(),
            packages: vec![
                foo_locked.into(),
                bar_locked.into(),
                baz_locked.clone().into(),
            ],
            compose: None,
        };

        // ---------------------------------------------------------------------

        let mut manifest_after = manifest_before.clone();
        manifest_after
            .pkg_groups
            .inner_mut()
            .insert("tools".to_string(), PkgGroup {
                stability: Some("lts".to_string()),
            });

        let actual_params = LockManifest::collect_resolution_package_groups(
            &resolution(&manifest_after),
            Some(&seed),
        )
        .unwrap()
        .map(|group| {
            let derivations = group
                .descriptors
                .into_iter()
                .map(|descriptor| (descriptor.install_id, descriptor.derivation))
                .collect::<Vec<_>>();
            (group.name, group.stability, derivations)
        })
        .collect::<Vec<_>>();

        assert_eq!(actual_params, vec![
            ("other".to_string(), None, vec![(
                "baz_install_id".to_string(),
                Some(baz_locked.derivation)
            )]),
            ("tools".to_string(), Some("lts".to_string()), vec![
                ("bar_install_id".to_string(), None),
                ("foo_install_id".to_string(), None),
            ]),
        ]);
    }

    /// Changing `options.stability` re-resolves the groups that inherit it,
    /// and leaves a group that sets its own stability locked.
    #[test]
    fn make_params_seeded_unlock_groups_if_options_stability_changed() {
        let (foo_iid, foo_descriptor, foo_locked) = fake_catalog_package_lock("foo", Some("tools"));
        let (baz_iid, baz_descriptor, baz_locked) = fake_catalog_package_lock("baz", Some("other"));
        let mut manifest_before = ManifestLatest::default();
        manifest_before
            .install
            .inner_mut()
            .extend([(foo_iid, foo_descriptor), (baz_iid, baz_descriptor)]);
        manifest_before
            .pkg_groups
            .inner_mut()
            .insert("tools".to_string(), PkgGroup {
                stability: Some("lts".to_string()),
            });

        let seed = Lockfile {
            version: Version::<1>,
            manifest: manifest_before.as_typed_only(),
            packages: vec![foo_locked.clone().into(), baz_locked.into()],
            compose: None,
        };

        // ---------------------------------------------------------------------

        let mut manifest_after = manifest_before.clone();
        manifest_after.options.stability = Some("stable".to_string());

        let actual_params = LockManifest::collect_resolution_package_groups(
            &resolution(&manifest_after),
            Some(&seed),
        )
        .unwrap()
        .map(|group| {
            let derivations = group
                .descriptors
                .into_iter()
                .map(|descriptor| (descriptor.install_id, descriptor.derivation))
                .collect::<Vec<_>>();
            (group.name, group.stability, derivations)
        })
        .collect::<Vec<_>>();

        assert_eq!(actual_params, vec![
            ("other".to_string(), Some("stable".to_string()), vec![(
                "baz_install_id".to_string(),
                None
            )]),
            ("tools".to_string(), Some("lts".to_string()), vec![(
                "foo_install_id".to_string(),
                Some(foo_locked.derivation)
            )]),
        ]);
    }

    /// If flake installables and catalog packages are mixed,
    /// [LockManifest::collect_resolution_package_groups]
    /// should only return [PackageGroup]s for the catalog descriptors.
    #[test]
    fn make_params_filters_installables() {
        let manifest_str = with_latest_schema(indoc! {r#"
            [install]
            vim.pkg-path = "vim"
            emacs.flake = "github:nixos/nixpkgs#emacs"

            [options]
            systems = ["aarch64-darwin", "x86_64-linux"]
        "#});
        let manifest = toml_edit::de::from_str::<ManifestLatest>(&manifest_str).unwrap();

        let expected_params = vec![PackageGroup {
            name: DEFAULT_GROUP_NAME.to_string(),
            descriptors: [PackageSystem::Aarch64Darwin, PackageSystem::X8664Linux]
                .map(|system| {
                    [PackageDescriptor {
                        allow_pre_releases: None,
                        attr_path: "vim".to_string(),
                        derivation: None,
                        install_id: "vim".to_string(),
                        version: None,
                        allow_broken: None,
                        allow_insecure: None,
                        allow_unfree: None,
                        allowed_licenses: None,
                        allow_missing_builds: None,
                        systems: vec![system],
                    }]
                })
                .into_iter()
                .flatten()
                .collect(),
            stability: None,
        }];

        let actual_params =
            LockManifest::collect_resolution_package_groups(&resolution(&manifest), None)
                .unwrap()
                .collect::<Vec<_>>();

        assert_eq!(actual_params, expected_params);
    }

    /// [LockManifest::collect_resolution_package_groups] generates [FlakeInstallableToLock]
    /// for each default system.
    #[test]
    fn make_installables_to_lock_for_default_systems() {
        let mut manifest = ManifestLatest::default();
        let (foo_install_id, foo_descriptor, _) = fake_flake_installable_lock("foo");

        manifest
            .install
            .inner_mut()
            .insert(foo_install_id.clone(), foo_descriptor.clone().into());

        let expected: Vec<_> = REPLAY_DEFAULT_SYSTEMS
            .iter()
            .map(|system| FlakeInstallableToLock {
                install_id: foo_install_id.clone(),
                descriptor: foo_descriptor.clone(),
                system: system.to_string(),
            })
            .collect();

        let actual: Vec<_> =
            LockManifest::collect_flake_installables(&resolution(&manifest)).collect();

        assert_eq!(actual, expected);
    }

    /// [LockManifest::collect_resolution_package_groups] generates [FlakeInstallableToLock]
    /// for each system in the manifest.
    #[test]
    fn make_installables_to_lock_for_manifest_systems() {
        let system = "aarch64-darwin";

        let mut manifest = ManifestLatest::default();
        manifest.options.systems = Some(vec![system.to_string()]);

        let (foo_install_id, foo_descriptor, _) = fake_flake_installable_lock("foo");

        manifest
            .install
            .inner_mut()
            .insert(foo_install_id.clone(), foo_descriptor.clone().into());

        let expected = [FlakeInstallableToLock {
            install_id: foo_install_id.clone(),
            descriptor: foo_descriptor.clone(),
            system: system.to_string(),
        }];

        let actual: Vec<_> =
            LockManifest::collect_flake_installables(&resolution(&manifest)).collect();

        assert_eq!(actual, expected);
    }

    /// If flake installables and catalog packages are mixed,
    /// [Lockfile::collect_flake_installables]
    /// should only return [FlakeInstallableToLock] for the flake installables.
    #[test]
    fn make_installables_to_lock_filter_catalog() {
        let mut manifest = ManifestLatest::default();
        let (foo_install_id, foo_descriptor, _) = fake_flake_installable_lock("foo");
        let (bar_install_id, bar_descriptor, _) = fake_catalog_package_lock("bar", None);

        manifest
            .install
            .inner_mut()
            .insert(foo_install_id.clone(), foo_descriptor.clone().into());
        manifest
            .install
            .inner_mut()
            .insert(bar_install_id.clone(), bar_descriptor.clone());

        let expected: Vec<_> = REPLAY_DEFAULT_SYSTEMS
            .iter()
            .map(|system| FlakeInstallableToLock {
                install_id: foo_install_id.clone(),
                descriptor: foo_descriptor.clone(),
                system: system.to_string(),
            })
            .collect();

        let actual: Vec<_> =
            LockManifest::collect_flake_installables(&resolution(&manifest)).collect();

        assert_eq!(actual, expected);
    }

    #[test]
    fn ungroup_response() {
        let groups = vec![ResolvedPackageGroup {
            candidate_pages: vec![],
            page: Some(CatalogPage {
                page: 1,
                complete: true,
                url: "url".to_string(),
                packages: Some(vec![PackageResolutionInfo {
                    catalog: None,
                    attr_path: "hello".to_string(),
                    pkg_path: "hello".to_string(),
                    broken: Some(false),
                    derivation: "derivation".to_string(),
                    description: Some("description".to_string()),
                    insecure: Some(false),
                    install_id: "hello_install_id".to_string(),
                    license: Some("license".to_string()),
                    locked_url: "locked_url".to_string(),
                    name: "hello".to_string(),
                    outputs: PackageOutputs(vec![PackageOutput {
                        name: "name".to_string(),
                        store_path: "store_path".to_string(),
                    }]),
                    outputs_to_install: Some(vec!["name".to_string()]),
                    pname: "pname".to_string(),
                    rev: "rev".to_string(),
                    rev_count: 1,
                    rev_date: chrono::DateTime::parse_from_rfc3339("2021-08-31T00:00:00Z")
                        .unwrap()
                        .with_timezone(&chrono::offset::Utc),
                    scrape_date: Some(
                        chrono::DateTime::parse_from_rfc3339("2021-08-31T00:00:00Z")
                            .unwrap()
                            .with_timezone(&chrono::offset::Utc),
                    ),
                    stabilities: Some(vec!["stability".to_string()]),
                    unfree: Some(false),
                    version: "version".to_string(),
                    system: PackageSystem::Aarch64Darwin,
                    cache_uri: None,
                    missing_builds: None,
                    build_coordinate: BuildCoordinate {
                        src_rev_count: 1,
                        catalog_inputs_index: 0,
                        base_rev_count: 1,
                    },
                    source_is_base_catalog: true,
                }]),
                msgs: vec![],
            }),
            name: "group".to_string(),
            msgs: vec![],
        }];

        let manifest = &*TEST_TYPED_MANIFEST_LATEST;

        let locked_packages =
            LockManifest::locked_packages_from_resolution(&resolution(manifest), groups.clone())
                .unwrap()
                .collect::<Vec<_>>();

        let descriptor = manifest
            .install
            .inner()
            .get(&groups[0].page.as_ref().unwrap().packages.as_ref().unwrap()[0].install_id)
            .and_then(ManifestPackageDescriptor::as_catalog_descriptor_ref)
            .expect("expected a catalog descriptor")
            .clone();

        assert_eq!(locked_packages.len(), 1);
        assert_eq!(
            locked_packages[0],
            LockedPackageCatalog::from_parts(
                groups[0].page.as_ref().unwrap().packages.as_ref().unwrap()[0].clone(),
                descriptor,
            )
        );
    }

    /// Unlocking by iid should remove only the package with that iid.
    /// Both catalog packages and flake installables should be removed.
    #[test]
    fn unlock_by_iid() {
        let mut manifest = ManifestLatest::default();
        let (foo_iid, foo_descriptor, foo_locked) = fake_catalog_package_lock("foo", None);
        let (bar_iid, bar_descriptor, bar_locked) = fake_catalog_package_lock("bar", None);
        let (baz_iid, baz_descriptor, baz_locked) = fake_flake_installable_lock("baz");
        let (qux_iid, qux_descriptor, qux_locked) = fake_flake_installable_lock("qux");
        manifest
            .install
            .inner_mut()
            .insert(foo_iid.clone(), foo_descriptor);
        manifest
            .install
            .inner_mut()
            .insert(bar_iid.clone(), bar_descriptor);
        manifest
            .install
            .inner_mut()
            .insert(baz_iid.clone(), baz_descriptor.into());
        manifest
            .install
            .inner_mut()
            .insert(qux_iid.clone(), qux_descriptor.into());
        let mut lockfile = Lockfile {
            version: Version::<1>,
            manifest: manifest.as_typed_only(),
            packages: vec![
                foo_locked.into(),
                bar_locked.clone().into(),
                baz_locked.into(),
                qux_locked.clone().into(),
            ],
            compose: None,
        };

        LockManifest::unlock_specified_packages_or_groups(&mut lockfile, &[&foo_iid, &baz_iid]);

        assert_eq!(lockfile.packages, vec![
            bar_locked.into(),
            qux_locked.into()
        ]);
    }

    /// Unlocking by group should remove all packages in that group
    #[test]
    fn unlock_by_group() {
        let mut manifest = ManifestLatest::default();
        let (foo_iid, foo_descriptor, foo_locked) = fake_catalog_package_lock("foo", Some("group"));
        let (bar_iid, bar_descriptor, bar_locked) = fake_catalog_package_lock("bar", Some("group"));
        manifest
            .install
            .inner_mut()
            .insert(foo_iid.clone(), foo_descriptor);
        manifest
            .install
            .inner_mut()
            .insert(bar_iid.clone(), bar_descriptor);
        let mut lockfile = Lockfile {
            version: Version::<1>,
            manifest: manifest.as_typed_only(),
            packages: vec![foo_locked.into(), bar_locked.into()],
            compose: None,
        };

        LockManifest::unlock_specified_packages_or_groups(&mut lockfile, &["group"]);

        assert_eq!(lockfile.packages, vec![]);
    }

    /// If an unlocked iid is also used as a group, remove both the group
    /// and the package
    #[test]
    fn unlock_by_iid_and_group() {
        let mut manifest = ManifestLatest::default();
        let (foo_iid, foo_descriptor, foo_locked) =
            fake_catalog_package_lock("foo", Some("foo_install_id"));
        let (bar_iid, bar_descriptor, bar_locked) =
            fake_catalog_package_lock("bar", Some("foo_install_id"));
        manifest
            .install
            .inner_mut()
            .insert(foo_iid.clone(), foo_descriptor);
        manifest
            .install
            .inner_mut()
            .insert(bar_iid.clone(), bar_descriptor);
        let mut lockfile = Lockfile {
            version: Version::<1>,
            manifest: manifest.as_typed_only(),
            packages: vec![foo_locked.into(), bar_locked.into()],
            compose: None,
        };

        LockManifest::unlock_specified_packages_or_groups(&mut lockfile, &[&foo_iid]);

        assert_eq!(lockfile.packages, vec![]);
    }

    #[test]
    fn unlock_by_iid_noop_if_already_unlocked() {
        let mut seed = TEST_LOCKED_MANIFEST.clone();

        // If the package is not in the seed, the lockfile should be unchanged
        let expected = seed.packages.clone();

        LockManifest::unlock_specified_packages_or_groups(&mut seed, &["not in here"]);

        assert_eq!(seed.packages, expected,);
    }

    #[tokio::test]
    async fn locking_unknown_message() {
        let manifest = Manifest::parse_and_migrate(
            indoc! {r#"
                version = 1

                [install]
                ps.pkg-path = "darwin.ps"

                [options]
                systems = [ "aarch64-darwin", "aarch64-linux" ]
            "#},
            None,
        )
        .unwrap();

        let client = catalog_replay_client(
            GENERATED_DATA.join("resolve/darwin_ps_incompatible_transform_error_to_unknown.yaml"),
        )
        .await;

        let locked_manifest = LockManifest::resolve_manifest(
            &resolution(manifest.as_latest_schema()),
            None,
            &client,
            &InstallableLockerMock::new(),
        )
        .await;
        if let Err(ResolveError::ResolutionFailed(res_failures)) = locked_manifest {
            assert_eq!(res_failures.to_string(), format!("\n{}", "unknown message"));
            if let [ResolutionFailure::UnknownServiceMessage(MsgUnknown { msg, .. })] =
                res_failures.0.as_slice()
            {
                assert_eq!(msg, "unknown message");
            } else {
                panic!(
                    "expected a single UnknownServiceMessage, got {:?}",
                    res_failures.0.as_slice()
                );
            }
        } else {
            panic!("expected resolution failure, got {:?}", locked_manifest);
        }
    }

    #[tokio::test]
    async fn locking_general_message() {
        let manifest = Manifest::parse_and_migrate(
            indoc! {r#"
                version = 1

                [install]
                ps.pkg-path = "darwin.ps"

                [options]
                systems = [ "aarch64-darwin", "aarch64-linux" ]
            "#},
            None,
        )
        .unwrap();

        let client = catalog_replay_client(
            GENERATED_DATA.join("resolve/darwin_ps_incompatible_transform_error_to_general.yaml"),
        )
        .await;

        let locked_manifest = LockManifest::resolve_manifest(
            &resolution(manifest.as_latest_schema()),
            None,
            &client,
            &InstallableLockerMock::new(),
        )
        .await;
        if let Err(ResolveError::ResolutionFailed(res_failures)) = locked_manifest {
            assert_eq!(res_failures.to_string(), format!("\n{}", "general message"));
            if let [ResolutionFailure::FallbackMessage { msg, .. }] = res_failures.0.as_slice() {
                assert_eq!(msg, "general message");
            } else {
                panic!(
                    "expected a single FallbackMessage, got {:?}",
                    res_failures.0.as_slice()
                );
            }
        } else {
            panic!("expected resolution failure, got {:?}", locked_manifest);
        }
    }

    #[tokio::test]
    async fn locking_reports_partial_system_availability() {
        let manifest = Manifest::parse_and_migrate(
            indoc! {r#"
                version = 1

                [install]
                ps.pkg-path = "darwin.ps"

                [options]
                systems = [ "aarch64-darwin", "aarch64-linux" ]
            "#},
            None,
        )
        .unwrap();
        let client =
            catalog_replay_client(GENERATED_DATA.join("resolve/darwin_ps_incompatible.yaml")).await;

        let locked_manifest = LockManifest::resolve_manifest(
            &resolution(manifest.as_latest_schema()),
            None,
            &client,
            &InstallableLockerMock::new(),
        )
        .await;
        if let Err(ResolveError::ResolutionFailed(res_failures)) = locked_manifest {
            // A newline is added for formatting when it's a single message
            assert_eq!(res_failures.to_string(), indoc! {"
                package 'darwin.ps' not available for
                    - aarch64-linux
                  but it is available for
                    - aarch64-darwin

                For more on managing system-specific packages, visit the documentation:
                https://flox.dev/docs/tutorials/multi-arch-environments/#handling-unsupported-packages"});
        } else {
            panic!("expected resolution failure, got {:?}", locked_manifest);
        }
    }

    #[tokio::test]
    async fn test_locking_with_store_paths() {
        let (foo_iid, foo_descriptor, foo_locked) = fake_store_path_lock("foo");
        let store_path = &foo_descriptor.store_path;
        let system = &foo_descriptor.systems.as_ref().unwrap()[0];

        let contents = &formatdoc! {r#"
            schema-version = "1.10.0"
            [install]
            {foo_iid}.store-path = "{store_path}"
            {foo_iid}.systems = ["{system}"]
        "#};
        let manifest = Manifest::parse_toml_typed(contents)
            .unwrap()
            .as_typed_only()
            .migrate_typed_only(None)
            .unwrap();

        let client = MockClient::new();

        let resolved_packages = LockManifest::resolve_manifest(
            &resolution(manifest.as_latest_schema()),
            None,
            &client,
            &InstallableLockerMock::new(),
        )
        .await
        .unwrap();

        assert_eq!(&resolved_packages, &[foo_locked.into()]);
    }

    /// If a manifest doesn't have `options.systems`, it defaults to locking for
    /// the default systems
    #[test]
    fn collect_package_groups_defaults_to_default_systems() {
        let manifest_str = indoc! {r#"
            version = 1

            [install]
            hello_install_id.pkg-path = "hello"
        "#};
        let manifest = Manifest::parse_and_migrate(manifest_str, None).unwrap();
        let package_groups: Vec<_> = LockManifest::collect_resolution_package_groups(
            &resolution(manifest.as_latest_schema()),
            None,
        )
        .unwrap()
        .collect();

        assert_eq!(package_groups.len(), 1);

        // each system is represented by a separate package descriptor
        let systems = package_groups[0]
            .descriptors
            .iter()
            .flat_map(|d| d.systems.clone())
            .collect::<Vec<_>>();

        // Derive the expectation from the source of truth so this test
        // doesn't encode a particular default set.
        let expected_systems = REPLAY_DEFAULT_SYSTEMS
            .iter()
            .sorted()
            .map(|s| PackageSystem::from_str(s).unwrap())
            .collect::<Vec<_>>();

        assert_eq!(systems, expected_systems);
    }

    #[test]
    fn test_split_out_fully_locked_packages() {
        let (foo_iid, foo_descriptor, foo_locked) =
            fake_catalog_package_lock("foo", Some("group1"));
        let (bar_iid, bar_descriptor, bar_locked) =
            fake_catalog_package_lock("bar", Some("group1"));
        let (baz_iid, baz_descriptor, baz_locked) =
            fake_catalog_package_lock("baz", Some("group2"));
        let (yeet_iid, yeet_descriptor, _) = fake_catalog_package_lock("yeet", Some("group2"));

        let mut manifest = ManifestLatest::default();
        manifest
            .install
            .inner_mut()
            .insert(foo_iid, foo_descriptor.clone());
        manifest
            .install
            .inner_mut()
            .insert(bar_iid, bar_descriptor.clone());
        manifest
            .install
            .inner_mut()
            .insert(baz_iid.clone(), baz_descriptor.clone());

        let locked = Lockfile {
            version: Version::<1>,
            manifest: manifest.as_typed_only(),
            packages: [&foo_locked, &bar_locked, &baz_locked]
                .map(|p| p.clone().into())
                .to_vec(),
            compose: None,
        };

        manifest
            .install
            .inner_mut()
            .insert(yeet_iid.clone(), yeet_descriptor.clone());

        let resolved = resolution(&manifest);
        let groups =
            LockManifest::collect_resolution_package_groups(&resolved, Some(&locked)).unwrap();

        let (fully_locked, to_resolve): (Vec<_>, Vec<_>) =
            LockManifest::split_fully_locked_groups(groups, Some(&locked)).unwrap();

        // All packages of group1 are locked
        assert_eq!(&fully_locked, &[bar_locked, foo_locked].map(Into::into));

        // Only one package of group2 is locked, so it should be in to_resolve as a group
        assert_eq!(to_resolve, vec![PackageGroup {
            name: "group2".to_string(),
            descriptors: vec![
                PackageDescriptor {
                    allow_pre_releases: None,
                    attr_path: "baz".to_string(),
                    derivation: Some(baz_locked.derivation.clone()),
                    install_id: baz_iid,
                    version: None,
                    allow_broken: None,
                    allow_insecure: None,
                    allow_unfree: None,
                    allowed_licenses: None,
                    allow_missing_builds: None,
                    systems: vec![PackageSystem::Aarch64Darwin,],
                },
                PackageDescriptor {
                    allow_pre_releases: None,
                    attr_path: "yeet".to_string(),
                    derivation: None,
                    install_id: yeet_iid,
                    version: None,
                    allow_broken: None,
                    allow_insecure: None,
                    allow_unfree: None,
                    allowed_licenses: None,
                    allow_missing_builds: None,
                    systems: vec![PackageSystem::Aarch64Darwin,],
                }
            ],
            stability: None,
        }]);
    }

    /// When packages are locked for multiple systems,
    /// locking the same package for fewer systems should drop the extra systems
    #[test]
    fn drop_packages_for_removed_systems() {
        let (foo_iid, foo_descriptor_one_system, foo_locked) =
            fake_catalog_package_lock("foo", Some("group1"));

        let systems = &foo_descriptor_one_system
            .as_catalog_descriptor_ref()
            .expect("expected a catalog descriptor")
            .systems;

        assert_eq!(
            systems,
            &Some(vec![PackageSystem::Aarch64Darwin.to_string()]),
            "`fake_package` should set the system to [`Aarch64Darwin`]"
        );

        let mut foo_descriptor_two_systems = foo_descriptor_one_system.clone();

        if let ManifestPackageDescriptor::Catalog(descriptor) = &mut foo_descriptor_two_systems {
            descriptor
                .systems
                .as_mut()
                .unwrap()
                .push(PackageSystem::Aarch64Linux.to_string());
        } else {
            panic!("Expected a catalog descriptor");
        };

        let foo_locked_second_system = LockedPackageCatalog {
            system: PackageSystem::Aarch64Linux.to_string(),
            ..foo_locked.clone()
        };

        let mut manifest = ManifestLatest::default();
        manifest
            .install
            .inner_mut()
            .insert(foo_iid.clone(), foo_descriptor_two_systems.clone());

        let locked = Lockfile {
            version: Version::<1>,
            manifest: manifest.as_typed_only(),
            packages: vec![
                foo_locked.clone().into(),
                foo_locked_second_system.clone().into(),
            ],
            compose: None,
        };

        manifest
            .install
            .inner_mut()
            .insert(foo_iid, foo_descriptor_one_system.clone());

        let groups =
            LockManifest::collect_resolution_package_groups(&resolution(&manifest), Some(&locked))
                .unwrap()
                .collect::<Vec<_>>();

        assert_eq!(groups.len(), 1);
        assert_eq!(groups[0].descriptors.len(), 1, "Expected only 1 descriptor");
        assert_eq!(
            groups[0].descriptors[0].systems,
            vec![PackageSystem::Aarch64Darwin,],
            "Expected only the Darwin system to be present"
        );

        let (fully_locked, to_resolve): (Vec<_>, Vec<_>) =
            LockManifest::split_fully_locked_groups(groups, Some(&locked)).unwrap();

        assert_eq!(fully_locked, vec![foo_locked.into()]);
        assert_eq!(to_resolve, vec![]);
    }

    /// Adding another system to a package should invalidate the entire group
    /// such that new systems are resolved with the derivation constraints
    /// of already installed systems
    #[test]
    fn invalidate_group_if_system_added() {
        let (foo_iid, foo_descriptor_one_system, foo_locked) =
            fake_catalog_package_lock("foo", Some("group1"));

        // `fake_package` sets the system to [`Aarch64Darwin`]
        let mut foo_descriptor_two_systems = foo_descriptor_one_system.clone();
        if let ManifestPackageDescriptor::Catalog(descriptor) = &mut foo_descriptor_two_systems {
            descriptor
                .systems
                .as_mut()
                .unwrap()
                .push(PackageSystem::Aarch64Linux.to_string());
        } else {
            panic!("Expected a catalog descriptor");
        };

        let mut manifest = ManifestLatest::default();
        manifest
            .install
            .inner_mut()
            .insert(foo_iid.clone(), foo_descriptor_one_system.clone());

        let locked = Lockfile {
            version: Version::<1>,
            manifest: manifest.as_typed_only(),
            packages: vec![foo_locked.into()],
            compose: None,
        };

        manifest
            .install
            .inner_mut()
            .insert(foo_iid, foo_descriptor_two_systems.clone());

        let groups =
            LockManifest::collect_resolution_package_groups(&resolution(&manifest), Some(&locked))
                .unwrap()
                .collect::<Vec<_>>();

        assert_eq!(groups.len(), 1);
        assert_eq!(
            groups[0].descriptors.len(),
            2,
            "Expected descriptors for two systems"
        );
        assert_eq!(groups[0].descriptors[0].systems, vec![
            PackageSystem::Aarch64Darwin
        ]);
        assert_eq!(groups[0].descriptors[1].systems, vec![
            PackageSystem::Aarch64Linux
        ]);

        let (fully_locked, to_resolve): (Vec<_>, Vec<_>) =
            LockManifest::split_fully_locked_groups(groups, Some(&locked)).unwrap();

        assert_eq!(fully_locked, vec![]);
        assert_eq!(to_resolve.len(), 1);
    }

    /// If a flake installable is already locked, it should not be resolved again.
    /// Test that the locked package and unlocked package are correctly partitioned.
    #[test]
    fn split_out_locked_installables() {
        let system = "aarch64-darwin";
        let (foo_iid, foo_descriptor, _) = fake_flake_installable_lock("foo");
        let (bar_iid, bar_descriptor, bar_locked) = fake_flake_installable_lock("bar");

        let mut manifest = ManifestLatest::default();
        manifest.options.systems = Some(vec![system.to_string()]);

        manifest
            .install
            .inner_mut()
            .insert(foo_iid.clone(), foo_descriptor.clone().into());
        manifest
            .install
            .inner_mut()
            .insert(bar_iid.clone(), bar_descriptor.clone().into());

        let locked = Lockfile {
            version: Version::<1>,
            manifest: manifest.as_typed_only(),
            packages: vec![bar_locked.clone().into()],
            compose: None,
        };

        let resolved = resolution(&manifest);
        let flake_installables = LockManifest::collect_flake_installables(&resolved);

        let (locked, to_resolve): (Vec<_>, Vec<_>) =
            LockManifest::split_locked_flake_installables(flake_installables, Some(&locked))
                .unwrap();

        assert_eq!(locked, vec![bar_locked.into()]);
        assert_eq!(&to_resolve, &[FlakeInstallableToLock {
            install_id: foo_iid.clone(),
            descriptor: foo_descriptor.clone(),
            system: system.to_string(),
        }]);
    }

    /// If the lockfile contains a package that is not in the manifest,
    /// the lock is removed.
    #[test]
    fn remove_stale_locked_installables() {
        let system = "aarch64-darwin";
        let (_, _, bar_locked) = fake_flake_installable_lock("bar");

        let mut manifest = ManifestLatest::default();
        manifest.options.systems = Some(vec![system.to_string()]);

        let locked = Lockfile {
            version: Version::<1>,
            manifest: manifest.as_typed_only(),
            packages: vec![bar_locked.clone().into()],
            compose: None,
        };

        let resolved = resolution(&manifest);
        let flake_installables = LockManifest::collect_flake_installables(&resolved);

        let (locked, to_resolve): (Vec<_>, Vec<_>) =
            LockManifest::split_locked_flake_installables(flake_installables, Some(&locked))
                .unwrap();

        assert_eq!(locked, vec![]);
        assert_eq!(&to_resolve, &[]);
    }

    /// If a system is removed from the manifest,
    /// the locked package for that system should be removed.
    #[test]
    fn drop_locked_installable_for_removed_systems() {
        let system = "aarch64-darwin";
        let (foo_iid, foo_descriptor, foo_locked) = fake_flake_installable_lock("foo");

        let foo_locked_system_1 = foo_locked.clone();
        let mut foo_locked_system_2 = foo_locked;
        foo_locked_system_2.locked_installable.system = PackageSystem::Aarch64Linux.to_string();

        let mut manifest = ManifestLatest::default();
        manifest.options.systems = Some(vec![system.to_string()]);

        manifest
            .install
            .inner_mut()
            .insert(foo_iid.clone(), foo_descriptor.clone().into());

        let locked = Lockfile {
            version: Version::<1>,
            manifest: manifest.as_typed_only(),
            packages: vec![
                foo_locked_system_1.clone().into(),
                foo_locked_system_2.into(),
            ],
            compose: None,
        };

        let resolved = resolution(&manifest);
        let flake_installables = LockManifest::collect_flake_installables(&resolved);

        let (locked, to_resolve): (Vec<_>, Vec<_>) =
            LockManifest::split_locked_flake_installables(flake_installables, Some(&locked))
                .unwrap();

        assert_eq!(locked, vec![foo_locked_system_1.into()]);
        assert_eq!(&to_resolve, &[]);
    }

    /// If a system is added to the manifest, the package should be reresolved for all systems
    #[test]
    fn invalidate_locked_flake_if_system_added() {
        let system_1 = "aarch64-darwin";
        let system_2 = "aarch64-linux";
        let (foo_iid, foo_descriptor, foo_locked) = fake_flake_installable_lock("foo");

        let mut manifest = ManifestLatest::default();
        manifest
            .install
            .inner_mut()
            .insert(foo_iid.clone(), foo_descriptor.clone().into());

        // lockfile for only system_1
        let locked = Lockfile {
            version: Version::<1>,
            manifest: manifest.as_typed_only(),
            packages: vec![foo_locked.clone().into()],
            compose: None,
        };

        // system_2 is added to the manifest
        manifest.options.systems = Some(vec![system_1.to_string(), system_2.to_string()]);

        let resolved = resolution(&manifest);
        let flake_installables = LockManifest::collect_flake_installables(&resolved);

        let (locked, to_resolve): (Vec<_>, Vec<_>) =
            LockManifest::split_locked_flake_installables(flake_installables, Some(&locked))
                .unwrap();

        assert_eq!(locked, vec![]);
        assert_eq!(
            to_resolve,
            [system_1, system_2].map(|system| FlakeInstallableToLock {
                install_id: foo_iid.clone(),
                descriptor: foo_descriptor.clone(),
                system: system.to_string(),
            })
        );
    }

    /// If all packages are already locked, return without locking/resolution.
    /// Locked packages keep their recorded build.
    #[tokio::test]
    async fn lock_manifest_noop_if_fully_locked() {
        let (flox, _tempdir) = flox_instance();
        let (foo_iid, foo_descriptor, mut foo_locked) = fake_catalog_package_lock("foo", None);
        foo_locked.build_coordinate = Some(flox_core::data::BuildCoordinate::new(10, 0, 100));
        foo_locked.source_is_base_catalog = Some(false);
        let (bar_iid, bar_descriptor, bar_locked) = fake_flake_installable_lock("bar");

        let mut manifest = mk_test_manifest_from_contents(with_latest_schema(""));
        let inner_manifest = manifest.as_latest_schema_mut();
        inner_manifest.options.systems = Some(vec![PackageSystem::Aarch64Darwin.to_string()]);
        inner_manifest
            .install
            .inner_mut()
            .insert(foo_iid.clone(), foo_descriptor.clone());
        inner_manifest
            .install
            .inner_mut()
            .insert(bar_iid.clone(), bar_descriptor.clone().into());

        let locked = Lockfile {
            version: Version::<1>,
            manifest: manifest.as_typed_only(),
            packages: vec![foo_locked.into(), bar_locked.into()],
            compose: None,
        };

        let locked_manifest = LockManifest::lock_manifest(
            &flox,
            &manifest.as_migrated_typed_only(),
            Some(&locked),
            &IncludeFetcher {
                base_directory: None,
            },
        )
        .await
        .unwrap();

        assert_eq!(locked_manifest, locked);
    }

    /// Adding a package re-resolves its group. A package already in the group
    /// keeps its derivation but records the build of the page it resolved
    /// from, which can differ from the one in the seed lockfile.
    #[tokio::test]
    async fn relocked_package_records_the_build_of_the_new_resolution() {
        let (foo_iid, foo_descriptor, mut foo_locked) = fake_catalog_package_lock("foo", None);
        foo_locked.build_coordinate = Some(flox_core::data::BuildCoordinate::new(10, 0, 100));
        foo_locked.source_is_base_catalog = Some(false);
        let (bar_iid, bar_descriptor, _) = fake_catalog_package_lock("bar", None);

        let mut seed_manifest = mk_test_manifest_from_contents(with_latest_schema(""));
        let inner_seed_manifest = seed_manifest.as_latest_schema_mut();
        inner_seed_manifest.options.systems = Some(vec![PackageSystem::Aarch64Darwin.to_string()]);
        inner_seed_manifest
            .install
            .inner_mut()
            .insert(foo_iid.clone(), foo_descriptor);
        let seed = Lockfile {
            version: Version::<1>,
            manifest: seed_manifest.as_typed_only(),
            packages: vec![foo_locked.clone().into()],
            compose: None,
        };

        let mut manifest = seed_manifest.clone();
        manifest
            .as_latest_schema_mut()
            .install
            .inner_mut()
            .insert(bar_iid.clone(), bar_descriptor);

        let resolved = |locked: &LockedPackageCatalog, src_rev_count| PackageResolutionInfo {
            attr_path: locked.attr_path.clone(),
            pkg_path: locked.attr_path.clone(),
            broken: Some(false),
            catalog: Some("myorg".to_string()),
            derivation: locked.derivation.clone(),
            description: None,
            insecure: Some(false),
            install_id: locked.install_id.clone(),
            license: None,
            locked_url: locked.locked_url.clone(),
            name: locked.name.clone(),
            outputs: PackageOutputs(vec![]),
            outputs_to_install: None,
            pname: locked.pname.clone(),
            rev: locked.rev.clone(),
            rev_count: locked.rev_count,
            rev_date: locked.rev_date,
            scrape_date: None,
            stabilities: None,
            unfree: Some(false),
            version: locked.version.clone(),
            system: PackageSystem::Aarch64Darwin,
            cache_uri: None,
            missing_builds: None,
            build_coordinate: BuildCoordinate {
                src_rev_count,
                catalog_inputs_index: 0,
                base_rev_count: 101,
            },
            source_is_base_catalog: false,
        };
        let (_, _, bar_locked) = fake_catalog_package_lock("bar", None);
        let mut client = MockClient::new();
        reset_mocks(&mut client, vec![Response::Resolve(vec![
            ResolvedPackageGroup {
                msgs: vec![],
                name: DEFAULT_GROUP_NAME.to_string(),
                page: Some(CatalogPage {
                    page: 2,
                    complete: true,
                    url: "url".to_string(),
                    packages: Some(vec![resolved(&foo_locked, 10), resolved(&bar_locked, 20)]),
                    msgs: vec![],
                }),
                candidate_pages: vec![],
            },
        ])]);

        let packages = LockManifest::resolve_manifest(
            &resolution(manifest.as_latest_schema()),
            Some(&seed),
            &client,
            &InstallableLockerMock::new(),
        )
        .await
        .unwrap();

        let foo = packages
            .iter()
            .filter_map(LockedPackage::as_catalog_package_ref)
            .find(|pkg| pkg.install_id == foo_iid)
            .unwrap();
        assert_eq!(foo.derivation, foo_locked.derivation);
        assert_eq!(
            foo.build_coordinate,
            Some(flox_core::data::BuildCoordinate::new(10, 0, 101))
        );
    }

    proptest! {
        // This probably isn't the best suited for proptest as there are lots of
        // writes to disk.
        // 32 cases takes .1-.2 seconds for me
        #![proptest_config(ProptestConfig::with_cases(32))]
        /// If we lock twice, the second lockfile should be the same as the first
        /// Use manifests without [install] sections so we don't have to
        /// generate resolution responses
        #[test]
        fn lock_manifest_noop_if_locked_without_install_section((flox, tempdir, environments_to_include) in generate_path_environments_without_install_or_include(3)) {
            let mut manifest = empty_test_migrated_manifest();
            let inner_manifest = manifest.as_latest_schema_mut();
            inner_manifest.include = Include {
                    environments: environments_to_include
                        .into_iter()
                        .map(|(dir, _)| IncludeDescriptor::Local {
                            dir,
                            name: None,
                        })
                        .collect(),
                };

            // Lock
            let lockfile = LockManifest::lock_manifest(&flox, &manifest.as_migrated_typed_only(), None, &IncludeFetcher {
                base_directory: Some(tempdir.path().to_path_buf()),
            })
            .block_on()
            .unwrap();

            // Lock again with a mock_include_fetcher
            let lockfile_2 =
                LockManifest::lock_manifest(&flox, &manifest.as_migrated_typed_only(), Some(&lockfile), &mock_include_fetcher())
                    .block_on()
                    .unwrap();

            prop_assert_eq!(lockfile, lockfile_2);
        }
    }

    /// If flake installables are already locked, no locking should occur.
    /// Catalog packages are still being resolved if not locked.
    #[tokio::test]
    async fn skip_flake_installables_noop_if_fully_locked() {
        let (bar_iid, bar_descriptor, bar_locked) = fake_flake_installable_lock("bar");

        let mut manifest = ManifestLatest::default();
        manifest.options.systems = Some(vec![PackageSystem::Aarch64Darwin.to_string()]);
        manifest.install.inner_mut().insert(
            "hello".to_string(),
            ManifestPackageDescriptor::Catalog(PackageDescriptorCatalog {
                pkg_path: "hello".to_string(),
                pkg_group: None,
                priority: None,
                version: None,
                systems: None,
                outputs: None,
            }),
        );
        manifest
            .install
            .inner_mut()
            .insert(bar_iid.clone(), bar_descriptor.clone().into());

        let locked = Lockfile {
            version: Version::<1>,
            manifest: manifest.as_typed_only(),
            packages: vec![bar_locked.into()],
            compose: None,
        };

        // TODO: it would probably be better to tweak
        // fake_flake_installable_lock to return a system specific descriptor
        // and use plain hello mock
        let client_mock = auto_recording_catalog_client("hello_aarch64-darwin");

        let resolved_packages = LockManifest::resolve_manifest(
            &resolution(&manifest),
            Some(&locked),
            &client_mock,
            &PanickingLocker,
        )
        .await
        .unwrap();

        assert_eq!(resolved_packages.len(), 2, "{:#?}", resolved_packages);
    }

    /// If catalog packages are already locked, no locking should occur.
    /// Installables are still being resolved if not locked.
    #[tokio::test]
    async fn skip_catalog_package_if_fully_locked() {
        let (foo_iid, foo_descriptor, foo_locked) = fake_catalog_package_lock("foo", None);
        let (bar_iid, bar_descriptor, bar_locked) = fake_flake_installable_lock("bar");

        let mut manifest = ManifestLatest::default();
        manifest.options.systems = Some(vec![PackageSystem::Aarch64Darwin.to_string()]);
        manifest
            .install
            .inner_mut()
            .insert(foo_iid.clone(), foo_descriptor.clone());
        manifest
            .install
            .inner_mut()
            .insert(bar_iid.clone(), bar_descriptor.clone().into());

        let locked = Lockfile {
            version: Version::<1>,
            manifest: manifest.as_typed_only(),
            packages: vec![foo_locked.into()],
            compose: None,
        };

        let locker_mock = InstallableLockerMock::new();
        locker_mock.push_lock_result(Ok(bar_locked.locked_installable));

        let resolved_packages = LockManifest::resolve_manifest(
            &resolution(&manifest),
            Some(&locked),
            &MockClient::default(),
            &locker_mock,
        )
        .await
        .unwrap();

        assert_eq!(resolved_packages.len(), 2, "{:#?}", resolved_packages);
    }

    /// If catalog packages are already locked, no locking should occur.
    /// Installables are still being resolved if not locked.
    #[tokio::test]
    async fn update_priority_if_fully_locked() {
        let (foo_iid, foo_descriptor, foo_locked) = fake_catalog_package_lock("foo", None);

        let mut manifest = ManifestLatest::default();
        manifest.options.systems = Some(vec![PackageSystem::Aarch64Darwin.to_string()]);
        manifest
            .install
            .inner_mut()
            .insert(foo_iid.clone(), foo_descriptor.clone());

        let locked = Lockfile {
            version: Version::<1>,
            manifest: manifest.as_typed_only(),
            packages: vec![foo_locked.clone().into()],
            compose: None,
        };

        let mut foo_descriptor_priority_after = foo_descriptor.unwrap_catalog_descriptor().unwrap();
        foo_descriptor_priority_after.priority = Some(1);

        let mut foo_locked_priority_after = foo_locked.clone();
        foo_locked_priority_after.priority = 1;

        let mut manifest_priority_after = manifest.clone();
        manifest_priority_after.install.inner_mut().insert(
            foo_iid.clone(),
            foo_descriptor_priority_after.clone().into(),
        );

        let locker_mock = InstallableLockerMock::new();
        let resolved_packages = LockManifest::resolve_manifest(
            &resolution(&manifest_priority_after),
            Some(&locked),
            &MockClient::default(),
            &locker_mock,
        )
        .await
        .unwrap();

        assert_eq!(resolved_packages.as_slice(), &[
            foo_locked_priority_after.into()
        ]);
    }

    /// [Lockfile::lock_manifest] returns an error if an already
    /// locked package is no longer allowed
    #[tokio::test]
    async fn lock_manifest_catches_not_allowed_package() {
        // Create a manifest and lockfile with an unfree package foo.
        // Don't set `options.allow.unfree`
        let (foo_iid, foo_descriptor_one_system, mut foo_locked) =
            fake_catalog_package_lock("foo", None);
        foo_locked.unfree = Some(true);
        let mut manifest = ManifestLatest::default();
        manifest
            .install
            .inner_mut()
            .insert(foo_iid.clone(), foo_descriptor_one_system.clone());

        let locked = Lockfile {
            version: Version::<1>,
            manifest: manifest.as_typed_only(),
            packages: vec![foo_locked.into()],
            compose: None,
        };

        // Set `options.allow.unfree = false` in the manifest, but not the lockfile
        manifest.options.allow.unfree = Some(false);

        let client = MockClient::new();
        assert!(matches!(
            LockManifest::resolve_manifest(
                &resolution(&manifest),
                Some(&locked),
                &client,
                &InstallableLockerMock::new()
            )
            .await
            .unwrap_err(),
            ResolveError::UnfreeNotAllowed { .. }
        ));
    }

    /// A stability that the Flox Catalog rejects is explained with the
    /// stabilities it provides, rather than with the catalog's raw error.
    #[tokio::test]
    async fn lock_manifest_explains_unknown_stability() {
        let (foo_iid, foo_descriptor, _) = fake_catalog_package_lock("foo", Some("tools"));
        let mut manifest = ManifestLatest::default();
        manifest.install.inner_mut().insert(foo_iid, foo_descriptor);
        manifest
            .pkg_groups
            .inner_mut()
            .insert("tools".to_string(), PkgGroup {
                stability: Some("lst".to_string()),
            });

        let mut client = MockClient::new();
        reset_mocks(&mut client, vec![
            Response::Error(GenericResponse {
                inner: ApiErrorResponse {
                    detail: "Invalid stability 'lst' in group 'tools'.".to_string(),
                },
                status: 422,
            }),
            Response::GetBaseCatalog(BaseCatalogInfo::new_mock()),
        ]);

        let err = LockManifest::resolve_manifest(
            &resolution(&manifest),
            None,
            &client,
            &InstallableLockerMock::new(),
        )
        .await
        .unwrap_err();

        let ResolveError::UnknownStability {
            setting,
            stability,
            available,
            in_include,
        } = err
        else {
            panic!("expected an unknown stability error, got: {err:?}");
        };
        assert_eq!(
            (setting, stability, available, in_include),
            (
                StabilitySetting::PkgGroup("tools".to_string()),
                "lst".to_string(),
                vec!["stable".to_string(), "not-default".to_string()],
                false
            )
        );
    }

    /// A bad `options.stability` is reported as such, not as the stability
    /// of one of the pkg-groups that inherit it.
    #[tokio::test]
    async fn lock_manifest_explains_unknown_options_stability() {
        let mut manifest = ManifestLatest::default();
        for (name, group) in [("foo", Some("tools")), ("bar", None)] {
            let (iid, descriptor, _) = fake_catalog_package_lock(name, group);
            manifest.install.inner_mut().insert(iid, descriptor);
        }
        manifest.options.stability = Some("lst".to_string());

        let mut client = MockClient::new();
        reset_mocks(&mut client, vec![
            catalog_error_response(422),
            Response::GetBaseCatalog(BaseCatalogInfo::new_mock()),
        ]);

        let err = LockManifest::resolve_manifest(
            &resolution(&manifest),
            None,
            &client,
            &InstallableLockerMock::new(),
        )
        .await
        .unwrap_err();

        let ResolveError::UnknownStability { setting, .. } = err else {
            panic!("expected an unknown stability error, got: {err:?}");
        };
        assert_eq!(setting, StabilitySetting::Options);
    }

    /// An unknown stability is only attributed to the composer if the
    /// composer itself sets it.
    #[test]
    fn mark_included_stability_checks_composer_setting() {
        let unknown = |setting: StabilitySetting| ResolveError::UnknownStability {
            setting,
            stability: "lst".to_string(),
            available: vec![],
            in_include: false,
        };
        let mut composer = ManifestLatest::default();
        composer
            .pkg_groups
            .inner_mut()
            .insert("tools".to_string(), PkgGroup {
                stability: Some("lst".to_string()),
            });

        let in_include = [
            StabilitySetting::PkgGroup("tools".to_string()),
            StabilitySetting::PkgGroup("other".to_string()),
            StabilitySetting::Options,
        ]
        .map(|setting| {
            match LockManifest::mark_included_stability(unknown(setting), &composer) {
                ResolveError::UnknownStability { in_include, .. } => in_include,
                err => panic!("expected an unknown stability error, got: {err:?}"),
            }
        });

        assert_eq!(in_include, [false, true, true]);
    }

    /// Resolve a manifest whose `tools` pkg-group has `stability`, with the
    /// catalog returning `responses`.
    async fn resolve_error_with_stability(
        stability: &str,
        responses: Vec<Response>,
    ) -> ResolveError {
        let (foo_iid, foo_descriptor, _) = fake_catalog_package_lock("foo", Some("tools"));
        let mut manifest = ManifestLatest::default();
        manifest.install.inner_mut().insert(foo_iid, foo_descriptor);
        manifest
            .pkg_groups
            .inner_mut()
            .insert("tools".to_string(), PkgGroup {
                stability: Some(stability.to_string()),
            });
        let mut client = MockClient::new();
        reset_mocks(&mut client, responses);

        LockManifest::resolve_manifest(
            &resolution(&manifest),
            None,
            &client,
            &InstallableLockerMock::new(),
        )
        .await
        .unwrap_err()
    }

    fn catalog_error_response(status: u16) -> Response {
        Response::Error(GenericResponse {
            inner: ApiErrorResponse {
                detail: "catalog error".to_string(),
            },
            status,
        })
    }

    /// Only an unprocessable request can be caused by an unknown stability,
    /// so other errors are returned as is, without fetching the available
    /// stabilities.
    #[tokio::test]
    async fn lock_manifest_keeps_catalog_error_for_other_statuses() {
        // Fetching the base catalog info would fail, since it isn't mocked.
        let err = resolve_error_with_stability("lst", vec![catalog_error_response(500)]).await;

        assert!(matches!(err, ResolveError::CatalogResolve(_)), "{err:?}");
    }

    /// Without the available stabilities, the catalog's error is returned as
    /// is.
    #[tokio::test]
    async fn lock_manifest_keeps_catalog_error_without_base_catalog_info() {
        let err = resolve_error_with_stability("lst", vec![
            catalog_error_response(422),
            catalog_error_response(500),
        ])
        .await;

        assert!(matches!(err, ResolveError::CatalogResolve(_)), "{err:?}");
    }

    /// An unprocessable request with only known stabilities has another
    /// cause, so the catalog's error is returned as is.
    #[tokio::test]
    async fn lock_manifest_keeps_catalog_error_for_known_stabilities() {
        let err = resolve_error_with_stability("stable", vec![
            catalog_error_response(422),
            Response::GetBaseCatalog(BaseCatalogInfo::new_mock()),
        ])
        .await;

        assert!(matches!(err, ResolveError::CatalogResolve(_)), "{err:?}");
    }

    /// [Lockfile::lock_manifest] returns an error if the server
    /// returns a package that is not allowed.
    #[cfg_attr(
        all(target_os = "macos", target_arch = "x86_64"),
        ignore = "catalog recordings don't cover x86_64-darwin"
    )]
    #[tokio::test]
    async fn lock_manifest_catches_not_allowed_package_from_server() {
        let manifest = Manifest::parse_and_migrate(
            indoc! {r#"
            version = 1

            [install]
            hello.pkg-path = "hello"

            [options]
            allow.unfree = false
        "#},
            None,
        )
        .unwrap();

        // Return a response that says foo is unfree.
        // If this happens, it's a bug in the server, which is why we don't use
        // a mock for this test.
        let client = catalog_replay_client(
            GENERATED_DATA.join("resolve/hello_buggy_unfree_server_response.yaml"),
        )
        .await;
        assert!(matches!(
            LockManifest::resolve_manifest(
                &resolution(manifest.as_latest_schema()),
                None,
                &client,
                &InstallableLockerMock::new()
            )
            .await
            .unwrap_err(),
            ResolveError::UnfreeNotAllowed { .. }
        ));
    }

    /// [Lockfile::check_packages_are_allowed] returns an error
    /// when it finds a disallowed license
    #[test]
    fn check_packages_are_allowed_disallowed_license() {
        let (_, _, mut foo_locked) = fake_catalog_package_lock("foo", None);
        foo_locked.license = Some("disallowed".to_string());

        assert!(matches!(
            LockManifest::check_packages_are_allowed(&vec![foo_locked], &Allows {
                unfree: None,
                broken: None,
                licenses: Some(vec!["allowed".to_string()])
            }),
            Err(ResolveError::LicenseNotAllowed { .. })
        ));
    }

    /// [Lockfile::check_packages_are_allowed] does not error when
    /// a package's license is allowed
    #[test]
    fn check_packages_are_allowed_allowed_license() {
        let (_, _, mut foo_locked) = fake_catalog_package_lock("foo", None);
        foo_locked.license = Some("allowed".to_string());

        assert!(
            LockManifest::check_packages_are_allowed(&vec![foo_locked], &Allows {
                unfree: None,
                broken: None,
                licenses: Some(vec!["allowed".to_string()])
            })
            .is_ok()
        );
    }

    /// [Lockfile::check_packages_are_allowed] allows any license if allowed
    /// licenses is empty
    #[test]
    fn check_packages_are_allowed_for_empty_licenses() {
        let (_, _, mut foo_locked) = fake_catalog_package_lock("foo", None);
        foo_locked.license = Some("allowed".to_string());

        assert!(
            LockManifest::check_packages_are_allowed(&vec![foo_locked], &Allows {
                unfree: None,
                broken: None,
                licenses: Some(vec![]),
            })
            .is_ok()
        );
    }

    /// [Lockfile::check_packages_are_allowed] returns an error
    /// when a package is broken even if `allow.broken` is unset
    #[test]
    fn check_packages_are_allowed_broken_default() {
        let (_, _, mut foo_locked) = fake_catalog_package_lock("foo", None);
        foo_locked.broken = Some(true);

        assert!(matches!(
            LockManifest::check_packages_are_allowed(&vec![foo_locked], &Allows {
                unfree: None,
                broken: None,
                licenses: None
            }),
            Err(ResolveError::BrokenNotAllowed { .. })
        ));
    }

    /// [Lockfile::check_packages_are_allowed] does not error for a
    /// broken package when `allow.broken = true`
    #[test]
    fn check_packages_are_allowed_broken_true() {
        let (_, _, mut foo_locked) = fake_catalog_package_lock("foo", None);
        foo_locked.broken = Some(true);

        assert!(
            LockManifest::check_packages_are_allowed(&vec![foo_locked], &Allows {
                unfree: None,
                broken: Some(true),
                licenses: None
            })
            .is_ok()
        );
    }

    /// [Lockfile::check_packages_are_allowed] returns an error
    /// when a package is broken and `allow.broken = false`
    #[test]
    fn check_packages_are_allowed_broken_false() {
        let (_, _, mut foo_locked) = fake_catalog_package_lock("foo", None);
        foo_locked.broken = Some(true);

        assert!(matches!(
            LockManifest::check_packages_are_allowed(&vec![foo_locked], &Allows {
                unfree: None,
                broken: Some(false),
                licenses: None
            }),
            Err(ResolveError::BrokenNotAllowed { .. })
        ));
    }

    /// [Lockfile::check_packages_are_allowed] does not error for
    /// an unfree package when `allow.unfree` is unset
    #[test]
    fn check_packages_are_allowed_unfree_default() {
        let (_, _, mut foo_locked) = fake_catalog_package_lock("foo", None);
        foo_locked.unfree = Some(true);

        assert!(
            LockManifest::check_packages_are_allowed(&vec![foo_locked], &Allows {
                unfree: None,
                broken: None,
                licenses: None
            })
            .is_ok()
        );
    }

    /// [Lockfile::check_packages_are_allowed] does not error for a
    /// an unfree package when `allow.unfree = true`
    #[test]
    fn check_packages_are_allowed_unfree_true() {
        let (_, _, mut foo_locked) = fake_catalog_package_lock("foo", None);
        foo_locked.unfree = Some(true);

        assert!(
            LockManifest::check_packages_are_allowed(&vec![foo_locked], &Allows {
                unfree: Some(true),
                broken: None,
                licenses: None
            })
            .is_ok()
        );
    }

    /// [Lockfile::check_packages_are_allowed] returns an error
    /// when a package is unfree and `allow.unfree = false`
    #[test]
    fn check_packages_are_allowed_unfree_false() {
        let (_, _, mut foo_locked) = fake_catalog_package_lock("foo", None);
        foo_locked.unfree = Some(true);

        assert!(matches!(
            LockManifest::check_packages_are_allowed(&vec![foo_locked], &Allows {
                unfree: Some(false),
                broken: None,
                licenses: None
            }),
            Err(ResolveError::UnfreeNotAllowed { .. })
        ));
    }

    #[test]
    fn respects_flake_descriptor_systems() {
        let manifest_contents = with_latest_schema(formatdoc! {r#"
        [install]
        bpftrace.flake = "github:NixOS/nixpkgs#bpftrace"
        bpftrace.systems = ["x86_64-linux"]

        [options]
        systems = ["aarch64-linux", "x86_64-linux"]
        "#});
        let manifest = toml_edit::de::from_str::<ManifestLatest>(&manifest_contents).unwrap();
        let installables =
            LockManifest::collect_flake_installables(&resolution(&manifest)).collect::<Vec<_>>();
        assert_eq!(installables.len(), 1);
        assert_eq!(installables[0].system.as_str(), "x86_64-linux");
    }

    /// [LockManifest::merge_manifest] fetches an included environment when it is
    /// not already locked
    #[test]
    fn merge_manifest_fetches_included_environment() {
        let (flox, tempdir) = flox_instance();
        let manifest_contents = with_latest_schema(indoc! {r#"
        [include]
        environments = [
          { dir = "dep1" }
        ]
        "#});
        let manifest = toml_edit::de::from_str::<ManifestLatest>(&manifest_contents).unwrap();

        // Create dep1 environment
        let dep1_path = tempdir.path().join("dep1");
        let dep1_manifest_contents = with_latest_schema(indoc! {r#"
        [vars]
        foo = "dep1"
        "#});

        std::fs::create_dir(&dep1_path).unwrap();
        let mut dep1 = new_path_environment_in(&flox, &dep1_manifest_contents, &dep1_path);
        dep1.lockfile(&flox).unwrap();

        // Merge
        let (merged, compose) = LockManifest::merge_manifest(
            &flox,
            &manifest,
            None,
            &IncludeFetcher {
                base_directory: Some(tempdir.path().to_path_buf()),
            },
            ManifestMerger::Shallow(ShallowMerger),
            None,
        )
        .unwrap();

        assert_eq!(merged, ManifestLatest {
            vars: Vars::from_map(BTreeMap::from([("foo".to_string(), "dep1".to_string())])),
            ..Default::default()
        });
        assert_eq!(
            compose.unwrap().include[0].manifest,
            toml_edit::de::from_str(&dep1_manifest_contents).unwrap()
        )
    }

    /// [LockManifest::merge_manifest] preserves precedence of includes
    #[test]
    fn merge_manifest_preserves_include_order() {
        let (flox, tempdir) = flox_instance();
        let manifest_contents = with_latest_schema(indoc! {r#"
        [include]
        environments = [
          { dir = "lowest_precedence" },
          { dir = "higher_precedence" }
        ]

        [vars]
        foo = "highest_precedence"
        "#});
        let manifest = toml_edit::de::from_str::<ManifestLatest>(&manifest_contents).unwrap();

        // Create lowest_precedence environment
        let lowest_precedence_path = tempdir.path().join("lowest_precedence");
        let lowest_precedence_manifest_contents = with_latest_schema(indoc! {r#"
        [vars]
        foo = "lowest_precedence"
        bar = "lowest_precedence"
        "#});
        std::fs::create_dir(&lowest_precedence_path).unwrap();
        let mut lowest_precedence = new_path_environment_in(
            &flox,
            &lowest_precedence_manifest_contents,
            &lowest_precedence_path,
        );
        lowest_precedence.lockfile(&flox).unwrap();

        // Create higher precedence environment
        let higher_precedence_path = tempdir.path().join("higher_precedence");
        let higher_precedence_manifest_contents = with_latest_schema(indoc! {r#"
        [vars]
        foo = "higher_precedence"
        bar = "higher_precedence"
        "#});
        std::fs::create_dir(&higher_precedence_path).unwrap();
        let mut higher_precedence = new_path_environment_in(
            &flox,
            &higher_precedence_manifest_contents,
            &higher_precedence_path,
        );
        higher_precedence.lockfile(&flox).unwrap();

        // Merge
        let (merged, compose) = LockManifest::merge_manifest(
            &flox,
            &manifest,
            None,
            &IncludeFetcher {
                base_directory: Some(tempdir.path().to_path_buf()),
            },
            ManifestMerger::Shallow(ShallowMerger),
            None,
        )
        .unwrap();

        assert_eq!(merged, ManifestLatest {
            vars: Vars::from_map(BTreeMap::from([
                ("foo".to_string(), "highest_precedence".to_string()),
                ("bar".to_string(), "higher_precedence".to_string())
            ])),
            ..Default::default()
        });
        assert_eq!(
            compose.as_ref().unwrap().include[0].manifest,
            toml_edit::de::from_str(&lowest_precedence_manifest_contents).unwrap()
        );
        assert_eq!(
            compose.unwrap().include[1].manifest,
            toml_edit::de::from_str(&higher_precedence_manifest_contents).unwrap()
        );
    }

    /// Skipping fetching an already fetched environment shouldn't break
    /// precedence.
    ///
    /// Suppose an environment starts out with a single included environment,
    /// middle_precedence,
    /// and the environment is merged.
    /// Then suppose two other environments lowest_precedence and
    /// highest_precedence are added.
    /// Precedence should still reflect the order of included environments.
    #[tokio::test]
    async fn merge_manifest_respects_precedence_when_skipping_fetch() {
        let (flox, tempdir) = flox_instance();

        let manifest_contents = with_latest_schema(indoc! {r#"
        [include]
        environments = [
          { dir = "middle_precedence" }
        ]
        "#});
        let manifest = mk_test_manifest_from_contents(&manifest_contents);

        // Create middle_precedence environment
        let middle_precedence_path = tempdir.path().join("middle_precedence");
        let middle_precedence_manifest_contents = with_latest_schema(indoc! {r#"
        [vars]
        foo = "middle_precedence"
        "#});
        std::fs::create_dir(&middle_precedence_path).unwrap();
        let mut middle_precedence = new_path_environment_in(
            &flox,
            &middle_precedence_manifest_contents,
            &middle_precedence_path,
        );
        middle_precedence.lockfile(&flox).unwrap();

        // Lock
        let include_fetcher = IncludeFetcher {
            base_directory: Some(tempdir.path().to_path_buf()),
        };

        let lockfile = LockManifest::lock_manifest(
            &flox,
            &manifest.as_migrated_typed_only(),
            None,
            &include_fetcher,
        )
        .await
        .unwrap();

        // Edit manifest to include two more includes
        let manifest_contents = with_latest_schema(indoc! {r#"
        [include]
        environments = [
          { dir = "lowest_precedence" },
          { dir = "middle_precedence" },
          { dir = "highest_precedence" },
        ]
        "#});
        let manifest = toml_edit::de::from_str::<ManifestLatest>(&manifest_contents).unwrap();

        // Create lowest_precedence environment
        let lowest_precedence_path = tempdir.path().join("lowest_precedence");
        let lowest_precedence_manifest_contents = with_latest_schema(indoc! {r#"
        [vars]
        foo = "lowest_precedence"
        "#});
        std::fs::create_dir(&lowest_precedence_path).unwrap();
        let mut lowest_precedence = new_path_environment_in(
            &flox,
            &lowest_precedence_manifest_contents,
            &lowest_precedence_path,
        );
        lowest_precedence.lockfile(&flox).unwrap();

        // Create highest_precedence environment
        let highest_precedence_path = tempdir.path().join("highest_precedence");
        let highest_precedence_manifest_contents = with_latest_schema(indoc! {r#"
        [vars]
        foo = "highest_precedence"
        "#});
        std::fs::create_dir(&highest_precedence_path).unwrap();
        let mut highest_precedence = new_path_environment_in(
            &flox,
            &highest_precedence_manifest_contents,
            &highest_precedence_path,
        );
        highest_precedence.lockfile(&flox).unwrap();

        // Merge
        let (merged, compose) = LockManifest::merge_manifest(
            &flox,
            &manifest,
            Some(&lockfile),
            &include_fetcher,
            ManifestMerger::Shallow(ShallowMerger),
            None,
        )
        .unwrap();

        assert_eq!(merged, ManifestLatest {
            vars: Vars::from_map(BTreeMap::from([(
                "foo".to_string(),
                "highest_precedence".to_string()
            ),])),
            ..Default::default()
        });
        assert_eq!(
            compose.as_ref().unwrap().include[0].manifest,
            toml_edit::de::from_str(&lowest_precedence_manifest_contents).unwrap()
        );
        assert_eq!(
            compose.as_ref().unwrap().include[1].manifest,
            toml_edit::de::from_str(&middle_precedence_manifest_contents).unwrap()
        );
        assert_eq!(
            compose.as_ref().unwrap().include[2].manifest,
            toml_edit::de::from_str(&highest_precedence_manifest_contents).unwrap()
        );
    }

    /// Re-merge after editing an included environment
    /// If modify_include_descriptor is true, modify the include descriptor
    /// which should trigger a re-fetch.
    /// Otherwise, re-merging should not re-fetch.
    async fn re_merge_after_editing_dep(modify_include_descriptor: bool) {
        let (flox, tempdir) = flox_instance();

        let mut manifest_contents = with_latest_schema(indoc! {r#"
            [include]
            environments = [
              { dir = "dep1" }
            ]
            "#});
        let mut manifest = mk_test_manifest_from_contents(manifest_contents);

        // Create dep1 environment
        let dep1_path = tempdir.path().join("dep1");
        let dep1_manifest_contents = with_latest_schema(indoc! {r#"
            [vars]
            foo = "dep1"
            "#});
        let dep1_manifest = mk_test_manifest_from_contents(&dep1_manifest_contents);

        std::fs::create_dir(&dep1_path).unwrap();
        let mut dep1 = new_path_environment_in(&flox, &dep1_manifest_contents, &dep1_path);
        dep1.lockfile(&flox).unwrap();

        // Lock
        let include_fetcher = IncludeFetcher {
            base_directory: Some(tempdir.path().to_path_buf()),
        };

        let lockfile = LockManifest::lock_manifest(
            &flox,
            &manifest.as_migrated_typed_only(),
            None,
            &include_fetcher,
        )
        .await
        .unwrap();

        assert_eq!(
            lockfile.manifest,
            ManifestLatest {
                schema_version: KnownSchemaVersion::latest().to_string(),
                vars: Vars::from_map(BTreeMap::from([("foo".to_string(), "dep1".to_string())])),
                ..Default::default()
            }
            .as_typed_only()
        );
        assert_eq!(
            lockfile.compose.as_ref().unwrap().include[0].manifest,
            dep1_manifest.as_typed_only()
        );

        // Edit dep1 and then change its name in the include descriptor and re-merge
        let dep1_edited_manifest_contents = with_latest_schema(indoc! {r#"
            [vars]
            foo = "dep1 edited"
            "#});
        let dep1_edited_manifest = mk_test_manifest_from_contents(&dep1_edited_manifest_contents);

        dep1.edit(&flox, dep1_edited_manifest_contents).unwrap();

        if modify_include_descriptor {
            manifest_contents = with_latest_schema(indoc! {r#"
                [include]
                environments = [
                  { dir = "dep1", name = "dep1 edited" }
                ]
                "#});
            manifest = mk_test_manifest_from_contents(manifest_contents);
        }

        // Merge
        let (merged, compose) = LockManifest::merge_manifest(
            &flox,
            manifest.as_latest_schema(),
            Some(&lockfile),
            &include_fetcher,
            ManifestMerger::Shallow(ShallowMerger),
            None,
        )
        .unwrap();

        assert_eq!(merged, ManifestLatest {
            schema_version: KnownSchemaVersion::latest().to_string(),
            vars: Vars::from_map(BTreeMap::from([(
                "foo".to_string(),
                if modify_include_descriptor {
                    "dep1 edited".to_string()
                } else {
                    "dep1".to_string()
                }
            )])),
            ..Default::default()
        });
        assert_eq!(
            compose.unwrap().include[0].manifest,
            if modify_include_descriptor {
                dep1_edited_manifest.as_typed_only()
            } else {
                dep1_manifest.as_typed_only()
            }
        );
    }

    /// If included environments have already been locked, the existing locked include should be used
    #[tokio::test]
    async fn merge_manifest_does_not_refetch_if_include_descriptor_unchanged() {
        re_merge_after_editing_dep(false).await;
    }

    /// [LockManifest::merge_manifest] re-fetches if any part of an include
    /// descriptor has changed
    #[tokio::test]
    async fn merge_manifest_refetches_if_include_descriptor_changed() {
        re_merge_after_editing_dep(true).await;
    }

    // [LockManifest::merge_manifest] doesn't leave stale locked includes
    #[tokio::test]
    async fn merge_manifest_removes_stale_locked_includes() {
        let (flox, tempdir) = flox_instance();

        let manifest_contents = with_latest_schema(indoc! {r#"
        [include]
        environments = [
          { dir = "dep1" }
        ]
        "#});
        let manifest = mk_test_manifest_from_contents(&manifest_contents);

        // Create dep1 environment
        let dep1_path = tempdir.path().join("dep1");
        let dep1_manifest_contents = with_latest_schema(indoc! {r#"
        [vars]
        foo = "dep1"
        "#});
        let dep1_manifest = toml_edit::de::from_str(&dep1_manifest_contents).unwrap();

        std::fs::create_dir(&dep1_path).unwrap();
        let mut dep1 = new_path_environment_in(&flox, &dep1_manifest_contents, &dep1_path);
        dep1.lockfile(&flox).unwrap();

        // Lock
        let include_fetcher = IncludeFetcher {
            base_directory: Some(tempdir.path().to_path_buf()),
        };

        let lockfile = LockManifest::lock_manifest(
            &flox,
            &manifest.as_migrated_typed_only(),
            None,
            &include_fetcher,
        )
        .await
        .unwrap();

        assert_eq!(
            lockfile.manifest,
            ManifestLatest {
                vars: Vars::from_map(BTreeMap::from([("foo".to_string(), "dep1".to_string())])),
                ..Default::default()
            }
            .as_typed_only()
        );
        assert_eq!(
            lockfile.compose.as_ref().unwrap().include[0].manifest,
            dep1_manifest,
        );

        // Remove the include of dep1
        let manifest_contents = indoc! {r#"
        version = 1
        "#};
        let manifest = Manifest::parse_and_migrate(manifest_contents, None).unwrap();

        // Merge
        let (merged, compose) = LockManifest::merge_manifest(
            &flox,
            manifest.as_latest_schema(),
            Some(&lockfile),
            &include_fetcher,
            ManifestMerger::Shallow(ShallowMerger),
            None,
        )
        .unwrap();

        assert_eq!(&merged, manifest.as_latest_schema());

        assert!(compose.is_none());
    }

    /// [LockManifest::merge_manifest] errors if locked include names are not unique
    #[test]
    fn merge_manifest_errors_for_non_unique_include_names() {
        let (flox, tempdir) = flox_instance();

        let manifest_contents = with_latest_schema(indoc! {r#"
        [include]
        environments = [
          { dir = "dep1" },
          { dir = "dep2" }
        ]
        "#});
        let manifest = toml_edit::de::from_str::<ManifestLatest>(&manifest_contents).unwrap();

        // Create dep1 named dep
        let dep1_path = tempdir.path().join("dep1");
        let dep1_manifest_contents = with_latest_schema("");
        std::fs::create_dir(&dep1_path).unwrap();
        let mut dep1 =
            new_named_path_environment_in(&flox, &dep1_manifest_contents, &dep1_path, "dep");
        dep1.lockfile(&flox).unwrap();

        // Create dep2 named dep
        let dep2_path = tempdir.path().join("dep2");
        let dep2_manifest_contents = with_latest_schema("");
        std::fs::create_dir(&dep2_path).unwrap();
        let mut dep2 =
            new_named_path_environment_in(&flox, &dep2_manifest_contents, &dep2_path, "dep");
        dep2.lockfile(&flox).unwrap();

        // LockManifest
        let include_fetcher = IncludeFetcher {
            base_directory: Some(tempdir.path().to_path_buf()),
        };

        let err = LockManifest::merge_manifest(
            &flox,
            &manifest,
            None,
            &include_fetcher,
            ManifestMerger::Shallow(ShallowMerger),
            None,
        )
        .unwrap_err();

        let RecoverableMergeError::Catchall(message) = err else {
            panic!();
        };
        assert_eq!(
            message,
            indoc! {"multiple environments in include.environments have the name 'dep'
            A unique name can be provided with the 'name' field."}
        );
    }

    #[test]
    fn merge_manifest_uses_the_merged_manifests_of_includes() {
        let env_ref = RemoteEnvironmentRef::new("owner", "name").unwrap();
        let (flox, _tempdir) = flox_instance_with_optional_floxhub(Some(env_ref.owner()));

        // Create two "child" environments, local and remote.
        let dep_child_local_manifest = with_latest_schema(indoc! {r#"
                [vars]
                child_local = "hi"
            "#});
        let mut dep_child_local = new_path_environment(&flox, &dep_child_local_manifest);
        dep_child_local.lockfile(&flox).unwrap();

        let dep_child_remote_manifest = with_latest_schema(indoc! {r#"
                [vars]
                child_remote = "hi"
            "#});
        let _dep_child_remote = mock_remote_environment(
            &flox,
            &dep_child_remote_manifest,
            env_ref.owner().clone(),
            Some(&env_ref.name().to_string()),
        );

        // Create a "parent" environment that includes the local and remote "children".
        let dep_parent_manifest = with_latest_schema(formatdoc! {r#"
                [vars]
                parent = "hi"

                [include]
                environments = [
                    {{ dir = "{include_path}" }},
                    {{ remote = "owner/name" }},
                ]
            "#, include_path = dep_child_local.parent_path().unwrap().to_string_lossy() });
        let mut dep_parent = new_path_environment(&flox, &dep_parent_manifest);
        dep_parent.lockfile(&flox).unwrap();

        // Create a composer environment that indirectly includes the "children".
        let composer_manifest = with_latest_schema(formatdoc! {r#"
                [vars]
                composer = "hi"

                [include]
                environments = [
                    {{ dir = "{include_path}" }},
                ]
            "#, include_path = &dep_parent.parent_path().unwrap().to_string_lossy() });
        let mut composer = new_path_environment(&flox, &composer_manifest);

        let lockfile: Lockfile = composer.lockfile(&flox).unwrap().into();
        assert_eq!(
            lockfile.manifest,
            ManifestLatest {
                vars: Vars::from_map(BTreeMap::from([
                    ("child_local".to_string(), "hi".to_string()),
                    ("child_remote".to_string(), "hi".to_string()),
                    ("parent".to_string(), "hi".to_string()),
                    ("composer".to_string(), "hi".to_string()),
                ])),
                ..Default::default()
            }
            .as_typed_only(),
            "composer should include fields from both indirect child includes"
        )
    }

    /// The later include takes priority as written, so its former default
    /// systems replace the earlier include's narrower list and then count as
    /// unset.
    #[test]
    fn merge_manifest_later_include_with_former_default_systems_replaces_earlier_list() {
        let (flox, tempdir) = flox_instance();
        let manifest_contents = with_latest_schema(indoc! {r#"
        [include]
        environments = [
          { dir = "lowest_precedence" },
          { dir = "higher_precedence" }
        ]
        "#});
        let manifest = toml_edit::de::from_str::<ManifestLatest>(&manifest_contents).unwrap();

        // Lock each included environment as it was before x86_64-darwin was
        // retired, since locking now removes the former default systems.
        let lowest_precedence_manifest_contents = with_latest_schema(indoc! {r#"
        [options]
        systems = ["aarch64-linux", "x86_64-linux"]
        "#});
        let lowest_precedence_path = tempdir.path().join("lowest_precedence");
        std::fs::create_dir(&lowest_precedence_path).unwrap();
        let lowest_precedence = new_path_environment_in(
            &flox,
            &lowest_precedence_manifest_contents,
            &lowest_precedence_path,
        );
        std::fs::write(
            lowest_precedence.lockfile_path(&flox).unwrap(),
            crate::utils::serialize_json_with_newline(&Lockfile {
                manifest: Manifest::parse_toml_typed(&lowest_precedence_manifest_contents)
                    .unwrap()
                    .as_typed_only(),
                ..Default::default()
            })
            .unwrap(),
        )
        .unwrap();

        let higher_precedence_manifest_contents = with_latest_schema(indoc! {r#"
        [options]
        systems = ["aarch64-darwin", "aarch64-linux", "x86_64-darwin", "x86_64-linux"]
        "#});
        let higher_precedence_path = tempdir.path().join("higher_precedence");
        std::fs::create_dir(&higher_precedence_path).unwrap();
        let higher_precedence = new_path_environment_in(
            &flox,
            &higher_precedence_manifest_contents,
            &higher_precedence_path,
        );
        std::fs::write(
            higher_precedence.lockfile_path(&flox).unwrap(),
            crate::utils::serialize_json_with_newline(&Lockfile {
                manifest: Manifest::parse_toml_typed(&higher_precedence_manifest_contents)
                    .unwrap()
                    .as_typed_only(),
                ..Default::default()
            })
            .unwrap(),
        )
        .unwrap();

        // Merge
        let (merged, _) = LockManifest::merge_manifest(
            &flox,
            &manifest,
            None,
            &IncludeFetcher {
                base_directory: Some(tempdir.path().to_path_buf()),
            },
            ManifestMerger::Shallow(ShallowMerger),
            None,
        )
        .unwrap();

        assert_eq!(merged, ManifestLatest::default());
    }

    /// The composer's own systems take priority over an include's former
    /// default systems.
    #[test]
    fn merge_manifest_composer_systems_override_include_with_former_default_systems() {
        let (flox, tempdir) = flox_instance();
        let manifest_contents = with_latest_schema(indoc! {r#"
        [include]
        environments = [
          { dir = "dep1" }
        ]

        [options]
        systems = ["aarch64-linux"]
        "#});
        let manifest = toml_edit::de::from_str::<ManifestLatest>(&manifest_contents).unwrap();

        // Lock the included environment as it was before x86_64-darwin was
        // retired, since locking now removes the former default systems.
        let dep1_manifest_contents = with_latest_schema(indoc! {r#"
        [options]
        systems = ["aarch64-darwin", "aarch64-linux", "x86_64-darwin", "x86_64-linux"]
        "#});
        let dep1_path = tempdir.path().join("dep1");
        std::fs::create_dir(&dep1_path).unwrap();
        let dep1 = new_path_environment_in(&flox, &dep1_manifest_contents, &dep1_path);
        std::fs::write(
            dep1.lockfile_path(&flox).unwrap(),
            crate::utils::serialize_json_with_newline(&Lockfile {
                manifest: Manifest::parse_toml_typed(&dep1_manifest_contents)
                    .unwrap()
                    .as_typed_only(),
                ..Default::default()
            })
            .unwrap(),
        )
        .unwrap();

        // Merge
        let (merged, _) = LockManifest::merge_manifest(
            &flox,
            &manifest,
            None,
            &IncludeFetcher {
                base_directory: Some(tempdir.path().to_path_buf()),
            },
            ManifestMerger::Shallow(ShallowMerger),
            None,
        )
        .unwrap();

        assert_eq!(merged, ManifestLatest {
            options: Options {
                systems: Some(vec!["aarch64-linux".to_string()]),
                ..Default::default()
            },
            ..Default::default()
        });
    }

    /// The message the catalog sends when stability 'lts' has no build of
    /// `install_id` on `system` that satisfies its version constraint.
    fn version_not_found_at_lts(
        install_id: &str,
        system: &str,
        available: &[&str],
    ) -> ResolutionMessage {
        ResolutionMessage::VersionNotFound(MsgVersionNotFound {
            level: MessageLevel::Error,
            msg: format!("No version of '{install_id}' found on '{system}'."),
            attr_path: install_id.to_string(),
            install_id: install_id.to_string(),
            system: system.to_string(),
            stability_availability: Some(StabilityAvailability {
                stability: "lts".to_string(),
                available: available.iter().map(|s| s.to_string()).collect(),
            }),
        })
    }

    /// The message the catalog sends when `install_id` has builds, but none
    /// at stability 'lts'.
    fn not_on_lts(install_id: &str, available: &[&str]) -> ResolutionMessage {
        ResolutionMessage::AttrPathNotFoundNotOnCurrentStability(
            MsgAttrPathNotFoundNotOnCurrentStability {
                level: MessageLevel::Error,
                msg: format!("The package '{install_id}' is not on stability 'lts'."),
                attr_path: install_id.to_string(),
                install_id: install_id.to_string(),
                stability_availability: StabilityAvailability {
                    stability: "lts".to_string(),
                    available: available.iter().map(|s| s.to_string()).collect(),
                },
            },
        )
    }

    /// The message the catalog sends when `install_id` has no build at any
    /// stability.
    fn not_in_catalog(install_id: &str) -> ResolutionMessage {
        ResolutionMessage::AttrPathNotFoundNotInCatalog(MsgAttrPathNotFoundNotInCatalog {
            level: MessageLevel::Error,
            msg: format!("The package '{install_id}' is not found in the catalog."),
            attr_path: install_id.to_string(),
            install_id: install_id.to_string(),
        })
    }

    /// Lock `manifest` against a catalog that fails its toplevel group with
    /// `msgs`.
    async fn resolution_failures(
        manifest: &str,
        msgs: Vec<ResolutionMessage>,
    ) -> Vec<ResolutionFailure> {
        let manifest = Manifest::parse_and_migrate(with_latest_schema(manifest), None).unwrap();
        let mut client = MockClient::new();
        reset_mocks(&mut client, vec![Response::Resolve(vec![
            ResolvedPackageGroup {
                msgs,
                name: DEFAULT_GROUP_NAME.to_string(),
                page: None,
                candidate_pages: vec![],
            },
        ])]);
        let err = LockManifest::resolve_manifest(
            &resolution(manifest.as_latest_schema()),
            None,
            &client,
            &InstallableLockerMock::new(),
        )
        .await
        .unwrap_err();
        let ResolveError::ResolutionFailed(failures) = err else {
            panic!("expected resolution failures, got: {err:?}");
        };
        failures.0
    }

    /// The catalog reports a missing version once per system. Those reports
    /// become one failure, at the stabilities that have it on every system.
    #[tokio::test]
    async fn version_unavailable_at_stability_is_one_failure_across_systems() {
        let failures = resolution_failures(
            indoc! {r#"
                [install]
                python3.pkg-path = "python3"
                python3.version = "3.12"

                [options]
                systems = ["aarch64-darwin", "x86_64-linux"]
                stability = "lts"
            "#},
            vec![
                version_not_found_at_lts("python3", "aarch64-darwin", &[
                    "stable", "staging", "unstable",
                ]),
                version_not_found_at_lts("python3", "x86_64-linux", &["staging", "unstable"]),
            ],
        )
        .await;

        assert_eq!(failures, vec![ResolutionFailure::UnavailableAtStability(
            UnavailableAtStability {
                install_id: "python3".to_string(),
                pkg_path: "python3".to_string(),
                pkg_group: DEFAULT_GROUP_NAME.to_string(),
                version: Some("3.12".to_string()),
                stability: "lts".to_string(),
                setting: StabilitySetting::Options,
                in_include: false,
                strictest_available: "staging".to_string(),
                other_available: vec!["unstable".to_string()],
            }
        )]);
    }

    /// Changing stability wouldn't help a version that no stability has on
    /// every system, so its failure doesn't mention stability.
    #[tokio::test]
    async fn version_unavailable_at_every_stability_is_one_failure_without_stability_advice() {
        let failures = resolution_failures(
            indoc! {r#"
                [install]
                python3.pkg-path = "python3"
                python3.version = "3.13"
                git.pkg-path = "git"
                git.version = "2.46"

                [options]
                systems = ["aarch64-darwin", "x86_64-linux"]
                stability = "lts"
            "#},
            vec![
                version_not_found_at_lts("python3", "aarch64-darwin", &[]),
                version_not_found_at_lts("python3", "x86_64-linux", &[]),
                // Each system has git 2.46, but at no stability in common
                version_not_found_at_lts("git", "aarch64-darwin", &["unstable"]),
                version_not_found_at_lts("git", "x86_64-linux", &["staging"]),
            ],
        )
        .await;

        assert_eq!(failures, vec![
            version_unavailable("python3", "3.13", &["aarch64-darwin", "x86_64-linux"], &[
                "aarch64-darwin",
                "x86_64-linux",
            ]),
            version_unavailable("git", "2.46", &["aarch64-darwin", "x86_64-linux"], &[
                "aarch64-darwin",
                "x86_64-linux",
            ]),
        ]);
    }

    fn version_unavailable(
        install_id: &str,
        version: &str,
        systems: &[&str],
        requested_systems: &[&str],
    ) -> ResolutionFailure {
        ResolutionFailure::VersionUnavailable(VersionUnavailable {
            install_id: install_id.to_string(),
            pkg_path: install_id.to_string(),
            version: Some(version.to_string()),
            systems: systems.iter().map(|s| s.to_string()).collect(),
            requested_systems: requested_systems.iter().map(|s| s.to_string()).collect(),
        })
    }

    /// The message the catalog sends when `install_id` has no version on
    /// `system` for a reason other than stability.
    fn version_not_found_unannotated(install_id: &str, system: &str) -> ResolutionMessage {
        ResolutionMessage::VersionNotFound(MsgVersionNotFound {
            level: MessageLevel::Error,
            msg: format!("No version of '{install_id}' found on '{system}'."),
            attr_path: install_id.to_string(),
            install_id: install_id.to_string(),
            system: system.to_string(),
            stability_availability: None,
        })
    }

    /// Changing stability can't fix a system whose failure the catalog didn't
    /// attribute to stability, and advice that only fixes the other systems
    /// would hide that failure. So one unannotated message for a package
    /// drops the stability advice for every system.
    #[tokio::test]
    async fn version_unavailable_on_a_system_for_another_reason_is_not_hidden() {
        let failures = resolution_failures(
            indoc! {r#"
                [install]
                python3.pkg-path = "python3"
                python3.version = "3.12"

                [options]
                systems = ["aarch64-darwin", "x86_64-linux"]
                stability = "lts"
            "#},
            vec![
                version_not_found_at_lts("python3", "aarch64-darwin", &[
                    "stable", "staging", "unstable",
                ]),
                version_not_found_unannotated("python3", "x86_64-linux"),
            ],
        )
        .await;

        assert_eq!(failures, vec![version_unavailable(
            "python3",
            "3.12",
            &["aarch64-darwin", "x86_64-linux"],
            &["aarch64-darwin", "x86_64-linux"],
        )]);
    }

    /// The catalog reports a missing version once per system; the manifest
    /// asks for every default system, so one failure for all of them names none.
    #[tokio::test]
    async fn version_unavailable_on_every_requested_system_is_one_failure() {
        let failures = resolution_failures(
            indoc! {r#"
                [install]
                go.pkg-path = "go"
                go.version = ">= 1.23"
            "#},
            REPLAY_DEFAULT_SYSTEMS
                .iter()
                .map(|system| version_not_found_unannotated("go", system))
                .collect(),
        )
        .await;
        let requested = REPLAY_DEFAULT_SYSTEMS
            .iter()
            .sorted()
            .copied()
            .collect::<Vec<_>>();

        assert_eq!(failures, vec![version_unavailable(
            "go", ">= 1.23", &requested, &requested,
        )]);
        assert_eq!(ResolutionFailures(failures).to_string(), indoc! {"

                No version compatible with '>= 1.23' found for 'go'.
                Run 'flox show go' to see the versions that exist."});
    }

    /// A system the package wasn't requested on can't fail, so a failure on
    /// all the systems requested for it is on every system, whatever the
    /// manifest requests for other packages.
    #[tokio::test]
    async fn version_unavailable_compares_with_the_systems_requested_for_the_package() {
        let failures = resolution_failures(
            indoc! {r#"
                [install]
                go.pkg-path = "go"
                go.version = ">= 1.23"
                go.systems = ["aarch64-linux", "x86_64-linux"]
            "#},
            vec![
                version_not_found_unannotated("go", "x86_64-linux"),
                version_not_found_unannotated("go", "aarch64-linux"),
                // The same system again, as when the catalog repeats itself
                version_not_found_unannotated("go", "aarch64-linux"),
            ],
        )
        .await;

        let systems = ["aarch64-linux", "x86_64-linux"];
        assert_eq!(failures, vec![version_unavailable(
            "go", ">= 1.23", &systems, &systems,
        )]);
        assert_eq!(ResolutionFailures(failures).to_string(), indoc! {"

                No version compatible with '>= 1.23' found for 'go'.
                Run 'flox show go' to see the versions that exist."});
    }

    /// Without a version constraint the failure still points at `flox show`.
    #[tokio::test]
    async fn version_unavailable_without_a_constraint_points_at_flox_show() {
        let failures = resolution_failures(
            indoc! {r#"
                [install]
                go.pkg-path = "go"

                [options]
                systems = ["aarch64-darwin", "x86_64-linux"]
            "#},
            vec![version_not_found_unannotated("go", "x86_64-linux")],
        )
        .await;

        assert_eq!(ResolutionFailures(failures).to_string(), indoc! {"

                No version of 'go' found on 'x86_64-linux'.
                Run 'flox show go' to see the versions that exist."});
    }

    /// Naming the systems is how the user tells a package that is missing
    /// everywhere from one missing on a platform they may not need.
    #[tokio::test]
    async fn version_unavailable_on_some_requested_systems_names_them() {
        let failures = resolution_failures(
            indoc! {r#"
                [install]
                go.pkg-path = "go"
                go.version = ">= 1.23"

                [options]
                systems = ["aarch64-darwin", "aarch64-linux", "x86_64-linux"]
            "#},
            vec![
                version_not_found_unannotated("go", "x86_64-linux"),
                version_not_found_unannotated("go", "aarch64-darwin"),
            ],
        )
        .await;

        assert_eq!(failures, vec![version_unavailable(
            "go",
            ">= 1.23",
            &["aarch64-darwin", "x86_64-linux"],
            &["aarch64-darwin", "aarch64-linux", "x86_64-linux"],
        )]);
        assert_eq!(ResolutionFailures(failures).to_string(), indoc! {"

                No version compatible with '>= 1.23' found for 'go' on 'aarch64-darwin', 'x86_64-linux'.
                Run 'flox show go' to see the versions that exist."});
    }

    /// A message that doesn't name a system is reported as the catalog sent
    /// it, not merged into the failure for a system that was named.
    #[tokio::test]
    async fn version_not_found_without_a_system_after_one_with_a_system_is_reported_as_sent() {
        let failures = resolution_failures(
            indoc! {r#"
                [install]
                go.pkg-path = "go"
                go.version = ">= 1.23"

                [options]
                systems = ["aarch64-darwin", "x86_64-linux"]
            "#},
            vec![
                version_not_found_unannotated("go", "x86_64-linux"),
                ResolutionMessage::VersionNotFound(MsgVersionNotFound {
                    level: MessageLevel::Error,
                    msg: "No version of 'go' found.".to_string(),
                    attr_path: "go".to_string(),
                    install_id: "go".to_string(),
                    system: String::new(),
                    stability_availability: None,
                }),
            ],
        )
        .await;

        assert_eq!(failures, vec![
            version_unavailable("go", ">= 1.23", &["x86_64-linux"], &[
                "aarch64-darwin",
                "x86_64-linux"
            ],),
            ResolutionFailure::FallbackMessage {
                msg: "No version of 'go' found.".to_string(),
            },
        ]);
        assert_eq!(ResolutionFailures(failures).to_string(), indoc! {"
                multiple resolution failures:
                - No version compatible with '>= 1.23' found for 'go' on 'x86_64-linux'.
                  Run 'flox show go' to see the versions that exist.
                - No version of 'go' found."});
    }

    /// The same two messages as above in the other order, which must give
    /// the same failures.
    #[tokio::test]
    async fn version_not_found_without_a_system_before_one_with_a_system_is_reported_as_sent() {
        let failures = resolution_failures(
            indoc! {r#"
                [install]
                go.pkg-path = "go"
                go.version = ">= 1.23"

                [options]
                systems = ["aarch64-darwin", "x86_64-linux"]
            "#},
            vec![
                ResolutionMessage::VersionNotFound(MsgVersionNotFound {
                    level: MessageLevel::Error,
                    msg: "No version of 'go' found.".to_string(),
                    attr_path: "go".to_string(),
                    install_id: "go".to_string(),
                    system: String::new(),
                    stability_availability: None,
                }),
                version_not_found_unannotated("go", "x86_64-linux"),
            ],
        )
        .await;

        assert_eq!(failures, vec![
            ResolutionFailure::FallbackMessage {
                msg: "No version of 'go' found.".to_string(),
            },
            version_unavailable("go", ">= 1.23", &["x86_64-linux"], &[
                "aarch64-darwin",
                "x86_64-linux"
            ],),
        ]);
        assert_eq!(ResolutionFailures(failures).to_string(), indoc! {"
                multiple resolution failures:
                - No version of 'go' found.
                - No version compatible with '>= 1.23' found for 'go' on 'x86_64-linux'.
                  Run 'flox show go' to see the versions that exist."});
    }

    /// Each package gets its own line, and a failure that isn't about a
    /// version keeps its own.
    #[tokio::test]
    async fn version_unavailable_is_one_line_per_package_among_other_failures() {
        let failures = resolution_failures(
            indoc! {r#"
                [install]
                go.pkg-path = "go"
                go.version = ">= 1.23"
                node.pkg-path = "nodejs"
                node.version = "99"

                [options]
                systems = ["aarch64-darwin", "x86_64-linux"]
            "#},
            vec![
                version_not_found_unannotated("go", "aarch64-darwin"),
                version_not_found_unannotated("node", "aarch64-darwin"),
                version_not_found_unannotated("go", "x86_64-linux"),
                version_not_found_unannotated("node", "x86_64-linux"),
                not_in_catalog("nope"),
            ],
        )
        .await;

        assert_eq!(ResolutionFailures(failures).to_string(), indoc! {"
                multiple resolution failures:
                - No version compatible with '>= 1.23' found for 'go'.
                  Run 'flox show go' to see the versions that exist.
                - No version compatible with '99' found for 'nodejs'.
                  Run 'flox show nodejs' to see the versions that exist.
                - could not find package 'nope'."});
    }

    /// A package with builds only at other stabilities is reported as such,
    /// not as missing from the catalog, which would send `flox install` off
    /// suggesting the same package again. A package with no build at any
    /// stability stays "not found".
    #[tokio::test]
    async fn package_unavailable_at_stability_is_not_reported_as_missing() {
        let failures = resolution_failures(
            indoc! {r#"
                [install]
                pnpm.pkg-path = "pnpm"
                nope.pkg-path = "nope"

                [options]
                stability = "lts"
            "#},
            vec![
                not_on_lts("pnpm", &["stable", "staging", "unstable"]),
                not_in_catalog("nope"),
            ],
        )
        .await;

        assert_eq!(failures, vec![
            ResolutionFailure::UnavailableAtStability(UnavailableAtStability {
                install_id: "pnpm".to_string(),
                pkg_path: "pnpm".to_string(),
                pkg_group: DEFAULT_GROUP_NAME.to_string(),
                version: None,
                stability: "lts".to_string(),
                setting: StabilitySetting::Options,
                in_include: false,
                strictest_available: "stable".to_string(),
                other_available: vec!["staging".to_string(), "unstable".to_string()],
            }),
            ResolutionFailure::PackageNotFound(MsgAttrPathNotFoundNotInCatalog {
                level: MessageLevel::Error,
                msg: "The package 'nope' is not found in the catalog.".to_string(),
                attr_path: "nope".to_string(),
                install_id: "nope".to_string(),
            }),
        ]);
    }

    fn unavailable_at_stability(
        pkg_group: &str,
        setting: StabilitySetting,
        in_include: bool,
    ) -> UnavailableAtStability {
        UnavailableAtStability {
            install_id: "python3".to_string(),
            pkg_path: "python3".to_string(),
            pkg_group: pkg_group.to_string(),
            version: Some(">=3.12".to_string()),
            stability: "lts".to_string(),
            setting,
            in_include,
            strictest_available: "stable".to_string(),
            other_available: vec!["unstable".to_string()],
        }
    }

    /// The guidance names the setting that decides the stability, the way
    /// the manifest writes it, so that the suggested edit is valid TOML and
    /// lands where the manifest sets the stability.
    #[test]
    fn unavailable_at_stability_guidance_names_the_setting() {
        let guidance = [
            (
                "pkg_group",
                unavailable_at_stability(
                    "legacy",
                    StabilitySetting::PkgGroup("legacy".to_string()),
                    false,
                )
                .to_string(),
            ),
            (
                "dotted_pkg_group",
                unavailable_at_stability(
                    "v1.2",
                    StabilitySetting::PkgGroup("v1.2".to_string()),
                    false,
                )
                .to_string(),
            ),
            (
                "options",
                unavailable_at_stability("toplevel", StabilitySetting::Options, false).to_string(),
            ),
            (
                "pkg_group_in_include",
                unavailable_at_stability(
                    "legacy",
                    StabilitySetting::PkgGroup("legacy".to_string()),
                    true,
                )
                .to_string(),
            ),
            (
                "options_in_include",
                unavailable_at_stability("toplevel", StabilitySetting::Options, true).to_string(),
            ),
        ];
        let expected = [
            (
                "pkg_group",
                indoc! {r#"
            Package 'python3@>=3.12' has no build at stability 'lts'.
            It has builds at: stable, unstable.
            Use 'flox edit' to set a stability that has it:

              [pkg-groups.legacy]
              stability = "stable"

            This applies to every package in pkg-group 'legacy'."#}
                .to_string(),
            ),
            (
                "dotted_pkg_group",
                indoc! {r#"
            Package 'python3@>=3.12' has no build at stability 'lts'.
            It has builds at: stable, unstable.
            Use 'flox edit' to set a stability that has it:

              [pkg-groups."v1.2"]
              stability = "stable"

            This applies to every package in pkg-group 'v1.2'."#}
                .to_string(),
            ),
            (
                "options",
                indoc! {r#"
            Package 'python3@>=3.12' has no build at stability 'lts'.
            It has builds at: stable, unstable.
            Use 'flox edit' to set a stability that has it:

              [options]
              stability = "stable"

            This applies to every pkg-group that doesn't set its own stability."#}
                .to_string(),
            ),
            (
                "pkg_group_in_include",
                indoc! {r#"
            Package 'python3@>=3.12' has no build at stability 'lts'.
            It has builds at: stable, unstable.
            An included environment sets 'pkg-groups.legacy.stability'.
            Change it in that environment, or override it with 'flox edit':

              [pkg-groups.legacy]
              stability = "stable"

            This applies to every package in pkg-group 'legacy'."#}
                .to_string(),
            ),
            (
                "options_in_include",
                indoc! {r#"
            Package 'python3@>=3.12' has no build at stability 'lts'.
            It has builds at: stable, unstable.
            An included environment sets 'options.stability'.
            Change it in that environment, or override it with 'flox edit':

              [options]
              stability = "stable"

            This applies to every pkg-group that doesn't set its own stability."#}
                .to_string(),
            ),
        ];

        assert_eq!(guidance, expected);
    }

    /// Inside a `- ` bullet, the guidance's blank lines and `[table]` block
    /// keep their indentation, so the whole block reads as one list item.
    #[test]
    fn unavailable_at_stability_renders_inside_multiple_failures_bullets() {
        let failures = ResolutionFailures(vec![
            ResolutionFailure::UnavailableAtStability(unavailable_at_stability(
                "legacy",
                StabilitySetting::PkgGroup("legacy".to_string()),
                false,
            )),
            ResolutionFailure::FallbackMessage {
                msg: "Something else failed.".to_string(),
            },
        ]);

        let expected = indoc! {r#"
            multiple resolution failures:
            - Package 'python3@>=3.12' has no build at stability 'lts'.
              It has builds at: stable, unstable.
              Use 'flox edit' to set a stability that has it:

                [pkg-groups.legacy]
                stability = "stable"

              This applies to every package in pkg-group 'legacy'.
            - Something else failed."#};

        assert_eq!(failures.to_string(), expected);
    }

    /// The suggested table must parse as a manifest, which a bare dotted
    /// group name wouldn't.
    #[test]
    fn unavailable_at_stability_suggested_edit_for_dotted_group_parses() {
        let failure = unavailable_at_stability(
            "v1.2",
            StabilitySetting::PkgGroup("v1.2".to_string()),
            false,
        );
        let guidance = failure.to_string();
        let snippet = guidance
            .lines()
            .filter(|line| line.starts_with("  "))
            .map(str::trim)
            .join("\n");

        let manifest = Manifest::parse_and_migrate(with_latest_schema(&snippet), None).unwrap();

        assert_eq!(
            manifest.as_latest_schema().group_stability_override("v1.2"),
            Some("stable")
        );
    }

    /// The setting is `options.stability` unless the package's group sets
    /// its own, and only the composer can tell whether an include set it.
    #[test]
    fn unavailable_at_stability_setting_follows_the_manifest() {
        let manifest = Manifest::parse_and_migrate(
            with_latest_schema(indoc! {r#"
                [install]
                pnpm.pkg-path = "pnpm"
                node.pkg-path = "nodejs"
                node.pkg-group = "js"

                [pkg-groups]
                js.stability = "lts"

                [options]
                stability = "lts"
            "#}),
            None,
        )
        .unwrap();
        let manifest = manifest.as_latest_schema();
        let availability = StabilityAvailability {
            stability: "lts".to_string(),
            available: vec!["stable".to_string()],
        };

        let settings = ["pnpm", "node"].map(|install_id| {
            UnavailableAtStability::new(install_id, install_id, &availability, manifest)
                .unwrap()
                .setting
        });
        assert_eq!(settings, [
            StabilitySetting::Options,
            StabilitySetting::PkgGroup("js".to_string()),
        ]);

        let included = |setting, composer: &ManifestLatest| {
            let failure = unavailable_at_stability("js", setting, false);
            let err = ResolveError::ResolutionFailed(ResolutionFailures(vec![
                ResolutionFailure::UnavailableAtStability(failure),
            ]));
            let ResolveError::ResolutionFailed(ResolutionFailures(failures)) =
                LockManifest::mark_included_stability(err, composer)
            else {
                unreachable!();
            };
            let ResolutionFailure::UnavailableAtStability(failure) = &failures[0] else {
                unreachable!();
            };
            failure.in_include
        };
        // The composer sets the same stability as the failure resolves at
        // for `js`, but not for `options`.
        let mut composer = ManifestLatest::default();
        composer
            .pkg_groups
            .inner_mut()
            .insert("js".to_string(), PkgGroup {
                stability: Some("lts".to_string()),
            });
        assert_eq!(
            [
                included(StabilitySetting::PkgGroup("js".to_string()), &composer),
                included(StabilitySetting::Options, &composer),
            ],
            [false, true]
        );
    }

    /// The group in the guidance is the one the descriptor sets, and
    /// `toplevel` when it sets none, with the package as its descriptor
    /// names it.
    #[tokio::test]
    async fn unavailable_at_stability_names_the_packages_pkg_group() {
        let failures = resolution_failures(
            indoc! {r#"
                [install]
                pnpm.pkg-path = "pnpm"
                node.pkg-path = "nodejs"
                node.pkg-group = "js"

                [options]
                stability = "lts"
            "#},
            vec![
                not_on_lts("pnpm", &["stable"]),
                not_on_lts("node", &["stable"]),
            ],
        )
        .await;

        let unavailable = |install_id: &str, pkg_path: &str, pkg_group: &str| {
            ResolutionFailure::UnavailableAtStability(UnavailableAtStability {
                install_id: install_id.to_string(),
                pkg_path: pkg_path.to_string(),
                pkg_group: pkg_group.to_string(),
                version: None,
                stability: "lts".to_string(),
                setting: StabilitySetting::Options,
                in_include: false,
                strictest_available: "stable".to_string(),
                other_available: vec![],
            })
        };
        assert_eq!(failures, vec![
            unavailable("pnpm", "pnpm", DEFAULT_GROUP_NAME),
            unavailable("node", "nodejs", "js"),
        ]);
    }

    /// The newest page lists neither curl on any system nor a build of hello
    /// that the resolved page has, so curl is what keeps hello where it is.
    #[test]
    fn held_back_group_has_package_without_build_on_every_system() {
        let hello = PackageResolutionInfo {
            catalog: None,
            attr_path: "hello".to_string(),
            pkg_path: "hello".to_string(),
            broken: Some(false),
            derivation: "/nix/store/0mvzg2dqivqc8ndvy2dxsh1zx9385ysn-hello-2.12.1.drv".to_string(),
            description: None,
            insecure: Some(false),
            install_id: "hello".to_string(),
            license: None,
            locked_url:
                "https://github.com/flox/nixpkgs?rev=04906337b6d53e8bb0eaf0470ae9f070a4d4eb55"
                    .to_string(),
            name: "hello-2.12.1".to_string(),
            outputs: PackageOutputs(vec![PackageOutput {
                name: "out".to_string(),
                store_path: "/nix/store/sd779x86bjaqxj2lzh2jsir4h0zjz6d1-hello-2.12.1".to_string(),
            }]),
            outputs_to_install: None,
            pname: "hello".to_string(),
            rev: "04906337b6d53e8bb0eaf0470ae9f070a4d4eb55".to_string(),
            rev_count: 1122823,
            rev_date: chrono::DateTime::parse_from_rfc3339("2026-11-17T04:43:17Z")
                .unwrap()
                .with_timezone(&chrono::offset::Utc),
            scrape_date: None,
            stabilities: None,
            unfree: Some(false),
            version: "2.12.1".to_string(),
            system: PackageSystem::X8664Linux,
            cache_uri: None,
            missing_builds: Some(false),
            build_coordinate: BuildCoordinate {
                src_rev_count: 1,
                catalog_inputs_index: 0,
                base_rev_count: 1,
            },
            source_is_base_catalog: true,
        };
        let curl = PackageResolutionInfo {
            attr_path: "curl".to_string(),
            pkg_path: "curl".to_string(),
            derivation: "/nix/store/g74fva8jrj7hc8q0m2x17g7gx8ljc6zy-curl-8.1.0.drv".to_string(),
            install_id: "curl".to_string(),
            name: "curl-8.1.0".to_string(),
            outputs: PackageOutputs(vec![PackageOutput {
                name: "out".to_string(),
                store_path: "/nix/store/645jbhmkv28xpcm2x17g7gx8ljc6zyfp-curl-8.1.0".to_string(),
            }]),
            pname: "curl".to_string(),
            version: "8.1.0".to_string(),
            ..hello.clone()
        };
        let group = ResolvedPackageGroup {
            name: DEFAULT_GROUP_NAME.to_string(),
            msgs: vec![],
            page: Some(CatalogPage {
                page: 1122823,
                complete: true,
                url: "".to_string(),
                msgs: vec![],
                packages: Some(vec![
                    hello.clone(),
                    PackageResolutionInfo {
                        system: PackageSystem::Aarch64Darwin,
                        ..hello.clone()
                    },
                    curl.clone(),
                    PackageResolutionInfo {
                        system: PackageSystem::Aarch64Darwin,
                        ..curl.clone()
                    },
                ]),
            }),
            candidate_pages: vec![CatalogPage {
                page: 1122900,
                complete: false,
                url: "".to_string(),
                msgs: vec![],
                packages: Some(vec![
                    PackageResolutionInfo {
                        derivation: "/nix/store/qp9skpdza7yi4ncbwzraab2x456l0mvz-hello-2.12.3.drv"
                            .to_string(),
                        version: "2.12.3".to_string(),
                        ..hello.clone()
                    },
                    PackageResolutionInfo {
                        derivation: "/nix/store/bwzraab2x456lqp9skpdza7yi4ncxsh1-hello-2.12.3.drv"
                            .to_string(),
                        version: "2.12.3".to_string(),
                        system: PackageSystem::Aarch64Darwin,
                        ..hello.clone()
                    },
                ]),
            }],
        };

        assert_eq!(
            HeldBackGroup::find(&group),
            Some(HeldBackGroup {
                group: "toplevel".to_string(),
                holding_back: BTreeMap::from([("curl".to_string(), HolderSystems {
                    without_build: BTreeSet::from([
                        "aarch64-darwin".to_string(),
                        "x86_64-linux".to_string()
                    ]),
                    with_build: BTreeSet::new(),
                })]),
                different_builds: BTreeMap::from([(
                    "hello".to_string(),
                    BTreeMap::from([
                        ("aarch64-darwin".to_string(), BuildChange {
                            version: "2.12.1".to_string(),
                            newest_version: "2.12.3".to_string(),
                        }),
                        ("x86_64-linux".to_string(), BuildChange {
                            version: "2.12.1".to_string(),
                            newest_version: "2.12.3".to_string(),
                        }),
                    ])
                )]),
            })
        );
    }

    /// A package the newest page lists on only some of its systems holds the
    /// group back on all of them, so its build there isn't reported as a
    /// different build.
    #[test]
    fn held_back_group_has_package_without_build_on_some_systems() {
        let hello = PackageResolutionInfo {
            catalog: None,
            attr_path: "hello".to_string(),
            pkg_path: "hello".to_string(),
            broken: Some(false),
            derivation: "/nix/store/0mvzg2dqivqc8ndvy2dxsh1zx9385ysn-hello-2.12.1.drv".to_string(),
            description: None,
            insecure: Some(false),
            install_id: "hello".to_string(),
            license: None,
            locked_url:
                "https://github.com/flox/nixpkgs?rev=04906337b6d53e8bb0eaf0470ae9f070a4d4eb55"
                    .to_string(),
            name: "hello-2.12.1".to_string(),
            outputs: PackageOutputs(vec![PackageOutput {
                name: "out".to_string(),
                store_path: "/nix/store/sd779x86bjaqxj2lzh2jsir4h0zjz6d1-hello-2.12.1".to_string(),
            }]),
            outputs_to_install: None,
            pname: "hello".to_string(),
            rev: "04906337b6d53e8bb0eaf0470ae9f070a4d4eb55".to_string(),
            rev_count: 1122823,
            rev_date: chrono::DateTime::parse_from_rfc3339("2026-11-17T04:43:17Z")
                .unwrap()
                .with_timezone(&chrono::offset::Utc),
            scrape_date: None,
            stabilities: None,
            unfree: Some(false),
            version: "2.12.1".to_string(),
            system: PackageSystem::X8664Linux,
            cache_uri: None,
            missing_builds: Some(false),
            build_coordinate: BuildCoordinate {
                src_rev_count: 1,
                catalog_inputs_index: 0,
                base_rev_count: 1,
            },
            source_is_base_catalog: true,
        };
        let curl = PackageResolutionInfo {
            attr_path: "curl".to_string(),
            pkg_path: "curl".to_string(),
            derivation: "/nix/store/g74fva8jrj7hc8q0m2x17g7gx8ljc6zy-curl-8.1.0.drv".to_string(),
            install_id: "curl".to_string(),
            name: "curl-8.1.0".to_string(),
            outputs: PackageOutputs(vec![PackageOutput {
                name: "out".to_string(),
                store_path: "/nix/store/645jbhmkv28xpcm2x17g7gx8ljc6zyfp-curl-8.1.0".to_string(),
            }]),
            pname: "curl".to_string(),
            version: "8.1.0".to_string(),
            ..hello.clone()
        };
        let group = ResolvedPackageGroup {
            name: "tools".to_string(),
            msgs: vec![],
            page: Some(CatalogPage {
                page: 1122823,
                complete: true,
                url: "".to_string(),
                msgs: vec![],
                packages: Some(vec![hello.clone(), curl.clone(), PackageResolutionInfo {
                    system: PackageSystem::Aarch64Darwin,
                    ..curl.clone()
                }]),
            }),
            candidate_pages: vec![CatalogPage {
                page: 1122900,
                complete: false,
                url: "".to_string(),
                msgs: vec![],
                packages: Some(vec![
                    PackageResolutionInfo {
                        derivation: "/nix/store/qp9skpdza7yi4ncbwzraab2x456l0mvz-hello-2.12.3.drv"
                            .to_string(),
                        version: "2.12.3".to_string(),
                        ..hello.clone()
                    },
                    PackageResolutionInfo {
                        derivation: "/nix/store/bwzraab2x456lqp9skpdza7yi4ncxsh1-curl-8.2.0.drv"
                            .to_string(),
                        version: "8.2.0".to_string(),
                        ..curl.clone()
                    },
                ]),
            }],
        };

        assert_eq!(
            HeldBackGroup::find(&group),
            Some(HeldBackGroup {
                group: "tools".to_string(),
                holding_back: BTreeMap::from([("curl".to_string(), HolderSystems {
                    without_build: BTreeSet::from(["aarch64-darwin".to_string()]),
                    with_build: BTreeSet::from(["x86_64-linux".to_string()]),
                })]),
                different_builds: BTreeMap::from([(
                    "hello".to_string(),
                    BTreeMap::from([("x86_64-linux".to_string(), BuildChange {
                        version: "2.12.1".to_string(),
                        newest_version: "2.12.3".to_string(),
                    })])
                )]),
            })
        );
    }

    /// The catalog sends the first page other than the resolved one, which is
    /// an older page when the group already resolved to the newest.
    #[test]
    fn held_back_group_is_none_when_candidate_page_is_older() {
        let hello = PackageResolutionInfo {
            catalog: None,
            attr_path: "hello".to_string(),
            pkg_path: "hello".to_string(),
            broken: Some(false),
            derivation: "/nix/store/0mvzg2dqivqc8ndvy2dxsh1zx9385ysn-hello-2.12.1.drv".to_string(),
            description: None,
            insecure: Some(false),
            install_id: "hello".to_string(),
            license: None,
            locked_url:
                "https://github.com/flox/nixpkgs?rev=04906337b6d53e8bb0eaf0470ae9f070a4d4eb55"
                    .to_string(),
            name: "hello-2.12.1".to_string(),
            outputs: PackageOutputs(vec![PackageOutput {
                name: "out".to_string(),
                store_path: "/nix/store/sd779x86bjaqxj2lzh2jsir4h0zjz6d1-hello-2.12.1".to_string(),
            }]),
            outputs_to_install: None,
            pname: "hello".to_string(),
            rev: "04906337b6d53e8bb0eaf0470ae9f070a4d4eb55".to_string(),
            rev_count: 1122823,
            rev_date: chrono::DateTime::parse_from_rfc3339("2026-11-17T04:43:17Z")
                .unwrap()
                .with_timezone(&chrono::offset::Utc),
            scrape_date: None,
            stabilities: None,
            unfree: Some(false),
            version: "2.12.1".to_string(),
            system: PackageSystem::X8664Linux,
            cache_uri: None,
            missing_builds: Some(false),
            build_coordinate: BuildCoordinate {
                src_rev_count: 1,
                catalog_inputs_index: 0,
                base_rev_count: 1,
            },
            source_is_base_catalog: true,
        };
        let curl = PackageResolutionInfo {
            attr_path: "curl".to_string(),
            pkg_path: "curl".to_string(),
            derivation: "/nix/store/g74fva8jrj7hc8q0m2x17g7gx8ljc6zy-curl-8.1.0.drv".to_string(),
            install_id: "curl".to_string(),
            name: "curl-8.1.0".to_string(),
            outputs: PackageOutputs(vec![PackageOutput {
                name: "out".to_string(),
                store_path: "/nix/store/645jbhmkv28xpcm2x17g7gx8ljc6zyfp-curl-8.1.0".to_string(),
            }]),
            pname: "curl".to_string(),
            version: "8.1.0".to_string(),
            ..hello.clone()
        };
        let group = ResolvedPackageGroup {
            name: DEFAULT_GROUP_NAME.to_string(),
            msgs: vec![],
            page: Some(CatalogPage {
                page: 1122823,
                complete: true,
                url: "".to_string(),
                msgs: vec![],
                packages: Some(vec![hello.clone(), curl.clone()]),
            }),
            candidate_pages: vec![CatalogPage {
                page: 1122700,
                complete: false,
                url: "".to_string(),
                msgs: vec![],
                packages: Some(vec![PackageResolutionInfo {
                    derivation: "/nix/store/qp9skpdza7yi4ncbwzraab2x456l0mvz-hello-2.12.0.drv"
                        .to_string(),
                    version: "2.12.0".to_string(),
                    ..hello.clone()
                }]),
            }],
        };

        assert_eq!(HeldBackGroup::find(&group), None);
    }

    /// Without a different build of another package on the newest page, a
    /// package it doesn't list isn't holding anything back.
    #[test]
    fn held_back_group_is_none_when_no_other_package_has_a_different_build() {
        let hello = PackageResolutionInfo {
            catalog: None,
            attr_path: "hello".to_string(),
            pkg_path: "hello".to_string(),
            broken: Some(false),
            derivation: "/nix/store/0mvzg2dqivqc8ndvy2dxsh1zx9385ysn-hello-2.12.1.drv".to_string(),
            description: None,
            insecure: Some(false),
            install_id: "hello".to_string(),
            license: None,
            locked_url:
                "https://github.com/flox/nixpkgs?rev=04906337b6d53e8bb0eaf0470ae9f070a4d4eb55"
                    .to_string(),
            name: "hello-2.12.1".to_string(),
            outputs: PackageOutputs(vec![PackageOutput {
                name: "out".to_string(),
                store_path: "/nix/store/sd779x86bjaqxj2lzh2jsir4h0zjz6d1-hello-2.12.1".to_string(),
            }]),
            outputs_to_install: None,
            pname: "hello".to_string(),
            rev: "04906337b6d53e8bb0eaf0470ae9f070a4d4eb55".to_string(),
            rev_count: 1122823,
            rev_date: chrono::DateTime::parse_from_rfc3339("2026-11-17T04:43:17Z")
                .unwrap()
                .with_timezone(&chrono::offset::Utc),
            scrape_date: None,
            stabilities: None,
            unfree: Some(false),
            version: "2.12.1".to_string(),
            system: PackageSystem::X8664Linux,
            cache_uri: None,
            missing_builds: Some(false),
            build_coordinate: BuildCoordinate {
                src_rev_count: 1,
                catalog_inputs_index: 0,
                base_rev_count: 1,
            },
            source_is_base_catalog: true,
        };
        let curl = PackageResolutionInfo {
            attr_path: "curl".to_string(),
            pkg_path: "curl".to_string(),
            derivation: "/nix/store/g74fva8jrj7hc8q0m2x17g7gx8ljc6zy-curl-8.1.0.drv".to_string(),
            install_id: "curl".to_string(),
            name: "curl-8.1.0".to_string(),
            outputs: PackageOutputs(vec![PackageOutput {
                name: "out".to_string(),
                store_path: "/nix/store/645jbhmkv28xpcm2x17g7gx8ljc6zyfp-curl-8.1.0".to_string(),
            }]),
            pname: "curl".to_string(),
            version: "8.1.0".to_string(),
            ..hello.clone()
        };
        let group = ResolvedPackageGroup {
            name: DEFAULT_GROUP_NAME.to_string(),
            msgs: vec![],
            page: Some(CatalogPage {
                page: 1122823,
                complete: true,
                url: "".to_string(),
                msgs: vec![],
                packages: Some(vec![hello.clone(), curl.clone()]),
            }),
            candidate_pages: vec![CatalogPage {
                page: 1122900,
                complete: false,
                url: "".to_string(),
                msgs: vec![],
                packages: Some(vec![hello.clone()]),
            }],
        };

        assert_eq!(HeldBackGroup::find(&group), None);
    }

    /// When the newest page lists every package, none of them holds the group
    /// back, however many have a different build there.
    #[test]
    fn held_back_group_is_none_when_newest_page_lists_every_package() {
        let hello = PackageResolutionInfo {
            catalog: None,
            attr_path: "hello".to_string(),
            pkg_path: "hello".to_string(),
            broken: Some(false),
            derivation: "/nix/store/0mvzg2dqivqc8ndvy2dxsh1zx9385ysn-hello-2.12.1.drv".to_string(),
            description: None,
            insecure: Some(false),
            install_id: "hello".to_string(),
            license: None,
            locked_url:
                "https://github.com/flox/nixpkgs?rev=04906337b6d53e8bb0eaf0470ae9f070a4d4eb55"
                    .to_string(),
            name: "hello-2.12.1".to_string(),
            outputs: PackageOutputs(vec![PackageOutput {
                name: "out".to_string(),
                store_path: "/nix/store/sd779x86bjaqxj2lzh2jsir4h0zjz6d1-hello-2.12.1".to_string(),
            }]),
            outputs_to_install: None,
            pname: "hello".to_string(),
            rev: "04906337b6d53e8bb0eaf0470ae9f070a4d4eb55".to_string(),
            rev_count: 1122823,
            rev_date: chrono::DateTime::parse_from_rfc3339("2026-11-17T04:43:17Z")
                .unwrap()
                .with_timezone(&chrono::offset::Utc),
            scrape_date: None,
            stabilities: None,
            unfree: Some(false),
            version: "2.12.1".to_string(),
            system: PackageSystem::X8664Linux,
            cache_uri: None,
            missing_builds: Some(false),
            build_coordinate: BuildCoordinate {
                src_rev_count: 1,
                catalog_inputs_index: 0,
                base_rev_count: 1,
            },
            source_is_base_catalog: true,
        };
        let curl = PackageResolutionInfo {
            attr_path: "curl".to_string(),
            pkg_path: "curl".to_string(),
            derivation: "/nix/store/g74fva8jrj7hc8q0m2x17g7gx8ljc6zy-curl-8.1.0.drv".to_string(),
            install_id: "curl".to_string(),
            name: "curl-8.1.0".to_string(),
            outputs: PackageOutputs(vec![PackageOutput {
                name: "out".to_string(),
                store_path: "/nix/store/645jbhmkv28xpcm2x17g7gx8ljc6zyfp-curl-8.1.0".to_string(),
            }]),
            pname: "curl".to_string(),
            version: "8.1.0".to_string(),
            ..hello.clone()
        };
        let group = ResolvedPackageGroup {
            name: DEFAULT_GROUP_NAME.to_string(),
            msgs: vec![],
            page: Some(CatalogPage {
                page: 1122823,
                complete: true,
                url: "".to_string(),
                msgs: vec![],
                packages: Some(vec![hello.clone(), curl.clone()]),
            }),
            candidate_pages: vec![CatalogPage {
                page: 1122900,
                complete: false,
                url: "".to_string(),
                msgs: vec![],
                packages: Some(vec![
                    PackageResolutionInfo {
                        derivation: "/nix/store/qp9skpdza7yi4ncbwzraab2x456l0mvz-hello-2.12.3.drv"
                            .to_string(),
                        version: "2.12.3".to_string(),
                        ..hello.clone()
                    },
                    PackageResolutionInfo {
                        derivation: "/nix/store/bwzraab2x456lqp9skpdza7yi4ncxsh1-curl-8.2.0.drv"
                            .to_string(),
                        version: "8.2.0".to_string(),
                        ..curl.clone()
                    },
                ]),
            }],
        };

        assert_eq!(HeldBackGroup::find(&group), None);
    }

    /// The catalog relaxes the missing-builds check when no page passes it, so
    /// a newest page can list hello without a build. Moving curl out of the
    /// group would then not make hello resolve to that page, because hello
    /// alone passes the check on an older page only.
    #[test]
    fn held_back_group_is_none_when_newest_page_lists_package_with_expected_build_missing() {
        let hello = PackageResolutionInfo {
            catalog: None,
            attr_path: "hello".to_string(),
            pkg_path: "hello".to_string(),
            broken: Some(false),
            derivation: "/nix/store/0mvzg2dqivqc8ndvy2dxsh1zx9385ysn-hello-2.12.1.drv".to_string(),
            description: None,
            insecure: Some(false),
            install_id: "hello".to_string(),
            license: None,
            locked_url:
                "https://github.com/flox/nixpkgs?rev=04906337b6d53e8bb0eaf0470ae9f070a4d4eb55"
                    .to_string(),
            name: "hello-2.12.1".to_string(),
            outputs: PackageOutputs(vec![PackageOutput {
                name: "out".to_string(),
                store_path: "/nix/store/sd779x86bjaqxj2lzh2jsir4h0zjz6d1-hello-2.12.1".to_string(),
            }]),
            outputs_to_install: None,
            pname: "hello".to_string(),
            rev: "04906337b6d53e8bb0eaf0470ae9f070a4d4eb55".to_string(),
            rev_count: 1122823,
            rev_date: chrono::DateTime::parse_from_rfc3339("2026-11-17T04:43:17Z")
                .unwrap()
                .with_timezone(&chrono::offset::Utc),
            scrape_date: None,
            stabilities: None,
            unfree: Some(false),
            version: "2.12.1".to_string(),
            system: PackageSystem::X8664Linux,
            cache_uri: None,
            missing_builds: Some(false),
            build_coordinate: BuildCoordinate {
                src_rev_count: 1,
                catalog_inputs_index: 0,
                base_rev_count: 1,
            },
            source_is_base_catalog: true,
        };
        let curl = PackageResolutionInfo {
            attr_path: "curl".to_string(),
            pkg_path: "curl".to_string(),
            derivation: "/nix/store/g74fva8jrj7hc8q0m2x17g7gx8ljc6zy-curl-8.1.0.drv".to_string(),
            install_id: "curl".to_string(),
            name: "curl-8.1.0".to_string(),
            outputs: PackageOutputs(vec![PackageOutput {
                name: "out".to_string(),
                store_path: "/nix/store/645jbhmkv28xpcm2x17g7gx8ljc6zyfp-curl-8.1.0".to_string(),
            }]),
            pname: "curl".to_string(),
            version: "8.1.0".to_string(),
            ..hello.clone()
        };
        let group = ResolvedPackageGroup {
            name: DEFAULT_GROUP_NAME.to_string(),
            msgs: vec![],
            page: Some(CatalogPage {
                page: 1122823,
                complete: true,
                url: "".to_string(),
                msgs: vec![],
                packages: Some(vec![hello.clone(), curl.clone()]),
            }),
            candidate_pages: vec![CatalogPage {
                page: 1122900,
                complete: false,
                url: "".to_string(),
                msgs: vec![],
                packages: Some(vec![PackageResolutionInfo {
                    derivation: "/nix/store/qp9skpdza7yi4ncbwzraab2x456l0mvz-hello-2.12.3.drv"
                        .to_string(),
                    version: "2.12.3".to_string(),
                    missing_builds: Some(true),
                    ..hello.clone()
                }]),
            }],
        };

        assert_eq!(HeldBackGroup::find(&group), None);
    }

    /// The catalog doesn't expect a build of a package that is unfree, so its
    /// missing-builds flag doesn't keep the newest page from being the one the
    /// group would resolve to.
    #[test]
    fn held_back_group_ignores_missing_builds_flag_of_unfree_package() {
        let hello = PackageResolutionInfo {
            catalog: None,
            attr_path: "hello".to_string(),
            pkg_path: "hello".to_string(),
            broken: Some(false),
            derivation: "/nix/store/0mvzg2dqivqc8ndvy2dxsh1zx9385ysn-hello-2.12.1.drv".to_string(),
            description: None,
            insecure: Some(false),
            install_id: "hello".to_string(),
            license: None,
            locked_url:
                "https://github.com/flox/nixpkgs?rev=04906337b6d53e8bb0eaf0470ae9f070a4d4eb55"
                    .to_string(),
            name: "hello-2.12.1".to_string(),
            outputs: PackageOutputs(vec![PackageOutput {
                name: "out".to_string(),
                store_path: "/nix/store/sd779x86bjaqxj2lzh2jsir4h0zjz6d1-hello-2.12.1".to_string(),
            }]),
            outputs_to_install: None,
            pname: "hello".to_string(),
            rev: "04906337b6d53e8bb0eaf0470ae9f070a4d4eb55".to_string(),
            rev_count: 1122823,
            rev_date: chrono::DateTime::parse_from_rfc3339("2026-11-17T04:43:17Z")
                .unwrap()
                .with_timezone(&chrono::offset::Utc),
            scrape_date: None,
            stabilities: None,
            unfree: Some(false),
            version: "2.12.1".to_string(),
            system: PackageSystem::X8664Linux,
            cache_uri: None,
            missing_builds: Some(false),
            build_coordinate: BuildCoordinate {
                src_rev_count: 1,
                catalog_inputs_index: 0,
                base_rev_count: 1,
            },
            source_is_base_catalog: true,
        };
        let curl = PackageResolutionInfo {
            attr_path: "curl".to_string(),
            pkg_path: "curl".to_string(),
            derivation: "/nix/store/g74fva8jrj7hc8q0m2x17g7gx8ljc6zy-curl-8.1.0.drv".to_string(),
            install_id: "curl".to_string(),
            name: "curl-8.1.0".to_string(),
            outputs: PackageOutputs(vec![PackageOutput {
                name: "out".to_string(),
                store_path: "/nix/store/645jbhmkv28xpcm2x17g7gx8ljc6zyfp-curl-8.1.0".to_string(),
            }]),
            pname: "curl".to_string(),
            version: "8.1.0".to_string(),
            ..hello.clone()
        };
        let group = ResolvedPackageGroup {
            name: DEFAULT_GROUP_NAME.to_string(),
            msgs: vec![],
            page: Some(CatalogPage {
                page: 1122823,
                complete: true,
                url: "".to_string(),
                msgs: vec![],
                packages: Some(vec![hello.clone(), curl.clone()]),
            }),
            candidate_pages: vec![CatalogPage {
                page: 1122900,
                complete: false,
                url: "".to_string(),
                msgs: vec![],
                packages: Some(vec![PackageResolutionInfo {
                    derivation: "/nix/store/qp9skpdza7yi4ncbwzraab2x456l0mvz-hello-2.12.3.drv"
                        .to_string(),
                    version: "2.12.3".to_string(),
                    missing_builds: Some(true),
                    unfree: Some(true),
                    ..hello.clone()
                }]),
            }],
        };

        assert_eq!(
            HeldBackGroup::find(&group),
            Some(HeldBackGroup {
                group: "toplevel".to_string(),
                holding_back: BTreeMap::from([("curl".to_string(), HolderSystems {
                    without_build: BTreeSet::from(["x86_64-linux".to_string()]),
                    with_build: BTreeSet::new(),
                })]),
                different_builds: BTreeMap::from([(
                    "hello".to_string(),
                    BTreeMap::from([("x86_64-linux".to_string(), BuildChange {
                        version: "2.12.1".to_string(),
                        newest_version: "2.12.3".to_string(),
                    })])
                )]),
            })
        );
    }

    /// The catalog doesn't expect a build of a package that is insecure, so its
    /// missing-builds flag doesn't keep the newest page from being the one the
    /// group would resolve to.
    #[test]
    fn held_back_group_ignores_missing_builds_flag_of_insecure_package() {
        let hello = PackageResolutionInfo {
            catalog: None,
            attr_path: "hello".to_string(),
            pkg_path: "hello".to_string(),
            broken: Some(false),
            derivation: "/nix/store/0mvzg2dqivqc8ndvy2dxsh1zx9385ysn-hello-2.12.1.drv".to_string(),
            description: None,
            insecure: Some(false),
            install_id: "hello".to_string(),
            license: None,
            locked_url:
                "https://github.com/flox/nixpkgs?rev=04906337b6d53e8bb0eaf0470ae9f070a4d4eb55"
                    .to_string(),
            name: "hello-2.12.1".to_string(),
            outputs: PackageOutputs(vec![PackageOutput {
                name: "out".to_string(),
                store_path: "/nix/store/sd779x86bjaqxj2lzh2jsir4h0zjz6d1-hello-2.12.1".to_string(),
            }]),
            outputs_to_install: None,
            pname: "hello".to_string(),
            rev: "04906337b6d53e8bb0eaf0470ae9f070a4d4eb55".to_string(),
            rev_count: 1122823,
            rev_date: chrono::DateTime::parse_from_rfc3339("2026-11-17T04:43:17Z")
                .unwrap()
                .with_timezone(&chrono::offset::Utc),
            scrape_date: None,
            stabilities: None,
            unfree: Some(false),
            version: "2.12.1".to_string(),
            system: PackageSystem::X8664Linux,
            cache_uri: None,
            missing_builds: Some(false),
            build_coordinate: BuildCoordinate {
                src_rev_count: 1,
                catalog_inputs_index: 0,
                base_rev_count: 1,
            },
            source_is_base_catalog: true,
        };
        let curl = PackageResolutionInfo {
            attr_path: "curl".to_string(),
            pkg_path: "curl".to_string(),
            derivation: "/nix/store/g74fva8jrj7hc8q0m2x17g7gx8ljc6zy-curl-8.1.0.drv".to_string(),
            install_id: "curl".to_string(),
            name: "curl-8.1.0".to_string(),
            outputs: PackageOutputs(vec![PackageOutput {
                name: "out".to_string(),
                store_path: "/nix/store/645jbhmkv28xpcm2x17g7gx8ljc6zyfp-curl-8.1.0".to_string(),
            }]),
            pname: "curl".to_string(),
            version: "8.1.0".to_string(),
            ..hello.clone()
        };
        let group = ResolvedPackageGroup {
            name: DEFAULT_GROUP_NAME.to_string(),
            msgs: vec![],
            page: Some(CatalogPage {
                page: 1122823,
                complete: true,
                url: "".to_string(),
                msgs: vec![],
                packages: Some(vec![hello.clone(), curl.clone()]),
            }),
            candidate_pages: vec![CatalogPage {
                page: 1122900,
                complete: false,
                url: "".to_string(),
                msgs: vec![],
                packages: Some(vec![PackageResolutionInfo {
                    derivation: "/nix/store/qp9skpdza7yi4ncbwzraab2x456l0mvz-hello-2.12.3.drv"
                        .to_string(),
                    version: "2.12.3".to_string(),
                    missing_builds: Some(true),
                    insecure: Some(true),
                    ..hello.clone()
                }]),
            }],
        };

        assert_eq!(
            HeldBackGroup::find(&group),
            Some(HeldBackGroup {
                group: "toplevel".to_string(),
                holding_back: BTreeMap::from([("curl".to_string(), HolderSystems {
                    without_build: BTreeSet::from(["x86_64-linux".to_string()]),
                    with_build: BTreeSet::new(),
                })]),
                different_builds: BTreeMap::from([(
                    "hello".to_string(),
                    BTreeMap::from([("x86_64-linux".to_string(), BuildChange {
                        version: "2.12.1".to_string(),
                        newest_version: "2.12.3".to_string(),
                    })])
                )]),
            })
        );
    }

    /// The catalog doesn't expect a build of a package that is broken, so its
    /// missing-builds flag doesn't keep the newest page from being the one the
    /// group would resolve to.
    #[test]
    fn held_back_group_ignores_missing_builds_flag_of_broken_package() {
        let hello = PackageResolutionInfo {
            catalog: None,
            attr_path: "hello".to_string(),
            pkg_path: "hello".to_string(),
            broken: Some(false),
            derivation: "/nix/store/0mvzg2dqivqc8ndvy2dxsh1zx9385ysn-hello-2.12.1.drv".to_string(),
            description: None,
            insecure: Some(false),
            install_id: "hello".to_string(),
            license: None,
            locked_url:
                "https://github.com/flox/nixpkgs?rev=04906337b6d53e8bb0eaf0470ae9f070a4d4eb55"
                    .to_string(),
            name: "hello-2.12.1".to_string(),
            outputs: PackageOutputs(vec![PackageOutput {
                name: "out".to_string(),
                store_path: "/nix/store/sd779x86bjaqxj2lzh2jsir4h0zjz6d1-hello-2.12.1".to_string(),
            }]),
            outputs_to_install: None,
            pname: "hello".to_string(),
            rev: "04906337b6d53e8bb0eaf0470ae9f070a4d4eb55".to_string(),
            rev_count: 1122823,
            rev_date: chrono::DateTime::parse_from_rfc3339("2026-11-17T04:43:17Z")
                .unwrap()
                .with_timezone(&chrono::offset::Utc),
            scrape_date: None,
            stabilities: None,
            unfree: Some(false),
            version: "2.12.1".to_string(),
            system: PackageSystem::X8664Linux,
            cache_uri: None,
            missing_builds: Some(false),
            build_coordinate: BuildCoordinate {
                src_rev_count: 1,
                catalog_inputs_index: 0,
                base_rev_count: 1,
            },
            source_is_base_catalog: true,
        };
        let curl = PackageResolutionInfo {
            attr_path: "curl".to_string(),
            pkg_path: "curl".to_string(),
            derivation: "/nix/store/g74fva8jrj7hc8q0m2x17g7gx8ljc6zy-curl-8.1.0.drv".to_string(),
            install_id: "curl".to_string(),
            name: "curl-8.1.0".to_string(),
            outputs: PackageOutputs(vec![PackageOutput {
                name: "out".to_string(),
                store_path: "/nix/store/645jbhmkv28xpcm2x17g7gx8ljc6zyfp-curl-8.1.0".to_string(),
            }]),
            pname: "curl".to_string(),
            version: "8.1.0".to_string(),
            ..hello.clone()
        };
        let group = ResolvedPackageGroup {
            name: DEFAULT_GROUP_NAME.to_string(),
            msgs: vec![],
            page: Some(CatalogPage {
                page: 1122823,
                complete: true,
                url: "".to_string(),
                msgs: vec![],
                packages: Some(vec![hello.clone(), curl.clone()]),
            }),
            candidate_pages: vec![CatalogPage {
                page: 1122900,
                complete: false,
                url: "".to_string(),
                msgs: vec![],
                packages: Some(vec![PackageResolutionInfo {
                    derivation: "/nix/store/qp9skpdza7yi4ncbwzraab2x456l0mvz-hello-2.12.3.drv"
                        .to_string(),
                    version: "2.12.3".to_string(),
                    missing_builds: Some(true),
                    broken: Some(true),
                    ..hello.clone()
                }]),
            }],
        };

        assert_eq!(
            HeldBackGroup::find(&group),
            Some(HeldBackGroup {
                group: "toplevel".to_string(),
                holding_back: BTreeMap::from([("curl".to_string(), HolderSystems {
                    without_build: BTreeSet::from(["x86_64-linux".to_string()]),
                    with_build: BTreeSet::new(),
                })]),
                different_builds: BTreeMap::from([(
                    "hello".to_string(),
                    BTreeMap::from([("x86_64-linux".to_string(), BuildChange {
                        version: "2.12.1".to_string(),
                        newest_version: "2.12.3".to_string(),
                    })])
                )]),
            })
        );
    }

    /// A group whose packages are all unlocked is resolved again, asking for
    /// one candidate page.
    #[tokio::test]
    async fn find_held_back_groups_asks_for_one_candidate_page() {
        let manifest = mk_test_manifest_from_contents(with_latest_schema(indoc! {r#"
            [install]
            hello.pkg-path = "hello"
            hello.pkg-group = "group"
            curl.pkg-path = "curl"
            curl.pkg-group = "group"

            [options]
            systems = ["aarch64-darwin", "aarch64-linux", "x86_64-linux"]
        "#}));
        let mut client = MockClient::new();
        reset_mocks(&mut client, vec![Response::Resolve(vec![])]);

        let found = LockManifest::find_held_back_groups(
            &resolution(manifest.as_latest_schema()),
            None,
            &client,
        )
        .await
        .unwrap();

        assert_eq!(found, vec![]);
        assert_eq!(*client.last_candidate_pages.lock().unwrap(), Some(1));
    }

    /// A group with a locked package is resolved around that package's
    /// derivation, so the catalog is not asked about it.
    #[tokio::test]
    async fn find_held_back_groups_sends_nothing_for_group_with_locked_package() {
        let manifest = mk_test_manifest_from_contents(with_latest_schema(indoc! {r#"
            [install]
            hello_install_id.pkg-path = "hello"
            hello_install_id.pkg-group = "group"
            curl.pkg-path = "curl"
            curl.pkg-group = "group"

            [options]
            systems = ["aarch64-darwin", "aarch64-linux", "x86_64-linux"]
        "#}));
        let client = MockClient::new();

        let found = LockManifest::find_held_back_groups(
            &resolution(manifest.as_latest_schema()),
            Some(&*TEST_LOCKED_MANIFEST),
            &client,
        )
        .await
        .unwrap();

        assert_eq!(found, vec![]);
        assert_eq!(*client.last_candidate_pages.lock().unwrap(), None);
    }

    /// A package alone in its group has nothing to hold it back, however many
    /// systems the manifest has, which gives the group a request per system.
    #[tokio::test]
    async fn find_held_back_groups_sends_nothing_for_single_package_on_several_systems() {
        let manifest = mk_test_manifest_from_contents(with_latest_schema(indoc! {r#"
            [install]
            curl.pkg-path = "curl"

            [options]
            systems = ["aarch64-darwin", "aarch64-linux", "x86_64-linux"]
        "#}));
        let client = MockClient::new();

        let found = LockManifest::find_held_back_groups(
            &resolution(manifest.as_latest_schema()),
            None,
            &client,
        )
        .await
        .unwrap();

        assert_eq!(found, vec![]);
        assert_eq!(*client.last_candidate_pages.lock().unwrap(), None);
    }

    /// `manifest` resolved for its `options.systems`, else the replay default.
    fn resolution(manifest: &ManifestLatest) -> ResolutionManifest {
        let systems = manifest.options.systems.clone().unwrap_or_else(|| {
            REPLAY_DEFAULT_SYSTEMS
                .iter()
                .map(|system| system.to_string())
                .collect()
        });
        ResolutionManifest::with_systems(manifest.clone(), systems)
    }

    /// A `Flox` whose catalog's default systems are `systems`.
    fn flox_with_default_systems(systems: &[&str]) -> (Flox, tempfile::TempDir) {
        let (mut flox, tempdir) = flox_instance();
        flox.default_systems_memo = OnceLock::from(
            systems
                .iter()
                .map(|system| system.to_string())
                .collect::<Vec<_>>(),
        );
        (flox, tempdir)
    }

    /// A `Flox` whose unreachable catalog must be asked for the default.
    fn flox_asking_unreachable_catalog() -> (Flox, tempfile::TempDir) {
        let (mut flox, tempdir) = flox_instance();
        flox.default_systems_memo = OnceLock::new();
        (flox, tempdir)
    }

    fn manifest_with_foo(extra: &str) -> Manifest<Migrated> {
        mk_test_manifest_from_contents(with_latest_schema(format!(
            "[install]\nfoo.pkg-path = \"foo\"\n{extra}"
        )))
    }

    #[tokio::test]
    async fn resolution_manifest_locks_for_a_public_style_default() {
        let (flox, _tempdir) = flox_with_default_systems(&REPLAY_DEFAULT_SYSTEMS);
        let manifest = manifest_with_foo("");

        let resolution = LockManifest::resolution_manifest(&flox, manifest.as_latest_schema())
            .await
            .unwrap();

        assert_eq!(resolution.systems(), REPLAY_DEFAULT_SYSTEMS);
    }

    #[tokio::test]
    async fn linux_only_default_refuses_a_darwin_package() {
        let (flox, _tempdir) = flox_with_default_systems(&["aarch64-linux", "x86_64-linux"]);
        let manifest = manifest_with_foo("foo.systems = [\"aarch64-darwin\"]\n");
        let resolution = LockManifest::resolution_manifest(&flox, manifest.as_latest_schema())
            .await
            .unwrap();

        assert_eq!(resolution.systems(), ["aarch64-linux", "x86_64-linux"]);
        let Err(ResolveError::SystemUnavailableInManifest {
            install_id,
            system,
            enabled_systems,
        }) = LockManifest::collect_resolution_package_groups(&resolution, None)
        else {
            panic!("expected SystemUnavailableInManifest");
        };
        assert_eq!(
            (install_id.as_str(), system.as_str(), enabled_systems),
            ("foo", "aarch64-darwin", vec![
                "aarch64-linux".to_string(),
                "x86_64-linux".to_string()
            ])
        );
    }

    #[tokio::test]
    async fn explicit_options_systems_override_the_default_without_asking() {
        let (flox, _tempdir) = flox_asking_unreachable_catalog();
        let manifest = manifest_with_foo("\n[options]\nsystems = [\"x86_64-linux\"]\n");

        let resolution = LockManifest::resolution_manifest(&flox, manifest.as_latest_schema())
            .await
            .unwrap();

        assert_eq!(resolution.systems(), ["x86_64-linux"]);
        assert!(flox.default_systems_memo.get().is_none());
    }

    #[tokio::test]
    async fn empty_environment_does_not_ask_for_the_default() {
        let (flox, _tempdir) = flox_asking_unreachable_catalog();

        let resolution = LockManifest::resolution_manifest(&flox, &ManifestLatest::default())
            .await
            .unwrap();

        assert_eq!(resolution.systems(), [] as [&str; 0]);
    }

    #[tokio::test]
    async fn locking_packages_fails_when_the_default_is_unavailable() {
        let (flox, _tempdir) = flox_asking_unreachable_catalog();
        let manifest = manifest_with_foo("");

        let err = LockManifest::resolution_manifest(&flox, manifest.as_latest_schema())
            .await
            .unwrap_err();

        assert!(matches!(err, ResolveError::DefaultSystems(_)), "{err:?}");
    }

    #[tokio::test]
    async fn lock_update_drops_systems_no_longer_in_the_default() {
        let (flox, _tempdir) = flox_with_default_systems(&["aarch64-linux", "x86_64-linux"]);
        let manifest = manifest_with_foo("");
        let (_, _, fake_locked) = fake_catalog_package_lock("foo", None);
        let packages = ["aarch64-darwin", "aarch64-linux", "x86_64-linux"]
            .map(|system| {
                LockedPackageCatalog {
                    install_id: "foo".to_string(),
                    system: system.to_string(),
                    ..fake_locked.clone()
                }
                .into()
            })
            .to_vec();
        let seed = Lockfile {
            version: Version::<1>,
            manifest: manifest.as_typed_only(),
            packages,
            compose: None,
        };

        let lockfile = LockManifest::lock_manifest(
            &flox,
            &manifest.as_migrated_typed_only(),
            Some(&seed),
            &IncludeFetcher {
                base_directory: None,
            },
        )
        .await
        .unwrap();

        let locked_systems = lockfile
            .packages
            .iter()
            .map(|package| package.system().to_string())
            .sorted()
            .collect::<Vec<_>>();
        assert_eq!(locked_systems, ["aarch64-linux", "x86_64-linux"]);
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

    #[tokio::test]
    async fn lock_update_keeps_systems_the_manifest_lists() {
        let (flox, _tempdir) = flox_with_default_systems(&["aarch64-linux", "x86_64-linux"]);
        let manifest = manifest_with_foo("\n[options]\nsystems = [\"aarch64-darwin\"]\n");
        let (_, _, fake_locked) = fake_catalog_package_lock("foo", None);
        let seed = Lockfile {
            version: Version::<1>,
            manifest: manifest.as_typed_only(),
            packages: vec![
                LockedPackageCatalog {
                    install_id: "foo".to_string(),
                    ..fake_locked
                }
                .into(),
            ],
            compose: None,
        };

        let lockfile = LockManifest::lock_manifest(
            &flox,
            &manifest.as_migrated_typed_only(),
            Some(&seed),
            &IncludeFetcher {
                base_directory: None,
            },
        )
        .await
        .unwrap();

        assert_eq!(lockfile.packages, seed.packages);
    }

    fn resolved_pkg_info(
        install_id: &str,
        pkg_path: &str,
        system: PackageSystem,
    ) -> PackageResolutionInfo {
        let timestamp = chrono::DateTime::parse_from_rfc3339("2021-08-31T00:00:00Z")
            .unwrap()
            .with_timezone(&chrono::offset::Utc);
        PackageResolutionInfo {
            catalog: None,
            attr_path: pkg_path.to_string(),
            pkg_path: pkg_path.to_string(),
            broken: Some(false),
            derivation: format!("derivation-{install_id}-{system}"),
            description: None,
            insecure: Some(false),
            install_id: install_id.to_string(),
            license: None,
            locked_url: "locked_url".to_string(),
            name: pkg_path.to_string(),
            outputs: PackageOutputs(vec![]),
            outputs_to_install: None,
            pname: pkg_path.to_string(),
            rev: "rev".to_string(),
            rev_count: 1,
            rev_date: timestamp,
            scrape_date: Some(timestamp),
            stabilities: None,
            unfree: Some(false),
            version: "1.0.0".to_string(),
            system,
            cache_uri: None,
            missing_builds: None,
            build_coordinate: BuildCoordinate {
                src_rev_count: 1,
                catalog_inputs_index: 0,
                base_rev_count: 1,
            },
            source_is_base_catalog: true,
        }
    }

    #[tokio::test]
    async fn resolve_manifest_preserves_catalog_order_across_partial_and_consecutive_locks() {
        let (alpha_iid, alpha_descriptor, _) = fake_catalog_package_lock("alpha", Some("group_a"));
        let mut alpha_catalog_desc = alpha_descriptor.unwrap_catalog_descriptor().unwrap();
        alpha_catalog_desc.systems = Some(vec![
            PackageSystem::X8664Linux.to_string(),
            PackageSystem::Aarch64Darwin.to_string(),
        ]);

        let (beta_iid, beta_descriptor, beta_locked) =
            fake_catalog_package_lock("beta", Some("group_b"));

        let mut manifest = ManifestLatest::default();
        manifest.options.systems = Some(vec![
            PackageSystem::X8664Linux.to_string(),
            PackageSystem::Aarch64Darwin.to_string(),
        ]);
        manifest
            .install
            .inner_mut()
            .insert(alpha_iid.clone(), alpha_catalog_desc.clone().into());
        manifest
            .install
            .inner_mut()
            .insert(beta_iid.clone(), beta_descriptor);

        // Seed only `group_b` (`beta`), leaving `group_a` (`alpha`) unlocked.
        let seed_lockfile = Lockfile {
            version: Version::<1>,
            manifest: manifest.as_typed_only(),
            packages: vec![beta_locked.clone().into()],
            compose: None,
        };

        // Return `alpha` systems out of sorted order from the mock catalog.
        let alpha_x86_linux = resolved_pkg_info(&alpha_iid, "alpha", PackageSystem::X8664Linux);
        let alpha_aarch64_darwin =
            resolved_pkg_info(&alpha_iid, "alpha", PackageSystem::Aarch64Darwin);
        let resolved_groups = vec![ResolvedPackageGroup {
            name: "group_a".to_string(),
            msgs: vec![],
            page: Some(CatalogPage {
                page: 1,
                complete: true,
                url: "url".to_string(),
                packages: Some(vec![alpha_x86_linux.clone(), alpha_aarch64_darwin.clone()]),
                msgs: vec![],
            }),
            candidate_pages: vec![],
        }];
        let mut client = MockClient::new();
        reset_mocks(&mut client, vec![Response::Resolve(resolved_groups)]);

        let expected: Vec<LockedPackage> = vec![
            LockedPackageCatalog::from_parts(alpha_aarch64_darwin, alpha_catalog_desc.clone())
                .into(),
            LockedPackageCatalog::from_parts(alpha_x86_linux, alpha_catalog_desc).into(),
            beta_locked.into(),
        ];

        let first_lock = LockManifest::resolve_manifest(
            &resolution(&manifest),
            Some(&seed_lockfile),
            &client,
            &InstallableLockerMock::new(),
        )
        .await
        .unwrap();
        assert_eq!(first_lock, expected);

        let relock_seed = Lockfile {
            version: Version::<1>,
            manifest: manifest.as_typed_only(),
            packages: first_lock.iter().rev().cloned().collect(),
            compose: None,
        };
        let second_lock = LockManifest::resolve_manifest(
            &resolution(&manifest),
            Some(&relock_seed),
            &MockClient::new(),
            &InstallableLockerMock::new(),
        )
        .await
        .unwrap();
        assert_eq!(second_lock, first_lock);
    }

    #[tokio::test]
    async fn resolve_manifest_preserves_flake_order_across_partial_and_consecutive_locks() {
        let (alpha_iid, alpha_descriptor, alpha_locked) = fake_flake_installable_lock("alpha");
        let (beta_iid, beta_descriptor, beta_locked) = fake_flake_installable_lock("beta");
        let (gamma_iid, gamma_descriptor, gamma_locked) = fake_store_path_lock("gamma");

        let mut manifest = ManifestLatest::default();
        manifest.options.systems = Some(vec![PackageSystem::Aarch64Darwin.to_string()]);
        manifest
            .install
            .inner_mut()
            .insert(alpha_iid, alpha_descriptor.into());
        manifest
            .install
            .inner_mut()
            .insert(beta_iid, beta_descriptor.into());
        manifest
            .install
            .inner_mut()
            .insert(gamma_iid, gamma_descriptor.into());

        // Seed only `beta`, leaving `alpha` unlocked.
        let seed_lockfile = Lockfile {
            version: Version::<1>,
            manifest: manifest.as_typed_only(),
            packages: vec![beta_locked.clone().into()],
            compose: None,
        };

        let locker_mock = InstallableLockerMock::new();
        locker_mock.push_lock_result(Ok(alpha_locked.locked_installable.clone()));

        let expected: Vec<LockedPackage> =
            vec![gamma_locked.into(), alpha_locked.into(), beta_locked.into()];

        let first_lock = LockManifest::resolve_manifest(
            &resolution(&manifest),
            Some(&seed_lockfile),
            &MockClient::new(),
            &locker_mock,
        )
        .await
        .unwrap();
        assert_eq!(first_lock, expected);

        let relock_seed = Lockfile {
            version: Version::<1>,
            manifest: manifest.as_typed_only(),
            packages: first_lock.iter().rev().cloned().collect(),
            compose: None,
        };
        let second_lock = LockManifest::resolve_manifest(
            &resolution(&manifest),
            Some(&relock_seed),
            &MockClient::new(),
            &InstallableLockerMock::new(),
        )
        .await
        .unwrap();
        assert_eq!(second_lock, first_lock);
    }

    #[test]
    fn order_locked_packages_keeps_duplicates_and_unmatched_deterministic() {
        let (_, _, mut alpha_dup_1) = fake_catalog_package_lock("alpha", None);
        alpha_dup_1.derivation = "drv-1".to_string();
        let (_, _, mut alpha_dup_2) = fake_catalog_package_lock("alpha", None);
        alpha_dup_2.derivation = "drv-2".to_string();
        let (_, _, beta) = fake_catalog_package_lock("beta", None);
        let (_, _, extra_z) = fake_catalog_package_lock("extra_z", None);
        let (_, _, extra_a) = fake_catalog_package_lock("extra_a", None);

        let alpha_dup_1: LockedPackage = alpha_dup_1.into();
        let alpha_dup_2: LockedPackage = alpha_dup_2.into();
        let beta: LockedPackage = beta.into();
        let extra_z: LockedPackage = extra_z.into();
        let extra_a: LockedPackage = extra_a.into();

        let expected_order = vec![
            (beta.install_id().to_string(), beta.system().clone()),
            (
                alpha_dup_1.install_id().to_string(),
                alpha_dup_1.system().clone(),
            ),
            (
                alpha_dup_1.install_id().to_string(),
                alpha_dup_1.system().clone(),
            ),
        ];

        let ordered = LockManifest::order_locked_packages(
            vec![
                extra_z.clone(),
                alpha_dup_1.clone(),
                beta.clone(),
                extra_a.clone(),
                alpha_dup_2.clone(),
            ],
            expected_order,
        );

        let expected = vec![beta, alpha_dup_1, alpha_dup_2, extra_a, extra_z];
        assert_eq!(ordered, expected);
    }
}
