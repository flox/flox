use std::collections::BTreeMap;

use catalog_api_v1::types as catalog_types;
use flox_core::data::{BuildCoordinate, System};
#[cfg(any(test, feature = "tests"))]
use flox_test_utils::proptest::chrono_strat;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_with::skip_serializing_none;

use crate::parsed::common::{DEFAULT_GROUP_NAME, DEFAULT_PRIORITY};
use crate::parsed::latest::PackageDescriptorCatalog;

#[skip_serializing_none]
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, JsonSchema)]
#[cfg_attr(any(test, feature = "tests"), derive(proptest_derive::Arbitrary))]
pub struct LockedPackageCatalog {
    // region: original fields from the service
    // These fields are copied from the generated struct.
    pub attr_path: String,
    pub broken: Option<bool>,
    pub derivation: String,
    pub description: Option<String>,
    pub install_id: String,
    pub license: Option<String>,
    pub locked_url: String,
    pub name: String,
    pub pname: String,
    pub rev: String,
    pub rev_count: i64,
    #[cfg_attr(any(test, feature = "tests"), proptest(strategy = "chrono_strat()"))]
    pub rev_date: chrono::DateTime<chrono::offset::Utc>,
    #[cfg_attr(any(test, feature = "tests"), proptest(strategy = "chrono_strat()"))]
    pub scrape_date: chrono::DateTime<chrono::offset::Utc>,
    pub stabilities: Option<Vec<String>>,
    pub unfree: Option<bool>,
    pub version: String,
    pub outputs_to_install: Option<Vec<String>>,
    // endregion

    // region: converted fields
    /// A map of output name to store path
    pub outputs: BTreeMap<String, String>,
    /// The build this package was locked to.
    /// Absent in locks written before the catalog reported it.
    pub build_coordinate: Option<BuildCoordinate>,
    /// Whether the build's source is the base catalog,
    /// which shortens the build's label to its base revision.
    pub source_is_base_catalog: Option<bool>,
    // endregion

    // region: added fields
    pub system: System, // FIXME: this is an enum in the generated code, can't derive Arbitrary there
    pub group: String,
    // This was previously a `usize`, but in Nix `priority` is a `NixInt`, which is explicitly
    // a `uint64_t` instead of a `size_t`. Using a `u64` here matches those semantics, though in
    // reality it's likely not an issue.
    pub priority: u64,
    // endregion
}

impl LockedPackageCatalog {
    /// Construct a [LockedPackageCatalog] from a [ManifestPackageDescriptor],
    /// the resolved [catalog::PackageResolutionInfo], and corresponding [System].
    ///
    /// There may be more validation/parsing we could do here in the future.
    pub fn from_parts(
        package: catalog_types::ResolvedPackageDescriptor,
        descriptor: PackageDescriptorCatalog,
    ) -> Self {
        // unpack package to avoid missing new fields
        let catalog_types::ResolvedPackageDescriptor {
            catalog: _,
            attr_path,
            broken,
            derivation,
            description,
            // TODO: we should add this to LockedPackageCatalog
            insecure: _,
            install_id,
            license,
            locked_url,
            name,
            outputs,
            outputs_to_install,
            pname,
            rev,
            rev_count,
            rev_date,
            scrape_date,
            stabilities,
            unfree,
            version,
            system,
            cache_uri: _,
            pkg_path: _,
            missing_builds: _,
            build_coordinate,
            source_is_base_catalog,
        } = package;

        let outputs = outputs
            .iter()
            .map(|output| (output.name.clone(), output.store_path.clone()))
            .collect::<BTreeMap<_, _>>();

        let build_coordinate = BuildCoordinate::new(
            build_coordinate.src_rev_count,
            build_coordinate.catalog_inputs_index,
            build_coordinate.base_rev_count,
        );

        let priority = descriptor.priority.unwrap_or(DEFAULT_PRIORITY);
        let group = descriptor
            .pkg_group
            .as_deref()
            .unwrap_or(DEFAULT_GROUP_NAME)
            .to_string();

        LockedPackageCatalog {
            attr_path,
            broken,
            derivation,
            description,
            install_id,
            license,
            locked_url,
            name,
            outputs,
            build_coordinate: Some(build_coordinate),
            source_is_base_catalog: Some(source_is_base_catalog),
            outputs_to_install,
            pname,
            rev,
            rev_count,
            rev_date,
            // This field is deprecated and should be removed in the future,
            // currently it should always be populated, but if it's not, we can
            // default since it's not relied upon for anything downstream.
            scrape_date: scrape_date.unwrap_or(chrono::Utc::now()),
            stabilities,
            unfree,
            version,
            system: system.to_string(),
            priority,
            group,
        }
    }
}

#[cfg(test)]
mod tests {
    use pretty_assertions::assert_eq;
    use proptest::prelude::*;
    use serde_json::json;

    use super::*;

    fn resolved_package() -> serde_json::Value {
        json!({
            "attr_path": "libfoo",
            "build_coordinate": {
                "src_rev_count": 42,
                "catalog_inputs_index": 2,
                "base_rev_count": 1078696,
            },
            "derivation": "/nix/store/h7tn-libfoo-2.4.0.drv",
            "install_id": "libfoo",
            "locked_url": "https://github.com/flox/nixpkgs?rev=abc123",
            "name": "libfoo-2.4.0",
            "outputs": [{ "name": "out", "store_path": "/nix/store/r4vm-libfoo-2.4.0" }],
            "pkg_path": "myorg/libfoo",
            "pname": "libfoo",
            "rev": "abc123",
            "rev_count": 42,
            "rev_date": "2026-11-18T14:02:11Z",
            "source_is_base_catalog": false,
            "system": "x86_64-linux",
            "version": "2.4.0",
        })
    }

    fn descriptor() -> PackageDescriptorCatalog {
        PackageDescriptorCatalog {
            pkg_path: "myorg/libfoo".to_string(),
            pkg_group: None,
            systems: None,
            version: None,
            priority: None,
            outputs: None,
        }
    }

    #[test]
    fn from_parts_records_the_build() {
        let package = serde_json::from_value(resolved_package()).unwrap();

        let locked = LockedPackageCatalog::from_parts(package, descriptor());

        assert_eq!(
            locked.build_coordinate,
            Some(BuildCoordinate::new(42, 2, 1078696))
        );
        assert_eq!(locked.source_is_base_catalog, Some(false));
    }

    /// Locks written before the catalog reported the build have neither key,
    /// and serializing such a lock doesn't add them.
    #[test]
    fn lock_without_build_parses_and_round_trips() {
        let package = serde_json::from_value(resolved_package()).unwrap();
        let mut lock_json =
            serde_json::to_value(LockedPackageCatalog::from_parts(package, descriptor())).unwrap();
        let entry = lock_json.as_object_mut().unwrap();
        entry.remove("build_coordinate");
        entry.remove("source_is_base_catalog");

        let locked: LockedPackageCatalog = serde_json::from_value(lock_json.clone()).unwrap();

        assert_eq!(locked.build_coordinate, None);
        assert_eq!(locked.source_is_base_catalog, None);
        assert_eq!(serde_json::to_value(&locked).unwrap(), lock_json);
    }

    proptest! {
        #[test]
        fn round_trips_through_json(locked: LockedPackageCatalog) {
            let json = serde_json::to_string(&locked).unwrap();
            prop_assert_eq!(serde_json::from_str::<LockedPackageCatalog>(&json).unwrap(), locked);
        }
    }
}
