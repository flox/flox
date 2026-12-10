use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::sync::LazyLock;

use flox_core::activate::mode::ActivateMode;
use flox_core::data::System;
use indoc::indoc;
use itertools::Itertools;
use reqwest::Url;
use toml_edit::{
    self,
    Array,
    DocumentMut,
    Formatted,
    InlineTable,
    Item,
    Key,
    Table,
    TableLike,
    Value,
};
use tracing::{debug, trace};

use crate::interfaces::CommonFields;
use crate::parsed::common::{self, KnownSchemaVersion, VersionKind};
use crate::parsed::latest::ManifestPackageDescriptor;
use crate::parsed::v1_10_0::SelectedOutputs;
use crate::parsed::{Inner, v1, v1_10_0};
use crate::util::is_custom_package;
use crate::{Manifest, ManifestError, Migrated, Parsed, Validated};

/// Represents the `[version]` number key in manifest.toml
pub const MANIFEST_VERSION_KEY: &str = "schema-version";
/// Represents the `[install]` table key in manifest.toml
pub const MANIFEST_INSTALL_KEY: &str = "install";
/// Represents the `[vars]` table key in manifest.toml
pub const MANIFEST_VARS_KEY: &str = "vars";
/// Represents the `[hook]` table key in manifest.toml
pub const MANIFEST_HOOK_KEY: &str = "hook";
/// Represents the `[profile]` table key in manifest.toml
pub const MANIFEST_PROFILE_KEY: &str = "profile";
/// Represents the `[services]` table key in manifest.toml
pub const MANIFEST_SERVICES_KEY: &str = "services";
/// Represents the `[options]` table key in manifest.toml
pub const MANIFEST_OPTIONS_KEY: &str = "options";
/// Represents the `systems = []` array key in manifest.toml
pub const MANIFEST_SYSTEMS_KEY: &str = "systems";
/// Represents the `[include]` table key in manifest.toml
pub const MANIFEST_INCLUDE_KEY: &str = "include";
/// Represents the `[build]` table key in manifest.toml
pub const MANIFEST_BUILD_KEY: &str = "build";
/// Represents the top-level `description` key in manifest.toml
pub const MANIFEST_DESCRIPTION_KEY: &str = "description";

/// The systems assumed when a manifest has no `options.systems`, sorted.
///
/// The set is the same on every host: an environment that doesn't set
/// `options.systems` doesn't support a host outside it, such as
/// `x86_64-darwin`, even when this CLI was built for that host.
pub static DEFAULT_SYSTEMS_STR: LazyLock<Vec<String>> = LazyLock::new(|| {
    vec![
        "aarch64-darwin".to_string(),
        "aarch64-linux".to_string(),
        "x86_64-linux".to_string(),
    ]
});

/// A system that manifests and lockfiles may still name, but that Flox no
/// longer locks for.
pub const RETIRED_SYSTEM: &str = "x86_64-darwin";

/// The `options.systems` that `flox init` wrote into every new manifest
/// before x86_64-darwin was retired, so a manifest with exactly these systems
/// didn't choose them.
const FORMER_DEFAULT_SYSTEMS: [&str; 4] = [
    "aarch64-darwin",
    "aarch64-linux",
    "x86_64-darwin",
    "x86_64-linux",
];

/// Whether `systems` are [FORMER_DEFAULT_SYSTEMS] in any order.
pub fn is_former_default_systems(systems: Option<&[String]>) -> bool {
    systems.is_some_and(|systems| {
        systems.iter().map(String::as_str).collect::<BTreeSet<_>>()
            == BTreeSet::from(FORMER_DEFAULT_SYSTEMS)
    })
}

impl Manifest<Validated> {
    /// Whether `options.systems` are the systems `flox init` used to write
    /// into every manifest; see [is_former_default_systems].
    pub fn has_former_default_systems(&self) -> bool {
        is_former_default_systems(self.inner.parsed.systems().map(Vec::as_slice))
    }

    /// Remove `options.systems`, keeping the comments above it.
    pub fn remove_systems(&self) -> Result<Self, ManifestError> {
        let mut manifest = self.clone();
        *manifest.inner.parsed.systems_mut() = None;
        manifest.update_systems()?;
        Ok(manifest)
    }
}

impl Manifest<Migrated> {
    /// Remove `options.systems`, keeping the comments above it.
    ///
    /// The manifest from before the migration loses it as well, since it
    /// becomes the composer manifest that a lockfile records.
    pub fn remove_systems(&self) -> Result<Self, ManifestError> {
        let mut manifest = self.clone();
        manifest.inner.migrated_parsed.options.systems = None;
        *manifest.inner.original_parsed.systems_mut() = None;
        manifest.update_systems()?;
        Ok(manifest)
    }
}

pub(crate) fn get_schema_version_kind(toml: &DocumentMut) -> Result<VersionKind, ManifestError> {
    if let Some(item) = toml.get("version") {
        if let Some(int) = item.as_integer() {
            Ok(VersionKind::Version(int as u8))
        } else {
            Err(ManifestError::Other(
                "'version' field must be an integer".into(),
            ))
        }
    } else if let Some(item) = toml.get("schema-version") {
        if let Some(s) = item.as_str() {
            Ok(VersionKind::SchemaVersion(s.to_string()))
        } else {
            Err(ManifestError::Other(
                "'schema-version' field must be a version string like \"X.Y.Z\"".into(),
            ))
        }
    } else {
        Err(ManifestError::MissingSchemaVersion)
    }
}

pub(crate) fn get_json_schema_version_kind(
    json: &serde_json::Value,
) -> Result<VersionKind, ManifestError> {
    if let Some(value) = json.get("version") {
        if let Some(int) = value.as_i64() {
            Ok(VersionKind::Version(int as u8))
        } else {
            Err(ManifestError::Other(
                "'version' field must be an integer".into(),
            ))
        }
    } else if let Some(item) = json.get("schema-version") {
        if let Some(s) = item.as_str() {
            Ok(VersionKind::SchemaVersion(s.to_string()))
        } else {
            Err(ManifestError::Other(
                "'schema-version' field must be a version string like \"X.Y.Z\"".into(),
            ))
        }
    } else {
        Err(ManifestError::MissingSchemaVersion)
    }
}

#[cfg(test)]
mod schema_version_tests {
    use super::*;

    fn parse_toml(s: impl AsRef<str>) -> DocumentMut {
        s.as_ref().parse::<DocumentMut>().unwrap()
    }

    #[test]
    fn missing_schema() {
        let toml = parse_toml("foo = 1");
        let err = get_schema_version_kind(&toml).err().unwrap();
        assert!(matches!(err, ManifestError::MissingSchemaVersion));
    }

    #[test]
    fn version_wrong_type() {
        let toml = parse_toml("version = true");
        let err = get_schema_version_kind(&toml).err().unwrap();
        assert!(matches!(err, ManifestError::Other(_)));
    }

    #[test]
    fn version() {
        let toml = parse_toml("version = 42");
        let VersionKind::Version(value) = get_schema_version_kind(&toml).unwrap() else {
            panic!()
        };
        assert_eq!(value, 42);
    }

    #[test]
    fn schema_version_wrong_type() {
        let toml = parse_toml("schema-version = 42");
        let err = get_schema_version_kind(&toml).err().unwrap();
        assert!(matches!(err, ManifestError::Other(_)));
    }

    #[test]
    fn schema_version() {
        let toml = parse_toml("schema-version = \"1.10.0\"");
        let VersionKind::SchemaVersion(value) = get_schema_version_kind(&toml).unwrap() else {
            panic!()
        };
        assert_eq!(value, "1.10.0".to_string());
    }
}

/// A profile script or list of packages to install when initializing an environment
#[derive(Clone, Debug, Default, Eq, Ord, PartialEq, PartialOrd)]
pub struct InitCustomization {
    pub hook_on_activate: Option<String>,
    pub profile_common: Option<String>,
    pub profile_bash: Option<String>,
    pub profile_fish: Option<String>,
    pub profile_tcsh: Option<String>,
    pub profile_zsh: Option<String>,
    pub packages: Option<Vec<CatalogPackage>>,
    pub activate_mode: Option<ActivateMode>,
}

#[derive(Debug, thiserror::Error)]
pub enum RawManifestError {
    #[error("couldn't parse descriptor '{}': {}", desc, msg)]
    MalformedStringDescriptor { msg: String, desc: String },
    #[error("invalid flake ref: {0}")]
    InvalidFlakeRef(String),
    #[error("only remote flake refs are supported: {0}")]
    LocalFlakeRef(String),
}

/// An error encountered while manipulating a manifest using toml_edit.
#[derive(Debug, thiserror::Error, PartialEq)]
pub enum TomlEditError {
    /// The provided string couldn't be parsed into a valid TOML document
    #[error("couldn't parse manifest contents: {0}")]
    ParseManifest(toml_edit::de::Error),
    #[error("couldn't parse manifest contents: {0}")]
    ParseToml(toml_edit::TomlError),
    /// The provided string was a valid TOML file, but it didn't have
    /// the format that we anticipated.
    #[error("'install' must be a table, but found {0} instead")]
    MalformedInstallTable(String),
    /// The `[install]` table was missing entirely
    #[error("'install' table not found")]
    MissingInstallTable,
    #[error("couldn't find package with install id '{0}' in the manifest")]
    PackageNotFound(String),
    #[error("'options' must be a table, but found {0} instead")]
    MalformedOptionsTable(String),
    #[error("'options' must be an array, but found {0} instead")]
    MalformedOptionsSystemsArray(String),
    #[error("'{0}' must be a table, but found {1} instead")]
    MalformedPkgGroupsTable(String, String),

    #[error("'{0}' is not a supported attribute in manifest version 1")]
    UnsupportedAttributeV1(String),
}

/// Any kind of package that can be installed via `flox install`.
#[derive(Debug, Clone, PartialEq)]
pub enum PackageToInstall {
    Catalog(CatalogPackage),
    Flake(FlakePackage),
    StorePath(StorePath),
}

impl PackageToInstall {
    pub fn id(&self) -> &str {
        match self {
            PackageToInstall::Catalog(pkg) => &pkg.id,
            PackageToInstall::Flake(pkg) => &pkg.id,
            PackageToInstall::StorePath(pkg) => &pkg.id,
        }
    }

    pub fn set_id(&mut self, id: impl AsRef<str>) {
        let id = String::from(id.as_ref());
        match self {
            PackageToInstall::Catalog(pkg) => pkg.id = id,
            PackageToInstall::Flake(pkg) => pkg.id = id,
            PackageToInstall::StorePath(pkg) => pkg.id = id,
        }
    }

    /// Parse a package descriptor from a string, inferring the type of package to install.
    /// If the string starts with a path like prefix, it's parsed as a store path,
    /// if it parses as a url, it's assumed to be a flake ref,
    /// otherwise it's parsed as a catalog package.
    ///
    /// The method takes a `system` argument, for which to expect store paths to be valid.
    /// Unlike flake refs, and catalog packages,
    /// store paths are typically only valid on the system they were built for.
    pub fn parse(system: &System, s: &str) -> Result<Self, RawManifestError> {
        // if the string starts with a path like prefix, parse it as a store path
        if ["../", "./", "/"]
            .iter()
            .any(|prefix| s.starts_with(prefix))
        {
            return Ok(PackageToInstall::StorePath(StorePath::parse(system, s)?));
        }

        // if the string parses as a url, assume it's a flake ref
        match Url::parse(s) {
            Ok(url) => Ok(PackageToInstall::Flake(url.try_into()?)),
            // if it's not a url, parse it as a catalog package
            _ => Ok(PackageToInstall::Catalog(s.parse()?)),
        }
    }

    pub fn systems(&self) -> Option<Vec<String>> {
        match self {
            PackageToInstall::Catalog(pkg) => pkg.systems.clone(),
            PackageToInstall::Flake(_) => None,
            PackageToInstall::StorePath(pkg) => Some(vec![pkg.system.clone()]),
        }
    }

    /// Return the requested outputs for this package, if any.
    /// Store path packages do not support outputs and always return `None`.
    pub fn outputs(&self) -> Option<&RawSelectedOutputs> {
        match self {
            PackageToInstall::Catalog(pkg) => pkg.outputs.as_ref(),
            PackageToInstall::Flake(pkg) => pkg.outputs.as_ref(),
            PackageToInstall::StorePath(_) => None,
        }
    }
}

/// Tries to infer an install id from the flake ref URL, or falls back to "flake".
fn infer_flake_install_id(url: &Url) -> Result<String, RawManifestError> {
    if let Some(fragment) = url.fragment() {
        let fragment = url_escape::decode(fragment).to_string();
        let attr_path = fragment
            // split off extended output spec
            .rsplit_once('^')
            .map(|(attr_path, _)| attr_path.to_string())
            .unwrap_or(fragment);
        if !attr_path.is_empty() {
            let install_id = install_id_from_attr_path(&attr_path, url.as_ref())?;
            return Ok(install_id);
        }
    }

    // Use `.path()`` because `github:` and co. are `cannot-be-a-base` urls
    // for which "path-segments" are undefined.
    // `Url::path_segments` will return `None` for such urls.
    if url.scheme() == "github" {
        // Using `.last()` isn't reliable for `github:` refs because you can have a `/<rev>`
        // after the repository name.
        url.path()
            .split('/')
            .nth(1)
            .map(|s| url_escape::decode(s).to_string())
            .ok_or(RawManifestError::InvalidFlakeRef(url.to_string()))
    } else {
        url.path()
            .split('/')
            .next_back()
            .map(|s| url_escape::decode(s).to_string())
            .ok_or(RawManifestError::InvalidFlakeRef(url.to_string()))
    }
}

/// Extracts `^output` specifications from a flake URL fragment.
///
/// Returns the URL with the `^output` stripped from its fragment,
/// along with the parsed outputs if present.
fn extract_flake_outputs(
    mut url: Url,
) -> Result<(Url, Option<RawSelectedOutputs>), RawManifestError> {
    let Some(fragment) = url.fragment() else {
        return Ok((url, None));
    };

    let fragment = url_escape::decode(fragment).to_string();
    let Some((attr_path, outputs_str)) = fragment.rsplit_once('^') else {
        return Ok((url, None));
    };

    if outputs_str.is_empty() {
        return Err(RawManifestError::MalformedStringDescriptor {
            msg: "expected output specification after '^'".to_string(),
            desc: url.to_string(),
        });
    }

    let outputs = RawSelectedOutputs::parse(outputs_str);

    if attr_path.is_empty() {
        url.set_fragment(None);
    } else {
        url.set_fragment(Some(attr_path));
    }

    Ok((url, Some(outputs)))
}

/// Extracts only the catalog packages from a list of packages to install.
pub fn catalog_packages_to_install(packages: &[PackageToInstall]) -> Vec<CatalogPackage> {
    packages
        .iter()
        .filter_map(|pkg| match pkg {
            PackageToInstall::Catalog(pkg) => Some((*pkg).clone()),
            _ => None,
        })
        .collect()
}

/// Represents the outputs to install for a package.
/// This is the raw representation used in parsing CLI arguments.
#[derive(Debug, Clone, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub enum RawSelectedOutputs {
    /// Install all outputs (specified as `^..`)
    All,
    /// Install specific outputs (specified as `^out,man,dev`)
    Specific(Vec<String>),
}

impl RawSelectedOutputs {
    /// Parse outputs from a string (e.g., "..", "out,man,dev")
    pub fn parse(s: &str) -> Self {
        if s == ".." {
            Self::All
        } else {
            Self::Specific(s.split(',').map(|s| s.trim().to_string()).collect())
        }
    }
}

impl std::fmt::Display for RawSelectedOutputs {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::All => write!(f, ".."),
            Self::Specific(names) => write!(f, "{}", names.join(",")),
        }
    }
}

impl From<RawSelectedOutputs> for SelectedOutputs {
    fn from(value: RawSelectedOutputs) -> Self {
        match value {
            RawSelectedOutputs::All => SelectedOutputs::all(),
            RawSelectedOutputs::Specific(items) => SelectedOutputs::Specific(items),
        }
    }
}

impl From<&RawSelectedOutputs> for SelectedOutputs {
    fn from(value: &RawSelectedOutputs) -> Self {
        match value {
            RawSelectedOutputs::All => SelectedOutputs::all(),
            RawSelectedOutputs::Specific(items) => SelectedOutputs::Specific(items.clone()),
        }
    }
}

impl From<SelectedOutputs> for RawSelectedOutputs {
    fn from(value: SelectedOutputs) -> Self {
        match value {
            SelectedOutputs::All(_) => RawSelectedOutputs::All,
            SelectedOutputs::Specific(items) => RawSelectedOutputs::Specific(items),
        }
    }
}

/// A package to install from the catalog.
///
/// Users may specify a different install ID than the package name,
/// especially when the package is nested. This struct is the common
/// denominator for packages with specified IDs and packages with
/// default IDs.
#[derive(Debug, Clone, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct CatalogPackage {
    pub id: String,
    pub pkg_path: String,
    pub version: Option<String>,
    /// Systems to resolve the package for.
    /// If `None`, the package is resolved for all systems.
    /// Currently this is not parsed from a shorthand descriptor,
    /// but callers of [Environment::install] can set it
    /// to avoid resolution errors.
    ///
    /// [Environment::install]: crate::models::environment::Environment::install
    pub systems: Option<Vec<System>>,
    /// Outputs to install for this package.
    /// If `None`, the default outputs are installed.
    /// This can be parsed from the shorthand descriptor using the `^` syntax.
    pub outputs: Option<RawSelectedOutputs>,
}

impl CatalogPackage {
    /// Returns true if the package is from a custom catalog.
    pub fn is_custom_catalog(&self) -> bool {
        is_custom_package(&self.pkg_path)
    }
}

impl FromStr for CatalogPackage {
    type Err = RawManifestError;

    /// Parse a shorthand descriptor into `install_id`, `attribute_path` and `version`.
    ///
    /// A shorthand descriptor consists of a package name and an optional version.
    /// The attribute path is a dot-separated path to a package in the catalog.
    /// The last component of the attribute path is the `install_id`.
    ///
    /// The descriptor is parsed as follows:
    /// ```text
    ///     descriptor ::= <attribute_path>[@<version>] | <attribute_path>[^<outputs>]
    ///
    ///     attribute_path ::= <install_id> | <attribute_path_rest>.<install_id>
    ///     attribute_path_rest ::= <identifier> | <attribute_path_rest>.<identifier>
    ///     install_id ::= <identifier> | @<identifier>
    ///
    ///     version ::= <string> # interpreted as semver or plain version by the resolver
    ///     outputs ::= ".." | <output_list> # interpreted as all outputs or specific outputs to install
    /// ```
    fn from_str(descriptor: &str) -> Result<Self, RawManifestError> {
        fn split_outputs(
            raw_str: &str,
        ) -> Result<(&str, Option<RawSelectedOutputs>), RawManifestError> {
            match raw_str.split_once('^') {
                Some((attr_path, outputs_str)) => {
                    if outputs_str.is_empty() {
                        return Err(RawManifestError::MalformedStringDescriptor {
                            msg: "expected output specification after '^'".to_string(),
                            desc: raw_str.to_string(),
                        });
                    }
                    let outputs = RawSelectedOutputs::parse(outputs_str);
                    Ok((attr_path, Some(outputs)))
                },
                None => Ok((raw_str, None)),
            }
        }
        fn split_version(haystack: &str) -> Result<(&str, Option<String>), RawManifestError> {
            let mut version_at = None;
            let mut start = 0;

            loop {
                trace!(descriptor = haystack, start, substring = &haystack[start..]);
                match haystack[start..].find('@') {
                    // Found "@" at the beginning of the descriptor,
                    // interpreted the "@" as part of the first attribute.
                    Some(next_version_at) if start + next_version_at == 0 => {
                        start += 1;
                        continue;
                    },
                    // Found ".@", interpreted the "@" as part of the attribute,
                    // as it would otherwise be unclear what is being versioned.
                    // An example of this is `nodePackages.@angular/cli`
                    Some(next_version_at)
                        if &haystack[start + next_version_at - 1..start + next_version_at]
                            == "." =>
                    {
                        start = start + next_version_at + 1;
                        continue;
                    },
                    // Found a version delimiting "@"
                    Some(next_version_at) => {
                        version_at = Some(start + next_version_at);
                        break;
                    },
                    // No version delimiting "@" found
                    None => break,
                }
            }

            let version = version_at.map(|at| &haystack[at + 1..]);
            let attr_path = &haystack[..version_at.unwrap_or(haystack.len())];
            let version = if let Some(version) = version {
                if version.is_empty() {
                    return Err(RawManifestError::MalformedStringDescriptor {
                        msg: indoc! {"
                        Expected version requirement after '@'.
                        Try adding quotes around the argument."}
                        .to_string(),
                        desc: haystack.to_string(),
                    });
                }
                Some(version.to_string())
            } else {
                None
            };
            Ok((attr_path, version))
        }

        let mut attr_path = descriptor;
        let mut outputs = None;
        let mut version = None;
        if attr_path.contains('@') {
            (attr_path, version) = split_version(descriptor)?;
        } else {
            (attr_path, outputs) = split_outputs(descriptor)?;
        }

        let install_id = install_id_from_attr_path(attr_path, descriptor)?;

        Ok(Self {
            id: install_id,
            pkg_path: attr_path.to_string(),
            version,
            systems: None,
            outputs,
        })
    }
}

#[derive(Debug, Clone, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct FlakePackage {
    pub id: String,
    pub url: Url,
    pub outputs: Option<RawSelectedOutputs>,
}

impl std::fmt::Display for FlakePackage {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match &self.outputs {
            Some(outputs) => write!(f, "{}^{}", self.url, outputs),
            None => write!(f, "{}", self.url),
        }
    }
}

impl TryFrom<Url> for FlakePackage {
    type Error = RawManifestError;

    fn try_from(url: Url) -> Result<Self, Self::Error> {
        let id = infer_flake_install_id(&url)?;
        let (clean_url, outputs) = extract_flake_outputs(url)?;
        Ok(FlakePackage {
            id,
            url: clean_url,
            outputs,
        })
    }
}

#[derive(Debug, Clone, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct StorePath {
    pub id: String,
    pub store_path: PathBuf,
    pub system: System,
}

impl StorePath {
    fn parse(system: &System, descriptor: &str) -> Result<Self, RawManifestError> {
        // Don't canonicalize the path if it's already a store path.
        // Canonicalizing a store path can potentially resolve it to a different path,
        // if the original path is a symlink to another store path.
        let path = if Path::new(descriptor).starts_with("/nix/store") {
            PathBuf::from(descriptor)
        } else {
            Path::new(descriptor).canonicalize().map_err(|e| {
                RawManifestError::MalformedStringDescriptor {
                    msg: format!("cannot resolve path: {}", e),
                    desc: descriptor.to_string(),
                }
            })?
        };

        // [sic] 4 components, because the root dir is counted as a component on its own
        let store_path: PathBuf = path.components().take(4).collect();
        let Ok(hash_and_name) = store_path.strip_prefix("/nix/store") else {
            return Err(RawManifestError::MalformedStringDescriptor {
                msg: "store path must be in the '/nix/store' directory".to_string(),
                desc: descriptor.to_string(),
            });
        };

        // The store path is expected to have the format `<hash>-<name>[-<version>]`
        // the version is not required, but canonically present in store paths derived from nixpkgs.
        //
        // The name is parsed according to the reference implementation in nix
        //
        // > The `name' part of a derivation name is everything up to
        // > but not including the first dash *not* followed by a letter.
        // > The `version' part is the rest (excluding the separating dash).
        // > E.g., `apache-httpd-2.0.48' is parsed to (`apache-httpd', '2.0.48').
        // >
        // > <https://github.com/NixOS/nix/blob/fa17927d9d75b6feec38a3fbc8b6e34e17c71b52/src/libstore/names.cc#L22-L38>
        let id = hash_and_name
            .to_string_lossy()
            .split('-')
            .skip(1)
            .take_while(|component| {
                component
                    .chars()
                    .next()
                    .map(|c| !c.is_ascii_digit())
                    .unwrap_or(true)
            })
            .join("-");

        if id.is_empty() {
            return Err(RawManifestError::MalformedStringDescriptor {
                msg: "store path must contain a package name".to_string(),
                desc: store_path.display().to_string(),
            });
        }

        Ok(Self {
            id,
            store_path,
            system: system.clone(),
        })
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum PackageModification {
    /// Remove the package entirely.
    Remove,
    /// Update the package's outputs to the given list.
    UpdateOutputs(SelectedOutputs),
    /// Install a new package to the manifest.
    Add(PackageToInstall),
}

/// A resolved package modification to apply.
#[derive(Debug, Clone, PartialEq)]
pub struct PackageToModify {
    pub install_id: String,
    pub modification: PackageModification,
}

/// Infers an install ID from the last component of a slash or dot separated
/// attribute path, so that we get a user-friendly name without any catalog or
/// package hierarchy.
/// Components within quotes are treated as a single component.
fn install_id_from_attr_path(
    attr_path: &str,
    descriptor: &str,
) -> Result<String, RawManifestError> {
    let mut install_id = None;
    let mut cur = String::new();

    let mut start_quote = None;

    for (n, c) in attr_path.chars().enumerate() {
        match c {
            '.' | '/' if start_quote.is_none() => {
                let _ = install_id.insert(std::mem::take(&mut cur));
            },
            '"' if start_quote.is_some() => {
                start_quote = None;
                cur.push('"');
            },
            '"' if start_quote.is_none() => {
                start_quote = Some(n);
                cur.push('"');
            },
            other => cur.push(other),
        }
    }

    if start_quote.is_some() {
        return Err(RawManifestError::MalformedStringDescriptor {
            msg: "unclosed quote".to_string(),
            desc: descriptor.to_string(),
        });
    }

    if !cur.is_empty() {
        let _ = install_id.insert(cur);
    }

    install_id.ok_or(RawManifestError::MalformedStringDescriptor {
        msg: "attribute path is empty".to_string(),
        desc: descriptor.to_string(),
    })
}

impl From<&CatalogPackage> for InlineTable {
    fn from(val: &CatalogPackage) -> Self {
        let mut table = InlineTable::new();
        table.insert(
            "pkg-path",
            Value::String(Formatted::new(val.pkg_path.clone())),
        );
        if let Some(ref version) = val.version {
            table.insert("version", Value::String(Formatted::new(version.clone())));
        }
        if let Some(ref systems) = val.systems {
            table.insert(
                "systems",
                Value::Array(
                    systems
                        .iter()
                        .map(|s| Value::String(Formatted::new(s.to_string())))
                        .collect(),
                ),
            );
        }
        if let Some(ref outputs) = val.outputs {
            match outputs {
                RawSelectedOutputs::All => {
                    table.insert("outputs", Value::String(Formatted::new("all".to_string())));
                },
                RawSelectedOutputs::Specific(output_names) => {
                    table.insert(
                        "outputs",
                        Value::Array(
                            output_names
                                .iter()
                                .map(|s| Value::String(Formatted::new(s.clone())))
                                .collect(),
                        ),
                    );
                },
            }
        }
        table
    }
}

pub trait ModifyPackages {
    /// Apply a list of packagemodifications (adds, removals, or output updates)
    fn modify_packages(
        &self,
        modifications: &[PackageToModify],
    ) -> Result<Manifest<Migrated>, ManifestError>;
}

impl Manifest<Migrated> {
    /// Add a package to the typed manifest
    /// The caller is responsible for calling
    /// `update_raw_packages_from_typed_manifest()` afterwards
    /// It's assumed that `pkg` does not yet exist in the manifest
    fn add_package(
        pkg: &PackageToInstall,
        pkg_map: &mut BTreeMap<String, ManifestPackageDescriptor>,
    ) {
        match pkg {
            PackageToInstall::Catalog(pkg_raw) => {
                let pkg_group = if pkg_raw.is_custom_catalog() {
                    Some(pkg.id().to_string())
                } else {
                    None
                };
                let catalog_descriptor = v1_10_0::PackageDescriptorCatalog {
                    pkg_path: pkg_raw.pkg_path.clone(),
                    pkg_group,
                    priority: None,
                    version: pkg_raw.version.clone(),
                    systems: pkg_raw.systems.clone(),
                    outputs: pkg_raw.outputs.clone().map(|outputs| outputs.into()),
                };
                let descriptor = v1_10_0::ManifestPackageDescriptor::Catalog(catalog_descriptor);
                pkg_map.insert(pkg.id().to_string(), descriptor);
                debug!(
                    "package newly installed: id={}, pkg-path={}",
                    pkg_raw.id, pkg_raw.pkg_path
                );
            },
            PackageToInstall::Flake(flake_raw) => {
                let flake_descriptor = v1_10_0::PackageDescriptorFlake {
                    flake: flake_raw.url.to_string(),
                    priority: None,
                    systems: pkg.systems(),
                    outputs: flake_raw.outputs.as_ref().map(|o| o.into()),
                };
                let descriptor = v1_10_0::ManifestPackageDescriptor::FlakeRef(flake_descriptor);
                pkg_map.insert(pkg.id().to_string(), descriptor);
                debug!(
                    "package newly installed: id={}, flakeref={}",
                    flake_raw.id,
                    flake_raw.url.to_string()
                );
            },
            PackageToInstall::StorePath(store_path_raw) => {
                let store_path_descriptor = common::PackageDescriptorStorePath {
                    store_path: store_path_raw.store_path.to_string_lossy().to_string(),
                    systems: None,
                    priority: None,
                };
                let descriptor =
                    v1_10_0::ManifestPackageDescriptor::StorePath(store_path_descriptor);
                pkg_map.insert(pkg.id().to_string(), descriptor);
                debug!(id=pkg.id(), store_path=%store_path_raw.store_path.display(),
                    "store path newly installed"
                );
            },
        }
    }
}

impl Manifest<Migrated> {
    /// Remove the settings of `groups`, e.g. once their last package is
    /// uninstalled, so that a pkg-group created later with the same name
    /// doesn't inherit them.
    pub fn remove_pkg_groups(
        &self,
        groups: &BTreeSet<String>,
    ) -> Result<Manifest<Migrated>, ManifestError> {
        let mut manifest = self.clone();
        let pkg_groups = manifest.inner.migrated_parsed.pkg_groups.inner_mut();
        for group in groups {
            pkg_groups.remove(group);
        }
        remove_raw_pkg_groups(&mut manifest.inner.migrated_raw, groups)?;
        Ok(manifest)
    }
}

impl ModifyPackages for Manifest<Migrated> {
    fn modify_packages(
        &self,
        modifications: &[PackageToModify],
    ) -> Result<Manifest<Migrated>, ManifestError> {
        debug!("attempting to modify packages in the manifest");
        let mut manifest = self.clone();
        let pkg_map = manifest.inner.migrated_parsed.install.inner_mut();
        for modification in modifications {
            match &modification.modification {
                PackageModification::Add(pkg) => Self::add_package(pkg, pkg_map),
                PackageModification::Remove => {
                    if !pkg_map.contains_key(&modification.install_id) {
                        return Err(ManifestError::PackageNotFound(
                            modification.install_id.clone(),
                        ));
                    }
                    pkg_map.remove(&modification.install_id);
                    debug!(id = modification.install_id, "package removed");
                },
                PackageModification::UpdateOutputs(outputs) => {
                    let descriptor =
                        pkg_map.get_mut(&modification.install_id).ok_or_else(|| {
                            ManifestError::PackageNotFound(modification.install_id.clone())
                        })?;
                    descriptor.set_outputs(Some(outputs.clone()));
                    debug!(
                        id = modification.install_id,
                        ?outputs,
                        "package outputs updated"
                    );
                },
            }
        }
        manifest.update_raw_packages_from_typed_manifest()?;
        Ok(manifest)
    }
}

pub trait SyncTypedToRaw {
    /// Updates the TOML manifest to match the contents of the typed manifest.
    fn update_toml(&mut self) -> Result<(), ManifestError> {
        self.update_schema_version();
        self.update_systems()?;
        self.update_raw_packages_from_typed_manifest()?;
        Ok(())
    }

    /// Updates `options.systems` in the TOML manifest to match that in the
    /// typed manifest.
    fn update_systems(&mut self) -> Result<(), ManifestError>;

    /// Sets the `schema-version` or `version` field in the TOML manifest to match that in
    /// the typed manifest.
    ///
    /// An existing `version` key is removed when setting `schema-version` and vice versa.
    fn update_schema_version(&mut self);

    /// Updates the TOML manifest to only contain the package descriptors contained in the
    /// typed manifest, and updates their contents to match as well.
    fn update_raw_packages_from_typed_manifest(&mut self) -> Result<(), ManifestError>;
}

impl SyncTypedToRaw for Manifest<Validated> {
    fn update_schema_version(&mut self) {
        update_schema_version(&mut self.inner.raw, self.inner.parsed.schema_version());
    }

    fn update_systems(&mut self) -> Result<(), ManifestError> {
        update_systems(&mut self.inner.raw, self.inner.parsed.systems())
            .map_err(ManifestError::TomlEdit)
    }

    fn update_raw_packages_from_typed_manifest(&mut self) -> Result<(), ManifestError> {
        update_raw_packages_from_typed_manifest(&mut self.inner.raw, &self.inner.parsed)
    }
}

impl SyncTypedToRaw for Manifest<Migrated> {
    fn update_schema_version(&mut self) {
        update_schema_version(&mut self.inner.migrated_raw, KnownSchemaVersion::latest());
    }

    fn update_systems(&mut self) -> Result<(), ManifestError> {
        update_systems(
            &mut self.inner.migrated_raw,
            self.inner.migrated_parsed.options.systems.as_ref(),
        )
        .map_err(ManifestError::TomlEdit)
    }

    fn update_raw_packages_from_typed_manifest(&mut self) -> Result<(), ManifestError> {
        update_raw_packages_from_typed_manifest(
            &mut self.inner.migrated_raw,
            &Parsed::from_latest(self.inner.migrated_parsed.clone()),
        )
    }
}

/// Sets the `schema-version` (or, for V1, `version`) key of a raw manifest to
/// `schema_version`, keeping the comments and whitespace attached to the key.
///
/// Comments directly above the first key of a manifest are how users document
/// an environment, so they must survive every write-back. There are two cases:
///
/// - The document already uses the right key: the value is assigned in place
///   and the existing `Key` is left untouched. Going through
///   [`Table::insert`] instead would replace the `Key` with a freshly
///   formatted one and silently drop the comment block above it.
/// - The document uses the other key (a `version = 1` manifest being migrated
///   to `schema-version`, or the reverse): the key is renamed and both the
///   key's decor (the comments above it) and the value's decor (a trailing
///   comment on the same line) are carried over to the new key.
///
/// A stray copy of the other key is removed in either case.
pub(crate) fn update_schema_version(raw: &mut DocumentMut, schema_version: KnownSchemaVersion) {
    let (old_key, new_key, mut new_value): (_, _, Value) = match schema_version {
        KnownSchemaVersion::V1 => (
            "schema-version",
            "version",
            Value::Integer(Formatted::new(1)),
        ),
        _ => (
            "version",
            "schema-version",
            toml_string(schema_version.to_string()),
        ),
    };

    if let Some(existing) = raw.get_mut(new_key) {
        // The key is already present: assign in place so that the `Key` and
        // its decor are preserved.
        if let Some(existing_value) = existing.as_value() {
            *new_value.decor_mut() = existing_value.decor().clone();
        }
        *existing = Item::Value(new_value);
        raw.remove(old_key);
        return;
    }

    // Rename `old_key` to `new_key`, rescuing the decor of both the key and
    // its value, and keeping the key where it was among the top-level values.
    // Removing and re-inserting a key appends it, so the top-level values that
    // followed it are re-appended behind it to restore their order.
    let following_values: Vec<String> = raw
        .iter()
        .skip_while(|(key, _)| *key != old_key)
        .skip(1)
        .filter(|(_, item)| item.is_value())
        .map(|(key, _)| key.to_string())
        .collect();
    let Some((old_key, old_item)) = raw.remove_entry(old_key) else {
        raw.insert(new_key, Item::Value(new_value));
        return;
    };
    if let Some(old_value) = old_item.as_value() {
        *new_value.decor_mut() = old_value.decor().clone();
    }
    let new_key = Key::new(new_key).with_leaf_decor(old_key.leaf_decor().clone());
    raw.insert_formatted(&new_key, Item::Value(new_value));
    for key in following_values {
        if let Some((key, item)) = raw.remove_entry(&key) {
            raw.insert_formatted(&key, item);
        }
    }
}

fn update_systems(
    raw: &mut DocumentMut,
    maybe_systems: Option<&Vec<String>>,
) -> Result<(), TomlEditError> {
    // You need to check whether you actually need to touch the systems first,
    // otherwise you'll unconditionally create the `[options]` table.
    if let Some(systems) = maybe_systems {
        let options_field = raw
            .entry("options")
            .or_insert_with(|| Item::Table(Table::new()));
        let options_field_type = options_field.type_name().into();
        let options_table = options_field.as_table_mut().ok_or_else(|| {
            debug!("creating new [options] table");
            TomlEditError::MalformedOptionsTable(options_field_type)
        })?;
        table_like_set_string_array(options_table, "systems", systems);
    } else {
        remove_raw_options_systems(raw)?;
    }
    Ok(())
}

/// Removes `options.systems` from a raw TOML manifest.
///
/// The comments above it stay where they were, as for
/// [`remove_raw_pkg_groups`], since they may be the user's own notes rather
/// than a description of the systems.
fn remove_raw_options_systems(raw: &mut DocumentMut) -> Result<(), TomlEditError> {
    let Some(options_item) = raw.get(MANIFEST_OPTIONS_KEY) else {
        return Ok(());
    };
    let options_item_type = options_item.type_name().to_string();
    let options_table = options_item
        .as_table_like()
        .ok_or(TomlEditError::MalformedOptionsTable(options_item_type))?;
    if !options_table.contains_key(MANIFEST_SYSTEMS_KEY) {
        return Ok(());
    }
    let options_header_position = options_item
        .as_table()
        .filter(|table| !table.is_implicit() && !table.is_dotted())
        .and_then(Table::position);
    let no_removed_keys = BTreeSet::new();
    let destination = match next_line_after(options_table, MANIFEST_SYSTEMS_KEY, &no_removed_keys) {
        Some(line) => CommentsDestination::Line(vec![MANIFEST_OPTIONS_KEY.to_string()], line),
        None if options_header_position.is_some() => {
            CommentsDestination::NextHeader(options_header_position)
        },
        None => match next_line_after(raw.as_table(), MANIFEST_OPTIONS_KEY, &no_removed_keys) {
            Some(line) => CommentsDestination::Line(vec![], line),
            None => CommentsDestination::NextHeader(None),
        },
    };
    let comments = line_prefix(options_table, MANIFEST_SYSTEMS_KEY)
        .and_then(|prefix| prefix.as_str().map(str::to_string))
        .filter(|comments| !comments.trim().is_empty());

    if let Some(options_table) = raw
        .get_mut(MANIFEST_OPTIONS_KEY)
        .and_then(Item::as_table_like_mut)
    {
        options_table.remove(MANIFEST_SYSTEMS_KEY);
    }
    if let Some(comments) = comments {
        move_comments(raw, &comments, destination);
    }
    Ok(())
}

/// Removes the settings of `groups` from a raw TOML manifest, and the
/// `pkg-groups` table once no group is left in it.
///
/// Comments above a removed table or line stay where they were: above the
/// next line of the same table, if there is one, or else above the next
/// table header, separated from it by a blank line so that they don't read
/// as a description of that table, or at the end of the document. Comments
/// inside a removed table are removed with it.
fn remove_raw_pkg_groups(
    raw: &mut DocumentMut,
    groups: &BTreeSet<String>,
) -> Result<(), TomlEditError> {
    let Some(groups_item) = raw.get("pkg-groups") else {
        return Ok(());
    };
    let groups_item_type = groups_item.type_name().to_string();
    let groups_table = groups_item.as_table_like().ok_or_else(|| {
        TomlEditError::MalformedPkgGroupsTable("pkg-groups".to_string(), groups_item_type)
    })?;
    // The position of an explicit `[pkg-groups]` header, which is where the
    // lines of the table are.
    let groups_header_position = groups_item
        .as_table()
        .filter(|table| !table.is_implicit() && !table.is_dotted())
        .and_then(Table::position);
    let removes_all_groups = groups_table.iter().all(|(group, _)| groups.contains(group));
    // A line after `pkg-groups` at the top of the document, for comments of
    // lines of `pkg-groups` in the dotted or inline form.
    let next_root_line = || next_line_after(raw.as_table(), "pkg-groups", &BTreeSet::new());

    // Comments to move, in document order.
    let mut orphaned_comments = Vec::new();
    if removes_all_groups {
        // The comments above the `[pkg-groups]` header, or above the line of
        // an inline `pkg-groups` table.
        let comments = match groups_header_position {
            Some(position) => groups_item
                .as_table()
                .and_then(|table| table.decor().prefix())
                .map(|prefix| {
                    (
                        position,
                        prefix.clone(),
                        CommentsDestination::NextHeader(Some(position)),
                    )
                }),
            None => raw
                .key("pkg-groups")
                .and_then(|key| key.leaf_decor().prefix())
                .map(|prefix| {
                    let destination = match next_root_line() {
                        Some(line) => CommentsDestination::Line(vec![], line),
                        None => CommentsDestination::NextHeader(None),
                    };
                    (-1, prefix.clone(), destination)
                }),
        };
        orphaned_comments.extend(comments);
    }
    for (group, item) in groups_table
        .iter()
        .filter(|(group, _)| groups.contains(*group))
    {
        // A `[pkg-groups.<NAME>]` header, rather than a line of the
        // `pkg-groups` table.
        let header = item.as_table().filter(|table| !table.is_dotted());
        let (anchor, comments, destination) = match header.and_then(Table::position) {
            Some(position) => {
                let Some(prefix) = header.and_then(|table| table.decor().prefix()) else {
                    continue;
                };
                (
                    position,
                    prefix.clone(),
                    CommentsDestination::NextHeader(Some(position)),
                )
            },
            None => {
                let destination = match next_line_after(groups_table, group, groups) {
                    Some(line) => CommentsDestination::Line(vec!["pkg-groups".to_string()], line),
                    None if groups_header_position.is_some() => {
                        CommentsDestination::NextHeader(groups_header_position)
                    },
                    None => match next_root_line() {
                        Some(line) => CommentsDestination::Line(vec![], line),
                        None => CommentsDestination::NextHeader(None),
                    },
                };
                let Some(prefix) = line_prefix(groups_table, group) else {
                    continue;
                };
                (groups_header_position.unwrap_or(-1), prefix, destination)
            },
        };
        orphaned_comments.push((anchor, comments, destination));
    }
    // Keep comments in document order, also when they move to the same
    // place. The sort is stable, so lines of the same table keep their order.
    orphaned_comments.sort_by_key(|(anchor, ..)| *anchor);
    let orphaned_comments = orphaned_comments
        .into_iter()
        .filter_map(|(_, comments, destination)| {
            let comments = comments.as_str()?.to_string();
            (!comments.trim().is_empty()).then_some((comments, destination))
        })
        .collect::<Vec<_>>();

    if removes_all_groups {
        raw.remove("pkg-groups");
    } else if let Some(groups_table) = raw.get_mut("pkg-groups").and_then(Item::as_table_like_mut) {
        for group in groups {
            groups_table.remove(group);
        }
    }

    // Each move puts comments before those already there, so moving them in
    // reverse document order keeps them in document order.
    for (comments, destination) in orphaned_comments.into_iter().rev() {
        move_comments(raw, &comments, destination);
    }
    Ok(())
}

/// Where [`remove_raw_pkg_groups`] and [`remove_raw_options_systems`] move the
/// comments above a removed table or line.
enum CommentsDestination {
    /// Above the line of the key in the table at the path.
    Line(Vec<String>, String),
    /// Above the first table header after the position, or after the start
    /// of the document for `None`, or at the end of the document if there is
    /// no such header.
    NextHeader(Option<isize>),
}

/// The next key after `key` in `table` that renders as a line of the table,
/// rather than as a table header of its own, skipping the keys in `removed`.
fn next_line_after(table: &dyn TableLike, key: &str, removed: &BTreeSet<String>) -> Option<String> {
    table
        .iter()
        .skip_while(|(other, _)| *other != key)
        .skip(1)
        .find(|(other, item)| {
            let is_line = match item {
                Item::Table(table) => table.is_dotted(),
                Item::Value(_) => true,
                Item::None | Item::ArrayOfTables(_) => false,
            };
            is_line && !removed.contains(*other)
        })
        .map(|(other, _)| other.to_string())
}

/// The comments and whitespace above the line of `key` in `table`.
///
/// For a dotted key, e.g. `legacy.stability = "lts"`, they belong to the
/// last key of the first line, `stability`. Unlike for a dotted key, the
/// keys inside an inline table are on the same line as the table's key.
fn line_prefix(table: &dyn TableLike, key: &str) -> Option<toml_edit::RawString> {
    let (table_key, item) = table.get_key_value(key)?;
    match item.as_table().filter(|table| table.is_dotted()) {
        Some(dotted) => {
            let (first_key, _) = dotted.iter().next()?;
            line_prefix(dotted, first_key)
        },
        None => table_key.leaf_decor().prefix().cloned(),
    }
}

/// Set the comments and whitespace above the line of `key` in `table`; see
/// [`line_prefix`].
fn set_line_prefix(table: &mut dyn TableLike, key: &str, prefix: String) {
    let first_dotted_key = table
        .get(key)
        .and_then(Item::as_table)
        .filter(|table| table.is_dotted())
        .and_then(|dotted| {
            dotted
                .iter()
                .next()
                .map(|(first_key, _)| first_key.to_string())
        });
    match first_dotted_key {
        Some(first_key) => {
            if let Some(dotted) = table.get_mut(key).and_then(Item::as_table_mut) {
                set_line_prefix(dotted, &first_key, prefix);
            }
        },
        None => {
            if let Some(mut table_key) = table.key_mut(key) {
                table_key.leaf_decor_mut().set_prefix(prefix);
            }
        },
    }
}

/// Put `comments` in front of the comments at `destination`, separated from
/// what follows by a blank line.
fn move_comments(raw: &mut DocumentMut, comments: &str, destination: CommentsDestination) {
    let comments = comments.trim_end();
    match destination {
        CommentsDestination::Line(table_path, key) => {
            let Some(table) = table_at_path_mut(raw, &table_path) else {
                return;
            };
            let existing = line_prefix(table, &key);
            let existing = existing
                .as_ref()
                .and_then(|prefix| prefix.as_str())
                .unwrap_or_default()
                .trim_start_matches(['\n', '\r']);
            let prefix = format!("{comments}\n\n{existing}");
            set_line_prefix(table, &key, prefix);
        },
        CommentsDestination::NextHeader(position) => {
            let next_table = table_header_positions(raw.as_table(), &[])
                .into_iter()
                .filter(|(table_position, _)| {
                    position.is_none_or(|position| *table_position > position)
                })
                .min_by_key(|(table_position, _)| *table_position)
                .and_then(|(_, path)| table_at_path_mut(raw, &path));
            match next_table {
                Some(next_table) => {
                    // The comments bring their own separation from the
                    // content above them.
                    let existing = next_table
                        .decor()
                        .prefix()
                        .and_then(|prefix| prefix.as_str())
                        .unwrap_or_default()
                        .trim_start_matches(['\n', '\r']);
                    let prefix = format!("{comments}\n\n{existing}");
                    next_table.decor_mut().set_prefix(prefix);
                },
                None => {
                    let existing = raw.trailing().as_str().unwrap_or_default();
                    let trailing = format!("{comments}\n{existing}");
                    raw.set_trailing(trailing);
                },
            }
        },
    }
}

/// The document positions and key paths of the tables nested in `table` that
/// render a header, and so carry the comments above it.
fn table_header_positions(table: &Table, path: &[String]) -> Vec<(isize, Vec<String>)> {
    table
        .iter()
        .filter_map(|(key, item)| Some((key, item.as_table()?)))
        .flat_map(|(key, child)| {
            let child_path = [path, &[key.to_string()]].concat();
            let own_header = child
                .position()
                .filter(|_| !child.is_implicit())
                .map(|position| (position, child_path.clone()));
            own_header
                .into_iter()
                .chain(table_header_positions(child, &child_path))
        })
        .collect()
}

/// The table at `path` in `raw`.
fn table_at_path_mut<'a>(raw: &'a mut DocumentMut, path: &[String]) -> Option<&'a mut Table> {
    let mut table = raw.as_table_mut();
    for key in path {
        table = table.get_mut(key)?.as_table_mut()?;
    }
    Some(table)
}

/// Brings all package descriptors in a raw TOML manifest into sync with the typed package descriptors
/// in a validated manifest.
fn update_raw_packages_from_typed_manifest(
    raw: &mut DocumentMut,
    parsed: &Parsed,
) -> Result<(), ManifestError> {
    let typed_pkgs = match parsed {
        Parsed::V1(manifest) => manifest
            .install
            .inner()
            .keys()
            .cloned()
            .collect::<HashSet<String>>(),
        Parsed::V1_10_0(manifest) => manifest
            .install
            .inner()
            .keys()
            .cloned()
            .collect::<HashSet<String>>(),
        Parsed::V1_11_0(manifest) => manifest
            .install
            .inner()
            .keys()
            .cloned()
            .collect::<HashSet<String>>(),
        Parsed::V1_12_0(manifest) => manifest
            .install
            .inner()
            .keys()
            .cloned()
            .collect::<HashSet<String>>(),
        Parsed::V1_13_0(manifest) => manifest
            .install
            .inner()
            .keys()
            .cloned()
            .collect::<HashSet<String>>(),
        Parsed::V1_14_0(manifest) => manifest
            .install
            .inner()
            .keys()
            .cloned()
            .collect::<HashSet<String>>(),
        Parsed::V1_15_0(manifest) => manifest
            .install
            .inner()
            .keys()
            .cloned()
            .collect::<HashSet<String>>(),
        Parsed::V1_16_0(manifest) => manifest
            .install
            .inner()
            .keys()
            .cloned()
            .collect::<HashSet<String>>(),
        Parsed::V1_17_0(manifest) => manifest
            .install
            .inner()
            .keys()
            .cloned()
            .collect::<HashSet<String>>(),
        Parsed::V1_18_0(manifest) => manifest
            .install
            .inner()
            .keys()
            .cloned()
            .collect::<HashSet<String>>(),
        Parsed::V1_19_0(manifest) => manifest
            .install
            .inner()
            .keys()
            .cloned()
            .collect::<HashSet<String>>(),
    };

    // Don't create an [install] table if there are no packages in either
    // the raw TOML or the typed manifest.
    let has_raw_install = raw.get("install").is_some();
    if !has_raw_install && typed_pkgs.is_empty() {
        return Ok(());
    }

    let install_table = get_install_table_mut(raw)?;
    let raw_pkgs = install_table
        .iter()
        .map(|(key, _value)| key.to_string())
        .collect::<HashSet<String>>();
    let to_remove = raw_pkgs
        .difference(&typed_pkgs)
        .cloned()
        .collect::<HashSet<_>>();
    let to_add = typed_pkgs
        .difference(&raw_pkgs)
        .cloned()
        .collect::<HashSet<_>>();
    let added_or_removed = to_add.union(&to_remove).cloned().collect::<HashSet<_>>();
    let to_update = typed_pkgs
        .difference(&added_or_removed)
        .cloned()
        .collect::<HashSet<_>>();
    let should_be_original_pkgs = to_remove.union(&to_update).cloned().collect::<HashSet<_>>();
    debug_assert_eq!(should_be_original_pkgs, raw_pkgs);

    for pkg in to_remove {
        debug!(%pkg, "removing package");
        table_like_remove_preserving_decor(install_table, &pkg);
    }
    for pkg in to_add.iter() {
        debug!(%pkg, "adding package");
        let mut inner_descriptor = InlineTable::new();
        inner_descriptor.set_dotted(true);
        let mut descriptor = Item::Value(Value::InlineTable(inner_descriptor));
        update_descriptor(
            descriptor
                .as_table_like_mut()
                .expect("toml inline table should be table-like"),
            pkg.as_str(),
            parsed,
        )?;
        install_table.insert(pkg, descriptor);
    }
    for pkg in to_update {
        debug!(%pkg, "updating package");
        let raw_descriptor = install_table
            .get_mut(&pkg)
            .ok_or(ManifestError::PackageNotFound(pkg.clone()))?
            .as_table_like_mut()
            .ok_or(ManifestError::Other(format!(
                "package descriptor '{}' was not a TOML table",
                pkg
            )))?;
        update_descriptor(raw_descriptor, pkg.as_str(), parsed)?;
    }

    Ok(())
}

/// Brings a raw TOML package descriptor into sync with the corresponding typed package descriptor.
fn update_descriptor(
    raw: &mut dyn toml_edit::TableLike,
    install_id: &str,
    parsed: &Parsed,
) -> Result<(), ManifestError> {
    match parsed {
        Parsed::V1(manifest) => {
            let typed = manifest
                .install
                .inner()
                .get(install_id)
                .ok_or(ManifestError::PackageNotFound(install_id.to_string()))?;
            use crate::parsed::v1::ManifestPackageDescriptor::*;
            match typed {
                Catalog(d) => update_v1_catalog_descriptor(raw, d),
                FlakeRef(d) => update_v1_flake_descriptor(raw, d),
                StorePath(d) => update_store_path_descriptor(raw, d),
            }
        },
        Parsed::V1_10_0(manifest) => {
            let typed = manifest
                .install
                .inner()
                .get(install_id)
                .ok_or(TomlEditError::PackageNotFound(install_id.to_string()))?;
            use crate::parsed::v1_10_0::ManifestPackageDescriptor::*;
            match typed {
                Catalog(d) => update_v1_10_0_catalog_descriptor(raw, d),
                FlakeRef(d) => update_v1_10_0_flake_descriptor(raw, d),
                StorePath(d) => update_store_path_descriptor(raw, d),
            }
        },
        Parsed::V1_11_0(manifest) => {
            let typed = manifest
                .install
                .inner()
                .get(install_id)
                .ok_or(TomlEditError::PackageNotFound(install_id.to_string()))?;
            use crate::parsed::v1_10_0::ManifestPackageDescriptor::*;
            match typed {
                Catalog(d) => update_v1_10_0_catalog_descriptor(raw, d),
                FlakeRef(d) => update_v1_10_0_flake_descriptor(raw, d),
                StorePath(d) => update_store_path_descriptor(raw, d),
            }
        },
        Parsed::V1_12_0(manifest) => {
            let typed = manifest
                .install
                .inner()
                .get(install_id)
                .ok_or(TomlEditError::PackageNotFound(install_id.to_string()))?;
            use crate::parsed::v1_10_0::ManifestPackageDescriptor::*;
            match typed {
                Catalog(d) => update_v1_10_0_catalog_descriptor(raw, d),
                FlakeRef(d) => update_v1_10_0_flake_descriptor(raw, d),
                StorePath(d) => update_store_path_descriptor(raw, d),
            }
        },
        Parsed::V1_13_0(manifest) => {
            let typed = manifest
                .install
                .inner()
                .get(install_id)
                .ok_or(TomlEditError::PackageNotFound(install_id.to_string()))?;
            use crate::parsed::v1_10_0::ManifestPackageDescriptor::*;
            match typed {
                Catalog(d) => update_v1_10_0_catalog_descriptor(raw, d),
                FlakeRef(d) => update_v1_10_0_flake_descriptor(raw, d),
                StorePath(d) => update_store_path_descriptor(raw, d),
            }
        },
        Parsed::V1_14_0(manifest) => {
            let typed = manifest
                .install
                .inner()
                .get(install_id)
                .ok_or(TomlEditError::PackageNotFound(install_id.to_string()))?;
            use crate::parsed::v1_10_0::ManifestPackageDescriptor::*;
            match typed {
                Catalog(d) => update_v1_10_0_catalog_descriptor(raw, d),
                FlakeRef(d) => update_v1_10_0_flake_descriptor(raw, d),
                StorePath(d) => update_store_path_descriptor(raw, d),
            }
        },
        Parsed::V1_15_0(manifest) => {
            let typed = manifest
                .install
                .inner()
                .get(install_id)
                .ok_or(TomlEditError::PackageNotFound(install_id.to_string()))?;
            use crate::parsed::v1_10_0::ManifestPackageDescriptor::*;
            match typed {
                Catalog(d) => update_v1_10_0_catalog_descriptor(raw, d),
                FlakeRef(d) => update_v1_10_0_flake_descriptor(raw, d),
                StorePath(d) => update_store_path_descriptor(raw, d),
            }
        },
        Parsed::V1_16_0(manifest) => {
            let typed = manifest
                .install
                .inner()
                .get(install_id)
                .ok_or(TomlEditError::PackageNotFound(install_id.to_string()))?;
            use crate::parsed::v1_10_0::ManifestPackageDescriptor::*;
            match typed {
                Catalog(d) => update_v1_10_0_catalog_descriptor(raw, d),
                FlakeRef(d) => update_v1_10_0_flake_descriptor(raw, d),
                StorePath(d) => update_store_path_descriptor(raw, d),
            }
        },
        Parsed::V1_17_0(manifest) => {
            let typed = manifest
                .install
                .inner()
                .get(install_id)
                .ok_or(TomlEditError::PackageNotFound(install_id.to_string()))?;
            use crate::parsed::v1_10_0::ManifestPackageDescriptor::*;
            match typed {
                Catalog(d) => update_v1_10_0_catalog_descriptor(raw, d),
                FlakeRef(d) => update_v1_10_0_flake_descriptor(raw, d),
                StorePath(d) => update_store_path_descriptor(raw, d),
            }
        },
        Parsed::V1_18_0(manifest) => {
            let typed = manifest
                .install
                .inner()
                .get(install_id)
                .ok_or(TomlEditError::PackageNotFound(install_id.to_string()))?;
            use crate::parsed::v1_10_0::ManifestPackageDescriptor::*;
            match typed {
                Catalog(d) => update_v1_10_0_catalog_descriptor(raw, d),
                FlakeRef(d) => update_v1_10_0_flake_descriptor(raw, d),
                StorePath(d) => update_store_path_descriptor(raw, d),
            }
        },
        Parsed::V1_19_0(manifest) => {
            let typed = manifest
                .install
                .inner()
                .get(install_id)
                .ok_or(TomlEditError::PackageNotFound(install_id.to_string()))?;
            use crate::parsed::v1_10_0::ManifestPackageDescriptor::*;
            match typed {
                Catalog(d) => update_v1_10_0_catalog_descriptor(raw, d),
                FlakeRef(d) => update_v1_10_0_flake_descriptor(raw, d),
                StorePath(d) => update_store_path_descriptor(raw, d),
            }
        },
    }
    Ok(())
}

/// Set a string array in a `TableLike`.  When the existing array already has
/// the right values the entry is left untouched so formatting (indentation,
/// comments) is preserved for noop updates.  Otherwise the value is replaced
/// wholesale with a freshly built array.
fn table_like_set_string_array(raw: &mut dyn TableLike, key: &str, strs: &[String]) {
    if let Some(arr) = raw.get(key).and_then(|v| v.as_array())
        && arr
            .iter()
            .map(|v| v.as_str())
            .eq(strs.iter().map(|s| Some(s.as_str())))
    {
        return;
    }
    table_like_set(raw, key, toml_array_of_strings(strs).into());
}

/// Insert or update a key-value pair in a `TableLike`, preserving any existing
/// key decor (prefix comments) and value decor (inline/suffix comments).
fn table_like_set(raw: &mut dyn TableLike, key: &str, new_value: Item) {
    if let Some((old_key, old_item)) = raw.get_key_value(key) {
        // Preserve key decor (prefix/suffix, which hold comments above the line
        // and after the key name).
        let old_key = old_key.clone();
        // Capture old value decor (prefix is whitespace after `=`, suffix
        // is inline comments like `# comment`).
        let old_value_decor = old_item.as_value().map(|v| v.decor().clone());
        raw.insert(key, new_value);
        // Re-apply the old key's decor after insert (insert resets it).
        if let Some(mut new_key) = raw.key_mut(key) {
            *new_key.leaf_decor_mut() = old_key.leaf_decor().clone();
            *new_key.dotted_decor_mut() = old_key.dotted_decor().clone();
        }
        // Re-apply the old value's decor after insert (insert resets it).
        if let Some(old_decor) = old_value_decor
            && let Some(new_val) = raw.get_mut(key).and_then(|item| item.as_value_mut())
        {
            *new_val.decor_mut() = old_decor;
        }
    } else {
        raw.insert(key, new_value);
    }
}

/// Remove a key from a `TableLike`.
fn table_like_remove(raw: &mut dyn TableLike, key: &str) {
    raw.remove(key);
}

/// Get the prefix decor (comment above the line) for an entry in a table.
///
/// For dotted keys (e.g. `hello.pkg-path = "hello"`), the comment is stored
/// on the first sub-key's leaf_decor rather than on the parent key.
fn get_entry_prefix(raw: &dyn TableLike, key: &str) -> Option<toml_edit::RawString> {
    let (k, v) = raw.get_key_value(key)?;
    if let Some(tbl) = v.as_table_like()
        && let Some((first_sub_key, _)) = tbl.iter().next()
        && let Some(sub_key) = tbl.key(first_sub_key)
        && let Some(prefix) = sub_key.leaf_decor().prefix()
    {
        return Some(prefix.clone());
    }
    k.leaf_decor().prefix().cloned()
}

/// Set the prefix decor (comment above the line) for an entry in a table.
///
/// For dotted keys, the prefix is set on the first sub-key's leaf_decor.
fn set_entry_prefix(raw: &mut dyn TableLike, key: &str, prefix: toml_edit::RawString) {
    // For dotted keys, find the first sub-key name (immutable borrow).
    let first_sub_key = raw
        .get(key)
        .and_then(|v| v.as_table_like())
        .and_then(|tbl| tbl.iter().next().map(|(k, _)| k.to_owned()));
    // Now mutate: set prefix on the sub-key if found, otherwise the key itself.
    if let Some(first_sub_key) = first_sub_key
        && let Some(tbl) = raw.get_mut(key).and_then(|v| v.as_table_like_mut())
        && let Some(mut sub_key) = tbl.key_mut(&first_sub_key)
    {
        sub_key.leaf_decor_mut().set_prefix(prefix);
        return;
    }
    if let Some(mut k) = raw.key_mut(key) {
        k.leaf_decor_mut().set_prefix(prefix);
    }
}

/// Remove a key from a `TableLike`, transferring the removed key's prefix
/// decor (comments above the line) to the next key in the table so that
/// comments are not silently discarded.
fn table_like_remove_preserving_decor(raw: &mut dyn TableLike, key: &str) {
    let removed_key_position = raw.iter().position(|(k, _)| k == key);
    let prefix_decor = get_entry_prefix(raw, key);
    raw.remove(key);
    // Transfer the removed key's prefix decor to the key that now occupies
    // the same position (the next key after removal).
    if let (Some(prefix), Some(pos)) = (prefix_decor, removed_key_position) {
        let next_key_name = raw.iter().nth(pos).map(|(k, _)| k.to_owned());
        if let Some(next_key_name) = next_key_name {
            let existing_prefix = get_entry_prefix(raw, &next_key_name);
            let existing = existing_prefix
                .as_ref()
                .and_then(|p| p.as_str())
                .unwrap_or("");
            let combined = toml_edit::RawString::from(format!(
                "{}{}",
                prefix.as_str().unwrap_or(""),
                existing
            ));
            set_entry_prefix(raw, &next_key_name, combined);
        }
    }
}

fn toml_string(s: impl AsRef<str>) -> Value {
    Value::String(Formatted::new(s.as_ref().to_string()))
}

fn toml_array_of_strings(strs: &[String]) -> Value {
    Value::Array(strs.iter().map(toml_string).collect::<Array>())
}

fn toml_priority(p: u64) -> Value {
    Value::Integer(Formatted::new(p as i64))
}

fn get_install_table_mut(doc: &mut DocumentMut) -> Result<&mut Table, TomlEditError> {
    let install_field = doc
        .entry("install")
        .or_insert_with(|| Item::Table(Table::new()));
    let install_field_type = install_field.type_name().into();
    install_field.as_table_mut().ok_or_else(|| {
        debug!("creating new [install] table");
        TomlEditError::MalformedInstallTable(install_field_type)
    })
}

fn update_v1_catalog_descriptor(
    raw: &mut dyn TableLike,
    descriptor: &v1::PackageDescriptorCatalog,
) {
    let v1::PackageDescriptorCatalog {
        pkg_path,
        pkg_group,
        priority,
        version,
        systems,
    } = descriptor;
    table_like_set(raw, "pkg-path", toml_string(pkg_path).into());
    if let Some(pkg_group) = pkg_group {
        table_like_set(raw, "pkg-group", toml_string(pkg_group).into());
    } else {
        table_like_remove(raw, "pkg-group");
    }
    if let Some(priority) = priority {
        table_like_set(raw, "priority", toml_priority(*priority).into());
    } else {
        table_like_remove(raw, "priority");
    }
    if let Some(version) = version {
        table_like_set(raw, "version", toml_string(version).into());
    } else {
        table_like_remove(raw, "version");
    }
    if let Some(systems) = systems {
        table_like_set_string_array(raw, "systems", systems);
    } else {
        table_like_remove(raw, "systems");
    }
}

fn update_v1_flake_descriptor(raw: &mut dyn TableLike, descriptor: &v1::PackageDescriptorFlake) {
    let v1::PackageDescriptorFlake {
        flake,
        priority,
        systems,
    } = descriptor;
    table_like_set(raw, "flake", toml_string(flake).into());
    if let Some(priority) = priority {
        table_like_set(raw, "priority", toml_priority(*priority).into());
    } else {
        table_like_remove(raw, "priority");
    }
    if let Some(systems) = systems {
        table_like_set_string_array(raw, "systems", systems);
    } else {
        table_like_remove(raw, "systems");
    }
}

fn update_store_path_descriptor(
    raw: &mut dyn TableLike,
    descriptor: &common::PackageDescriptorStorePath,
) {
    let common::PackageDescriptorStorePath {
        store_path,
        systems,
        priority,
    } = descriptor;
    table_like_set(raw, "store-path", toml_string(store_path).into());
    if let Some(priority) = priority {
        table_like_set(raw, "priority", toml_priority(*priority).into());
    } else {
        table_like_remove(raw, "priority");
    }
    if let Some(systems) = systems {
        table_like_set_string_array(raw, "systems", systems);
    } else {
        table_like_remove(raw, "systems");
    }
}

fn update_v1_10_0_catalog_descriptor(
    raw: &mut dyn TableLike,
    descriptor: &v1_10_0::PackageDescriptorCatalog,
) {
    let v1_10_0::PackageDescriptorCatalog {
        pkg_path,
        pkg_group,
        priority,
        version,
        systems,
        outputs,
    } = descriptor;
    table_like_set(raw, "pkg-path", toml_string(pkg_path).into());
    if let Some(pkg_group) = pkg_group {
        table_like_set(raw, "pkg-group", toml_string(pkg_group).into());
    } else {
        table_like_remove(raw, "pkg-group");
    }
    if let Some(priority) = priority {
        table_like_set(raw, "priority", toml_priority(*priority).into());
    } else {
        table_like_remove(raw, "priority");
    }
    if let Some(version) = version {
        table_like_set(raw, "version", toml_string(version).into());
    } else {
        table_like_remove(raw, "version");
    }
    if let Some(systems) = systems {
        table_like_set_string_array(raw, "systems", systems);
    } else {
        table_like_remove(raw, "systems");
    }
    if let Some(outputs) = outputs {
        match outputs {
            v1_10_0::SelectedOutputs::All(_) => {
                raw.insert("outputs", toml_string("all").into());
            },
            v1_10_0::SelectedOutputs::Specific(items) => {
                table_like_set_string_array(raw, "outputs", items);
            },
        }
    } else {
        table_like_remove(raw, "outputs");
    }
}

fn update_v1_10_0_flake_descriptor(
    raw: &mut dyn TableLike,
    descriptor: &v1_10_0::PackageDescriptorFlake,
) {
    let v1_10_0::PackageDescriptorFlake {
        flake,
        priority,
        systems,
        outputs,
    } = descriptor;
    table_like_set(raw, "flake", toml_string(flake).into());
    if let Some(priority) = priority {
        table_like_set(raw, "priority", toml_priority(*priority).into());
    } else {
        table_like_remove(raw, "priority");
    }
    if let Some(systems) = systems {
        table_like_set_string_array(raw, "systems", systems);
    } else {
        table_like_remove(raw, "systems");
    }
    if let Some(outputs) = outputs {
        match outputs {
            v1_10_0::SelectedOutputs::All(_) => {
                table_like_set(raw, "outputs", toml_string("all").into());
            },
            v1_10_0::SelectedOutputs::Specific(items) => {
                table_like_set_string_array(raw, "outputs", items);
            },
        }
    } else {
        table_like_remove(raw, "outputs");
    }
}

/// Add a `system` to the `[options.systems]` array of a manifest
pub fn add_system(toml: &str, system: &str) -> Result<DocumentMut, TomlEditError> {
    let mut doc = toml
        .parse::<DocumentMut>()
        .map_err(TomlEditError::ParseToml)?;

    // extract the `[options]` table
    let options_table = doc
        .entry("options")
        .or_insert(toml_edit::Item::Table(toml_edit::Table::default()));
    let options_table_type = options_table.type_name().into();
    let options_table = options_table
        .as_table_like_mut()
        .ok_or(TomlEditError::MalformedOptionsTable(options_table_type))?;

    // extract the `options.systems` array
    let systems_list = options_table
        .entry("systems")
        .or_insert(toml_edit::Item::Value(toml_edit::Value::Array(
            toml_edit::Array::default(),
        )));
    let systems_list_type = systems_list.type_name().into();
    let systems_list =
        systems_list
            .as_array_mut()
            .ok_or(TomlEditError::MalformedOptionsSystemsArray(
                systems_list_type,
            ))?;

    // sanity check that the current system is not already in the list
    if systems_list
        .iter()
        .any(|s| s.as_str().map(|s| s == system).unwrap_or_default())
    {
        debug!("system '{system}' already in 'options.systems'");
        return Ok(doc);
    }

    systems_list.push(system.to_string());

    Ok(doc)
}

#[cfg(any(test, feature = "tests"))]
pub mod test_helpers {
    use toml_edit::DocumentMut;

    use crate::lockfile::Lockfile;
    use crate::parsed::common::KnownSchemaVersion;
    use crate::parsed::latest::ManifestLatest;
    use crate::{Manifest, Migrated};

    pub fn mk_test_manifest_from_contents(s: impl AsRef<str>) -> Manifest<Migrated> {
        let toml = s.as_ref().parse::<DocumentMut>().unwrap();
        let typed: ManifestLatest = toml_edit::de::from_document(toml.clone()).unwrap();
        // Determine the original schema from the content so that
        // original_parsed accurately reflects the starting schema version.
        let validated = Manifest::parse_toml_typed(s.as_ref()).unwrap();
        Manifest {
            inner: Migrated {
                original_parsed: validated.inner.parsed,
                lockfile: Some(Lockfile::default()),
                migrated_raw: toml,
                migrated_parsed: typed,
            },
        }
    }

    pub fn empty_test_migrated_manifest() -> Manifest<Migrated> {
        mk_test_manifest_from_contents(format!(
            "schema-version = \"{}\"",
            KnownSchemaVersion::latest()
        ))
    }
}

#[cfg(test)]
mod test {
    use expect_test::expect;
    use pretty_assertions::assert_eq;
    use proptest::prelude::*;
    use proptest_derive::Arbitrary;

    use super::*;
    use crate::interfaces::{AsWritableManifest, CommonFields, WriteManifest};
    use crate::raw::test_helpers::mk_test_manifest_from_contents;
    use crate::test_helpers::with_latest_schema;

    const DUMMY_MANIFEST: &str = indoc! {r#"
        schema-version = "1.10.0"

        [install]
        hello.pkg-path = "hello"

        [install.ripgrep]
        pkg-path = "ripgrep"
        [install.bat]
        pkg-path = "bat"
    "#};

    fn dummy_manifest() -> Manifest<Migrated> {
        mk_test_manifest_from_contents(DUMMY_MANIFEST)
    }

    /// Check whether a TOML document contains a line declaring that the provided package
    /// should be installed.
    pub fn contains_package(toml: &DocumentMut, pkg_name: &str) -> bool {
        toml.get("install")
            .and_then(|item| item.as_table())
            .map(|table| table.contains_key(pkg_name))
            .unwrap()
    }

    #[test]
    fn insert_adds_new_package() {
        let test_packages = vec![PackageToModify {
            install_id: "python".to_owned(),
            modification: PackageModification::Add(PackageToInstall::Catalog(
                CatalogPackage::from_str("python").unwrap(),
            )),
        }];
        let pre_addition_manifest = dummy_manifest();
        let pre_addition_toml = pre_addition_manifest.inner.migrated_raw.clone();
        assert!(!contains_package(
            &pre_addition_toml,
            &test_packages[0].install_id
        ));
        let new_manifest = pre_addition_manifest
            .modify_packages(&test_packages)
            .unwrap();
        assert!(contains_package(
            &new_manifest.inner.migrated_raw,
            &test_packages[0].install_id
        ));
    }

    #[test]
    fn insert_adds_install_table_when_missing() {
        let test_packages = vec![PackageToModify {
            install_id: "foo".to_owned(),
            modification: PackageModification::Add(PackageToInstall::Catalog(
                CatalogPackage::from_str("foo").unwrap(),
            )),
        }];
        let manifest = dummy_manifest();
        let new_manifest = manifest.modify_packages(&test_packages).unwrap();
        assert!(contains_package(
            &new_manifest.inner.migrated_raw,
            &test_packages[0].install_id
        ));
    }

    #[test]
    fn removes_all_requested_packages() {
        let test_packages = vec![
            PackageToModify {
                install_id: "hello".to_owned(),
                modification: PackageModification::Remove,
            },
            PackageToModify {
                install_id: "ripgrep".to_owned(),
                modification: PackageModification::Remove,
            },
        ];
        let manifest = dummy_manifest();
        let post_removal = manifest.modify_packages(&test_packages).unwrap();
        let toml = post_removal.inner.migrated_raw;
        assert!(!contains_package(&toml, "hello"));
        assert!(!contains_package(&toml, "ripgrep"));
    }

    #[test]
    fn error_when_removing_nonexistent_package() {
        let test_packages = vec![
            PackageToModify {
                install_id: "hello".to_owned(),
                modification: PackageModification::Remove,
            },
            PackageToModify {
                install_id: "DOES_NOT_EXIST".to_owned(),
                modification: PackageModification::Remove,
            },
            PackageToModify {
                install_id: "nodePackages.@".to_owned(),
                modification: PackageModification::Remove,
            },
        ];
        let manifest = dummy_manifest();
        let removal = manifest.modify_packages(&test_packages);
        assert!(matches!(removal, Err(ManifestError::PackageNotFound(_))));
    }

    #[test]
    fn inserts_package_needing_quotes() {
        let attrs = r#"foo."bar.baz".qux"#;
        let test_packages = vec![PackageToModify {
            install_id: "qux".to_owned(),
            modification: PackageModification::Add(PackageToInstall::Catalog(
                CatalogPackage::from_str(attrs).unwrap(),
            )),
        }];
        let pre_addition = dummy_manifest();
        assert!(!contains_package(
            &pre_addition.inner.migrated_raw,
            &test_packages[0].install_id
        ));
        let new_manifest = pre_addition
            .modify_packages(&test_packages)
            .expect("couldn't add package");
        let new_toml = new_manifest.inner.migrated_raw;
        assert!(contains_package(&new_toml, &test_packages[0].install_id));
        let inserted_path = new_toml["install"]["qux"]["pkg-path"].as_str().unwrap();
        assert_eq!(inserted_path, r#"foo."bar.baz".qux"#);
    }

    #[test]
    fn catalog_parses_string_descriptor() {
        let parsed: CatalogPackage = "hello".parse().unwrap();
        assert_eq!(parsed, CatalogPackage {
            id: "hello".to_string(),
            pkg_path: "hello".to_string(),
            version: None,
            systems: None,
            outputs: None,
        });
        assert_eq!(parsed.is_custom_catalog(), false);

        let parsed: CatalogPackage = "foo.bar@=1.2.3".parse().unwrap();
        assert_eq!(parsed, CatalogPackage {
            id: "bar".to_string(),
            pkg_path: "foo.bar".to_string(),
            version: Some("=1.2.3".to_string()),
            systems: None,
            outputs: None,
        });
        assert_eq!(parsed.is_custom_catalog(), false);

        let parsed: CatalogPackage = "foo.bar@23.11".parse().unwrap();
        assert_eq!(parsed, CatalogPackage {
            id: "bar".to_string(),
            pkg_path: "foo.bar".to_string(),
            version: Some("23.11".to_string()),
            systems: None,
            outputs: None,
        });
        assert_eq!(parsed.is_custom_catalog(), false);

        let parsed: CatalogPackage = "rubyPackages.\"http_parser.rb\"".parse().unwrap();
        assert_eq!(parsed, CatalogPackage {
            id: "\"http_parser.rb\"".to_string(),
            pkg_path: "rubyPackages.\"http_parser.rb\"".to_string(),
            version: None,
            systems: None,
            outputs: None,
        });
        assert_eq!(parsed.is_custom_catalog(), false);

        // First part contains a dot (should be treated as attr-path)
        let parsed: CatalogPackage = "nodePackages.@angular/cli".parse().unwrap();
        assert_eq!(parsed, CatalogPackage {
            id: "cli".to_string(),
            pkg_path: "nodePackages.@angular/cli".to_string(),
            version: None,
            systems: None,
            outputs: None,
        });
        assert_eq!(parsed.is_custom_catalog(), false);

        // Complex package name with dots and special characters, ugly but valid
        let parsed: CatalogPackage =
            "nodePackages.tedicross-git+https://github.com/TediCross/TediCross.git#v0.8.7"
                .parse()
                .unwrap();
        assert_eq!(parsed, CatalogPackage {
            id: "7".to_string(),
            pkg_path:
                "nodePackages.tedicross-git+https://github.com/TediCross/TediCross.git#v0.8.7"
                    .to_string(),
            version: None,
            systems: None,
            outputs: None,
        });
        assert_eq!(parsed.is_custom_catalog(), false);

        // Attributes starting with `@` are allowed, the @ is not delimiting the version if following a '.'
        let parsed: CatalogPackage = "nodePackages.@angular@1.2.3".parse().unwrap();
        assert_eq!(parsed, CatalogPackage {
            id: "@angular".to_string(),
            pkg_path: "nodePackages.@angular".to_string(),
            version: Some("1.2.3".to_string()),
            systems: None,
            outputs: None,
        });
        assert_eq!(parsed.is_custom_catalog(), false);

        // Attributes starting with `@` are allowed, the @ is not delimiting the version
        // if its the first character
        let parsed: CatalogPackage = "@1.2.3".parse().unwrap();
        assert_eq!(parsed, CatalogPackage {
            id: "3".to_string(),
            pkg_path: "@1.2.3".to_string(),
            version: None,
            systems: None,
            outputs: None,
        });
        assert_eq!(parsed.is_custom_catalog(), false);

        // Attributes starting with `@` are allowed, the @ is not delimiting the version
        // if its the first character.
        // Following `@` may delimit a version
        let parsed: CatalogPackage = "@pkg@version".parse().unwrap();
        assert_eq!(parsed, CatalogPackage {
            id: "@pkg".to_string(),
            pkg_path: "@pkg".to_string(),
            version: Some("version".to_string()),
            systems: None,
            outputs: None,
        });
        assert_eq!(parsed.is_custom_catalog(), false);

        // Package from custom catalog
        let parsed: CatalogPackage = "mycatalog/foo".parse().unwrap();
        assert_eq!(parsed, CatalogPackage {
            id: "foo".to_string(),
            pkg_path: "mycatalog/foo".to_string(),
            version: None,
            systems: None,
            outputs: None,
        });
        assert_eq!(parsed.is_custom_catalog(), true);

        // Package with dotted path and custom catalog
        let parsed: CatalogPackage = "mycatalog/foo.bar".parse().unwrap();
        assert_eq!(parsed, CatalogPackage {
            id: "bar".to_string(),
            pkg_path: "mycatalog/foo.bar".to_string(),
            version: None,
            systems: None,
            outputs: None,
        });
        assert_eq!(parsed.is_custom_catalog(), true);

        // Package with nested path and custom catalog
        let parsed: CatalogPackage = "mycatalog/category/package".parse().unwrap();
        assert_eq!(parsed, CatalogPackage {
            id: "package".to_string(),
            pkg_path: "mycatalog/category/package".to_string(),
            version: None,
            systems: None,
            outputs: None,
        });
        assert_eq!(parsed.is_custom_catalog(), true);

        CatalogPackage::from_str("foo.\"bar.baz.qux@1.2.3")
            .expect_err("missing closing quote should cause failure");
        CatalogPackage::from_str("foo@").expect_err("missing version should cause failure");
    }

    #[test]
    fn flake_parses_string_descriptor() {
        let parsed: FlakePackage = Url::parse("github:nixos/nixpkgs#curl")
            .unwrap()
            .try_into()
            .unwrap();
        assert_eq!(parsed, FlakePackage {
            id: "curl".to_string(),
            url: Url::parse("github:nixos/nixpkgs#curl").unwrap(),
            outputs: None,
        });
    }

    #[test]
    fn manifest_is_updated_correctly_with_outputs() {
        let package = PackageToInstall::parse(&"".to_string(), "curl^bin,man").unwrap();
        let contents = "
schema-version = \"1.10.0\"
        ";
        let manifest = mk_test_manifest_from_contents(contents);
        let new_manifest = manifest
            .modify_packages(&[PackageToModify {
                install_id: package.id().to_string(),
                modification: PackageModification::Add(package),
            }])
            .expect("couldn't add package");
        assert_eq!(
            new_manifest.inner.migrated_raw.to_string(),
            "
schema-version = \"1.10.0\"

[install]
curl.pkg-path = \"curl\"
curl.outputs = [\"bin\", \"man\"]
        "
        );
    }

    fn remove_pkg_groups_from(manifest: &str, groups: &[&str]) -> String {
        let manifest = mk_test_manifest_from_contents(manifest);
        let groups = groups.iter().map(|group| group.to_string()).collect();
        let removed = manifest.remove_pkg_groups(&groups).unwrap();
        let written = removed.inner.migrated_raw.to_string();

        let mut expected_groups = manifest.inner.migrated_parsed.pkg_groups.clone();
        expected_groups
            .inner_mut()
            .retain(|group, _| !groups.contains(group));
        assert_eq!(
            mk_test_manifest_from_contents(&written)
                .inner
                .migrated_parsed
                .pkg_groups,
            expected_groups
        );
        written
    }

    /// Comments above a removed group's table stay in place, separated from
    /// the next table, and other groups keep their settings.
    #[test]
    fn remove_pkg_groups_keeps_comments_in_place() {
        let manifest = indoc! {r#"
            schema-version = "1.19.0"

            [install]
            hello.pkg-path = "hello"

            # pinned for the build servers
            [pkg-groups.legacy]
            # comments inside the table are removed with it
            stability = "lts"

            [pkg-groups.toplevel]
            stability = "stable"

            [options]
            systems = ["aarch64-darwin"]
        "#};

        expect![[r#"
            schema-version = "1.19.0"

            [install]
            hello.pkg-path = "hello"

            # pinned for the build servers

            [pkg-groups.toplevel]
            stability = "stable"

            [options]
            systems = ["aarch64-darwin"]
        "#]]
        .assert_eq(&remove_pkg_groups_from(manifest, &["legacy"]));
    }

    /// The comments of several removed groups keep their order.
    #[test]
    fn remove_pkg_groups_keeps_comments_in_order() {
        let manifest = indoc! {r#"
            schema-version = "1.19.0"

            # A comment
            [pkg-groups.alpha]
            stability = "a"

            # B comment
            [pkg-groups.zeta]
            stability = "z"

            # options comment
            [options]
            systems = ["aarch64-darwin"]

            # C comment
            [pkg-groups.beta]
            stability = "b"

            # D comment
            [pkg-groups.gamma]
            stability = "g"
        "#};

        expect![[r#"
            schema-version = "1.19.0"

            # A comment

            # B comment

            # options comment
            [options]
            systems = ["aarch64-darwin"]

            # C comment

            # D comment
        "#]]
        .assert_eq(&remove_pkg_groups_from(manifest, &[
            "alpha", "beta", "gamma", "zeta",
        ]));
    }

    /// Groups set with dotted keys or inline tables under a `[pkg-groups]`
    /// header keep the comments above their lines in place, and so does the
    /// header once no group is left.
    #[test]
    fn remove_pkg_groups_under_pkg_groups_header() {
        let manifest = indoc! {r#"
            schema-version = "1.19.0"

            # about pkg-groups
            [pkg-groups]
            # legacy comment
            legacy.stability = "lts"
            # tools comment
            tools = { stability = "stable" }
            # extra comment
            extra.stability = "staging"

            [options]
            systems = ["aarch64-darwin"]
        "#};

        expect![[r#"
            schema-version = "1.19.0"

            # about pkg-groups
            [pkg-groups]
            # legacy comment

            # tools comment

            # extra comment
            extra.stability = "staging"

            [options]
            systems = ["aarch64-darwin"]
        "#]]
        .assert_eq(&remove_pkg_groups_from(manifest, &["legacy", "tools"]));
        expect![[r#"
            schema-version = "1.19.0"

            # about pkg-groups
            [pkg-groups]
            # legacy comment
            legacy.stability = "lts"
            # tools comment
            tools = { stability = "stable" }
            # extra comment

            [options]
            systems = ["aarch64-darwin"]
        "#]]
        .assert_eq(&remove_pkg_groups_from(manifest, &["extra"]));
        expect![[r#"
            schema-version = "1.19.0"

            # about pkg-groups

            # legacy comment

            # tools comment

            # extra comment

            [options]
            systems = ["aarch64-darwin"]
        "#]]
        .assert_eq(&remove_pkg_groups_from(manifest, &[
            "extra", "legacy", "tools",
        ]));
    }

    /// Groups set with dotted keys or an inline table at the top of the
    /// document keep the comments above their lines in place.
    #[test]
    fn remove_pkg_groups_at_top_level() {
        let dotted = indoc! {r#"
            schema-version = "1.19.0"
            # legacy comment
            pkg-groups.legacy.stability = "lts"
            # tools comment
            pkg-groups.tools.stability = "stable"

            [options]
            systems = ["aarch64-darwin"]
        "#};
        let inline = indoc! {r#"
            schema-version = "1.19.0"
            # pkg-groups comment
            pkg-groups = { legacy = { stability = "lts" }, tools = { stability = "stable" } }

            [options]
            systems = ["aarch64-darwin"]
        "#};

        expect![[r#"
            schema-version = "1.19.0"
            # legacy comment

            # tools comment
            pkg-groups.tools.stability = "stable"

            [options]
            systems = ["aarch64-darwin"]
        "#]]
        .assert_eq(&remove_pkg_groups_from(dotted, &["legacy"]));
        expect![[r#"
            schema-version = "1.19.0"
            # legacy comment

            # tools comment

            [options]
            systems = ["aarch64-darwin"]
        "#]]
        .assert_eq(&remove_pkg_groups_from(dotted, &["legacy", "tools"]));
        expect![[r#"
            schema-version = "1.19.0"
            # pkg-groups comment
            pkg-groups = { tools = { stability = "stable" } }

            [options]
            systems = ["aarch64-darwin"]
        "#]]
        .assert_eq(&remove_pkg_groups_from(inline, &["legacy"]));
        expect![[r#"
            schema-version = "1.19.0"
            # pkg-groups comment

            [options]
            systems = ["aarch64-darwin"]
        "#]]
        .assert_eq(&remove_pkg_groups_from(inline, &["legacy", "tools"]));
    }

    #[test]
    fn catalog_parses_descriptors_with_outputs() {
        // Package with specific outputs
        let parsed: CatalogPackage = "curl^bin,man".parse().unwrap();
        assert_eq!(parsed, CatalogPackage {
            id: "curl".to_string(),
            pkg_path: "curl".to_string(),
            version: None,
            systems: None,
            outputs: Some(RawSelectedOutputs::Specific(vec![
                "bin".to_string(),
                "man".to_string()
            ])),
        });

        // Package with all outputs
        let parsed: CatalogPackage = "curl^..".parse().unwrap();
        assert_eq!(parsed, CatalogPackage {
            id: "curl".to_string(),
            pkg_path: "curl".to_string(),
            version: None,
            systems: None,
            outputs: Some(RawSelectedOutputs::All),
        });

        // Package with version containing special characters
        let parsed: CatalogPackage = "nodePackages.typescript@^5.0.0".parse().unwrap();
        assert_eq!(parsed, CatalogPackage {
            id: "typescript".to_string(),
            pkg_path: "nodePackages.typescript".to_string(),
            version: Some("^5.0.0".to_string()),
            systems: None,
            outputs: None,
        });

        // Invalid package with version and outputs
        let parsed: CatalogPackage = "nodePackages.typescript@5.0^bin,man,dev".parse().unwrap();
        assert_eq!(parsed, CatalogPackage {
            id: "typescript".to_string(),
            pkg_path: "nodePackages.typescript".to_string(),
            version: Some("5.0^bin,man,dev".to_string()),
            systems: None,
            outputs: None,
        });

        // Package with outputs containing spaces (should be trimmed)
        let parsed: CatalogPackage = "curl^bin, man , dev".parse().unwrap();
        assert_eq!(parsed, CatalogPackage {
            id: "curl".to_string(),
            pkg_path: "curl".to_string(),
            version: None,
            systems: None,
            outputs: Some(RawSelectedOutputs::Specific(vec![
                "bin".to_string(),
                "man".to_string(),
                "dev".to_string()
            ])),
        });

        // Error: empty outputs specification
        CatalogPackage::from_str("curl^").expect_err("empty outputs should cause failure");
    }

    #[test]
    fn flake_parses_descriptors_with_outputs() {
        // Flake with single output
        let parsed: FlakePackage = Url::parse("github:nixos/nixpkgs#curl^bin")
            .unwrap()
            .try_into()
            .unwrap();
        assert_eq!(parsed, FlakePackage {
            id: "curl".to_string(),
            url: Url::parse("github:nixos/nixpkgs#curl").unwrap(),
            outputs: Some(RawSelectedOutputs::Specific(vec!["bin".to_string()])),
        });

        // Flake with multiple outputs
        let parsed: FlakePackage = Url::parse("github:nixos/nixpkgs#curl^out,man")
            .unwrap()
            .try_into()
            .unwrap();
        assert_eq!(parsed, FlakePackage {
            id: "curl".to_string(),
            url: Url::parse("github:nixos/nixpkgs#curl").unwrap(),
            outputs: Some(RawSelectedOutputs::Specific(vec![
                "out".to_string(),
                "man".to_string(),
            ])),
        });

        // Flake with all outputs
        let parsed: FlakePackage = Url::parse("github:nixos/nixpkgs#curl^..")
            .unwrap()
            .try_into()
            .unwrap();
        assert_eq!(parsed, FlakePackage {
            id: "curl".to_string(),
            url: Url::parse("github:nixos/nixpkgs#curl").unwrap(),
            outputs: Some(RawSelectedOutputs::All),
        });

        // Error: empty outputs specification
        FlakePackage::try_from(Url::parse("github:nixos/nixpkgs#curl^").unwrap())
            .expect_err("empty outputs should cause failure");
    }

    /// Determines whether to have a branch and/or revision in the URL
    #[derive(Debug, Arbitrary, PartialEq)]
    enum FlakeRefPathAttrs {
        None,
        RevPath,
        RevParam,
        RefParam,
        RefAndRevParams,
    }

    /// The components of an attrpath after `packages.<system>.`
    #[derive(Debug, Arbitrary, PartialEq)]
    enum AttrPathComponent {
        Bare,
        Quoted,
        QuotedWithDots,
    }

    /// The type of URL in the flake reference
    #[derive(Debug, Arbitrary, PartialEq)]
    enum FlakeRefURLType {
        GitHub,
        Https,
        GitHttps,
    }

    /// Flake ref outputs
    #[derive(Debug, Arbitrary, PartialEq)]
    enum FlakeRefOutputs {
        None,
        All,
        Out,
        OutAndMan,
    }

    #[derive(Debug, Arbitrary, PartialEq)]
    enum PkgFragment {
        None,
        Name(AttrPathComponent),
        #[proptest(
            strategy = "proptest::collection::vec(any::<AttrPathComponent>(), 1..=2).prop_map(PkgFragment::AttrPath)"
        )]
        AttrPath(Vec<AttrPathComponent>),
    }

    #[derive(Debug, Arbitrary)]
    struct ArbitraryFlakeRefURL {
        url_type: FlakeRefURLType,
        path_attrs: FlakeRefPathAttrs,
        pkg_fragment: PkgFragment,
        outputs: FlakeRefOutputs,
    }

    fn arbitrary_flake_ref_url() -> impl Strategy<Value = (String, String)> {
        any::<ArbitraryFlakeRefURL>()
            .prop_filter("don't add rev as path segment on arbitrary URLs", |seed| {
                (seed.url_type == FlakeRefURLType::Https)
                    && (seed.path_attrs != FlakeRefPathAttrs::RevPath)
            })
            .prop_map(|url_seed| {
                let stem = match url_seed.url_type {
                    FlakeRefURLType::GitHub => "github:foo/bar",
                    FlakeRefURLType::Https => "https://example.com/foo/bar",
                    FlakeRefURLType::GitHttps => "git+https://example.com/foo/bar",
                };
                let path_attrs = match url_seed.path_attrs {
                    FlakeRefPathAttrs::None => "",
                    FlakeRefPathAttrs::RevPath => "/abc123",
                    FlakeRefPathAttrs::RefParam => "?ref=master",
                    FlakeRefPathAttrs::RevParam => "?rev=abc123",
                    FlakeRefPathAttrs::RefAndRevParams => "?ref=master&rev=abc123",
                };
                let (fragment, expected_install_id) = match url_seed.pkg_fragment {
                    PkgFragment::None => {
                        if url_seed.outputs != FlakeRefOutputs::None {
                            ("#".to_string(), "bar")
                        } else {
                            (String::new(), "bar")
                        }
                    },
                    PkgFragment::Name(attr) => {
                        let id = match attr {
                            AttrPathComponent::Bare => "floxtastic",
                            AttrPathComponent::Quoted => "\"floxtastic\"",
                            AttrPathComponent::QuotedWithDots => "\"flox.tastic\"",
                        };
                        (format!("#{}", id), id)
                    },
                    PkgFragment::AttrPath(attr_path_seeds) => match attr_path_seeds.len() {
                        1 => {
                            let id = match attr_path_seeds[0] {
                                AttrPathComponent::Bare => "floxtastic",
                                AttrPathComponent::Quoted => "\"floxtastic\"",
                                AttrPathComponent::QuotedWithDots => "\"flox.tastic\"",
                            };
                            (format!("#legacyPackages.aarch64-darwin.{}", id), id)
                        },
                        2 => {
                            let namespace = match attr_path_seeds[0] {
                                AttrPathComponent::Bare => "nested",
                                AttrPathComponent::Quoted => "\"nested\"",
                                AttrPathComponent::QuotedWithDots => "\"nest.ed\"",
                            };
                            let id = match attr_path_seeds[1] {
                                AttrPathComponent::Bare => "floxtastic",
                                AttrPathComponent::Quoted => "\"floxtastic\"",
                                AttrPathComponent::QuotedWithDots => "\"flox.tastic\"",
                            };
                            (
                                format!("#legacyPackages.aarch64-darwin.{}.{}", namespace, id),
                                id,
                            )
                        },
                        _ => unreachable!(),
                    },
                };
                let outputs = match url_seed.outputs {
                    FlakeRefOutputs::None => "".to_string(),
                    FlakeRefOutputs::All => "^*".to_string(),
                    FlakeRefOutputs::Out => "^out".to_string(),
                    FlakeRefOutputs::OutAndMan => "^out,man".to_string(),
                };
                let url = format!("{}{}{}{}", stem, path_attrs, fragment, outputs);
                (url, expected_install_id.to_string())
            })
    }

    proptest! {
        #[test]
        fn infers_install_id_from_arbitrary_flake_ref_url((url, expected_id) in arbitrary_flake_ref_url()) {
            let url = Url::parse(&url).unwrap();
            let inferred = infer_flake_install_id(&url).unwrap();
            prop_assert_eq!(inferred, expected_id);
        }
    }

    #[test]
    fn update_systems_does_not_add_options_table_when_systems_is_none() {
        let toml_str = with_latest_schema(indoc! {r#"
            [install]
            hello.pkg-path = "hello"
        "#});
        let mut manifest = Manifest::parse_toml_typed(&toml_str).unwrap();
        manifest.update_systems().unwrap();
        assert!(
            manifest.inner.raw.get("options").is_none(),
            "update_systems with None should not create an [options] table"
        );
    }

    #[test]
    fn update_systems_adds_options_table_when_systems_provided() {
        let toml_str = with_latest_schema(indoc! {r#"
            [install]
            hello.pkg-path = "hello"
        "#});
        let mut manifest = Manifest::parse_toml_typed(&toml_str).unwrap();
        let systems = vec!["x86_64-linux".to_string()];
        *manifest.inner.parsed.systems_mut() = Some(systems.clone());
        manifest.update_systems().unwrap();
        let updated_systems = manifest.inner.raw["options"]["systems"]
            .as_array()
            .unwrap()
            .into_iter()
            .map(|value| value.as_str().unwrap().to_string())
            .collect::<Vec<_>>();
        assert_eq!(updated_systems, systems);
    }

    #[test]
    fn update_systems_removes_systems_without_removing_other_options() {
        let toml_str = with_latest_schema(indoc! {r#"
            [options]
            systems = ["x86_64-linux"]
            allow.unfree = true
        "#});
        let mut manifest = Manifest::parse_toml_typed(&toml_str).unwrap();
        *manifest.inner.parsed.systems_mut() = None;
        manifest.update_systems().unwrap();
        let opts = manifest.inner.raw["options"].clone();
        assert!(opts["allow"]["unfree"].as_bool().unwrap());
        assert!(opts.get("systems").is_none());
    }

    /// Only the exact set `flox init` used to write counts, in any order.
    #[test]
    fn is_former_default_systems_compares_as_a_set() {
        let systems = |systems: &[&str]| systems.iter().map(|s| s.to_string()).collect::<Vec<_>>();

        assert!(is_former_default_systems(Some(&systems(&[
            "x86_64-linux",
            "x86_64-darwin",
            "aarch64-linux",
            "aarch64-darwin",
        ]))));
        assert!(!is_former_default_systems(Some(&systems(&[
            "aarch64-darwin",
            "aarch64-linux",
            "x86_64-linux",
        ]))));
        assert!(!is_former_default_systems(Some(&systems(&[
            "aarch64-darwin",
            "aarch64-linux",
            "riscv64-linux",
            "x86_64-darwin",
            "x86_64-linux",
        ]))));
        assert!(!is_former_default_systems(None));
    }

    /// The manifest `flox init` wrote before x86_64-darwin was retired keeps
    /// the comment above `systems` and everything else.
    #[test]
    fn remove_systems_keeps_comment_above_systems() {
        let manifest = Manifest::parse_toml_typed(with_latest_schema(indoc! {r#"
            [install]
            hello.pkg-path = "hello"

            ## Other Environment Options -----------------------------------------
            [options]
            # Systems that environment is compatible with
            systems = [
              "aarch64-darwin",
              "aarch64-linux",
              "x86_64-darwin",
              "x86_64-linux",
            ]
            # Uncomment to disable CUDA detection.
            # cuda-detection = false
        "#}))
        .unwrap();
        assert!(manifest.has_former_default_systems());

        let removed = manifest.remove_systems().unwrap();

        assert!(!removed.has_former_default_systems());
        expect![[r#"
            schema-version = "1.19.0"

            [install]
            hello.pkg-path = "hello"

            ## Other Environment Options -----------------------------------------
            [options]
            # Systems that environment is compatible with
            # Uncomment to disable CUDA detection.
            # cuda-detection = false

        "#]]
        .assert_eq(&removed.as_writable().to_string());
    }

    /// A comment above `systems` moves to the next line of `[options]`, and a
    /// dotted `options.systems` loses only its own line.
    #[test]
    fn remove_systems_moves_comment_to_next_line() {
        let table = Manifest::parse_toml_typed(with_latest_schema(indoc! {r#"
            [options]
            # chosen by flox init
            systems = ["aarch64-darwin", "aarch64-linux", "x86_64-darwin", "x86_64-linux"]
            allow.unfree = true
        "#}))
        .unwrap();
        let dotted = Manifest::parse_toml_typed(with_latest_schema(indoc! {r#"
            # chosen by flox init
            options.systems = ["aarch64-darwin", "aarch64-linux", "x86_64-darwin", "x86_64-linux"]
            options.allow.unfree = true
        "#}))
        .unwrap();

        expect![[r#"
            schema-version = "1.19.0"

            [options]
            # chosen by flox init

            allow.unfree = true

        "#]]
        .assert_eq(&table.remove_systems().unwrap().as_writable().to_string());
        expect![[r#"
            schema-version = "1.19.0"

            # chosen by flox init

            options.allow.unfree = true

        "#]]
        .assert_eq(&dotted.remove_systems().unwrap().as_writable().to_string());
    }

    /// The manifest from before a migration loses `options.systems` too, so
    /// that a lockfile recording it as the composer stays up to date with the
    /// written manifest.
    #[test]
    fn remove_systems_from_migrated_manifest() {
        let manifest = mk_test_manifest_from_contents(with_latest_schema(indoc! {r#"
            [options]
            systems = ["aarch64-darwin", "aarch64-linux", "x86_64-darwin", "x86_64-linux"]
        "#}));

        let removed = manifest.remove_systems().unwrap();

        assert_eq!(removed.inner.migrated_parsed.options.systems, None);
        assert_eq!(removed.inner.original_parsed.systems(), None);
        expect![[r#"
            schema-version = "1.19.0"

            [options]

        "#]]
        .assert_eq(&removed.as_writable().to_string());
    }

    #[test]
    fn update_raw_packages_does_not_add_install_table_when_no_packages() {
        let toml_str = with_latest_schema("");
        let mut manifest = Manifest::parse_toml_typed(&toml_str).unwrap();
        assert!(
            manifest.inner.raw.get("install").is_none(),
            "precondition: no [install] table"
        );
        manifest.update_raw_packages_from_typed_manifest().unwrap();
        assert!(
            manifest.inner.raw.get("install").is_none(),
            "update_raw_packages should not create an [install] table when there are no packages"
        );
    }

    #[test]
    fn infers_id_from_tarball_flake_ref() {
        // This is one case not covered by the proptest above
        let url = Url::parse("https://github.com/foo/bar/archive/main.tar.gz").unwrap();
        let inferred = infer_flake_install_id(&url).unwrap();
        assert_eq!(inferred.as_str(), "main.tar.gz");
    }

    // =========================================================================
    // Comment/decor preservation tests
    // =========================================================================

    /// Helper to remove a package from a `Manifest<Validated>` by mutating
    /// the inner parsed install map.
    fn remove_from_install(manifest: &mut Manifest<Validated>, id: &str) {
        match &mut manifest.inner.parsed {
            Parsed::V1(m) => {
                m.install.inner_mut().remove(id);
            },
            Parsed::V1_10_0(m) => {
                m.install.inner_mut().remove(id);
            },
            Parsed::V1_11_0(m) => {
                m.install.inner_mut().remove(id);
            },
            Parsed::V1_12_0(m) => {
                m.install.inner_mut().remove(id);
            },
            Parsed::V1_13_0(m) => {
                m.install.inner_mut().remove(id);
            },
            Parsed::V1_14_0(m) => {
                m.install.inner_mut().remove(id);
            },
            Parsed::V1_15_0(m) => {
                m.install.inner_mut().remove(id);
            },
            Parsed::V1_16_0(m) => {
                m.install.inner_mut().remove(id);
            },
            Parsed::V1_17_0(m) => {
                m.install.inner_mut().remove(id);
            },
            Parsed::V1_18_0(m) => {
                m.install.inner_mut().remove(id);
            },
            Parsed::V1_19_0(m) => {
                m.install.inner_mut().remove(id);
            },
        }
    }

    /// Helper to insert a v1_10_0 catalog package into a `Manifest<Validated>`.
    fn add_to_install(
        manifest: &mut Manifest<Validated>,
        id: &str,
        descriptor: v1_10_0::ManifestPackageDescriptor,
    ) {
        match &mut manifest.inner.parsed {
            Parsed::V1_10_0(m) => {
                m.install.inner_mut().insert(id.to_string(), descriptor);
            },
            Parsed::V1_11_0(m) => {
                m.install.inner_mut().insert(id.to_string(), descriptor);
            },
            Parsed::V1_12_0(m) => {
                m.install.inner_mut().insert(id.to_string(), descriptor);
            },
            Parsed::V1_13_0(m) => {
                m.install.inner_mut().insert(id.to_string(), descriptor);
            },
            Parsed::V1_14_0(m) => {
                m.install.inner_mut().insert(id.to_string(), descriptor);
            },
            Parsed::V1_15_0(m) => {
                m.install.inner_mut().insert(id.to_string(), descriptor);
            },
            Parsed::V1_16_0(m) => {
                m.install.inner_mut().insert(id.to_string(), descriptor);
            },
            Parsed::V1_17_0(m) => {
                m.install.inner_mut().insert(id.to_string(), descriptor);
            },
            Parsed::V1_18_0(m) => {
                m.install.inner_mut().insert(id.to_string(), descriptor);
            },
            Parsed::V1_19_0(m) => {
                m.install.inner_mut().insert(id.to_string(), descriptor);
            },
            _ => panic!("expected v1_10_0 or later manifest"),
        }
    }

    /// Helper to get a mutable reference to a v1_10_0 catalog descriptor.
    fn get_catalog_descriptor_mut<'a>(
        manifest: &'a mut Manifest<Validated>,
        id: &str,
    ) -> Option<&'a mut v1_10_0::PackageDescriptorCatalog> {
        match &mut manifest.inner.parsed {
            Parsed::V1_10_0(m) => match m.install.inner_mut().get_mut(id)? {
                v1_10_0::ManifestPackageDescriptor::Catalog(desc) => Some(desc),
                _ => None,
            },
            Parsed::V1_11_0(m) => match m.install.inner_mut().get_mut(id)? {
                v1_10_0::ManifestPackageDescriptor::Catalog(desc) => Some(desc),
                _ => None,
            },
            Parsed::V1_12_0(m) => match m.install.inner_mut().get_mut(id)? {
                v1_10_0::ManifestPackageDescriptor::Catalog(desc) => Some(desc),
                _ => None,
            },
            Parsed::V1_13_0(m) => match m.install.inner_mut().get_mut(id)? {
                v1_10_0::ManifestPackageDescriptor::Catalog(desc) => Some(desc),
                _ => None,
            },
            Parsed::V1_14_0(m) => match m.install.inner_mut().get_mut(id)? {
                v1_10_0::ManifestPackageDescriptor::Catalog(desc) => Some(desc),
                _ => None,
            },
            Parsed::V1_15_0(m) => match m.install.inner_mut().get_mut(id)? {
                v1_10_0::ManifestPackageDescriptor::Catalog(desc) => Some(desc),
                _ => None,
            },
            Parsed::V1_16_0(m) => match m.install.inner_mut().get_mut(id)? {
                v1_10_0::ManifestPackageDescriptor::Catalog(desc) => Some(desc),
                _ => None,
            },
            Parsed::V1_17_0(m) => match m.install.inner_mut().get_mut(id)? {
                v1_10_0::ManifestPackageDescriptor::Catalog(desc) => Some(desc),
                _ => None,
            },
            Parsed::V1_18_0(m) => match m.install.inner_mut().get_mut(id)? {
                v1_10_0::ManifestPackageDescriptor::Catalog(desc) => Some(desc),
                _ => None,
            },
            Parsed::V1_19_0(m) => match m.install.inner_mut().get_mut(id)? {
                v1_10_0::ManifestPackageDescriptor::Catalog(desc) => Some(desc),
                _ => None,
            },
            _ => panic!("expected v1_10_0 or later manifest"),
        }
    }

    #[test]
    fn removing_package_preserves_comments_on_remaining_packages() {
        let toml_str = with_latest_schema(indoc! {r#"
            [install]
            hello.pkg-path = "hello"

            # ripgrep is used for searching
            ripgrep.pkg-path = "ripgrep"

            # bat is a better cat
            bat.pkg-path = "bat"
        "#});
        let mut manifest = Manifest::parse_toml_typed(&toml_str).unwrap();
        remove_from_install(&mut manifest, "hello");
        manifest.update_raw_packages_from_typed_manifest().unwrap();
        let output = manifest.inner.raw.to_string();
        expect![[r#"
            schema-version = "1.19.0"

            [install]

            # ripgrep is used for searching
            ripgrep.pkg-path = "ripgrep"

            # bat is a better cat
            bat.pkg-path = "bat"

        "#]]
        .assert_eq(&output);
    }

    #[test]
    fn adding_package_preserves_comments_on_existing_packages() {
        let toml_str = with_latest_schema(indoc! {r#"
            [install]
            # my favorite greeting program
            hello.pkg-path = "hello"

            # ripgrep is used for searching
            ripgrep.pkg-path = "ripgrep"
        "#});
        let mut manifest = Manifest::parse_toml_typed(&toml_str).unwrap();
        let descriptor =
            v1_10_0::ManifestPackageDescriptor::Catalog(v1_10_0::PackageDescriptorCatalog {
                pkg_path: "bat".to_string(),
                pkg_group: None,
                priority: None,
                version: None,
                systems: None,
                outputs: None,
            });
        add_to_install(&mut manifest, "bat", descriptor);
        manifest.update_raw_packages_from_typed_manifest().unwrap();
        let output = manifest.inner.raw.to_string();
        expect![[r#"
            schema-version = "1.19.0"

            [install]
            # my favorite greeting program
            hello.pkg-path = "hello"

            # ripgrep is used for searching
            ripgrep.pkg-path = "ripgrep"
            bat.pkg-path = "bat"

        "#]]
        .assert_eq(&output);
    }

    #[test]
    fn updating_descriptor_field_preserves_comments() {
        let toml_str = with_latest_schema(indoc! {r#"
            [install]
            # keep this comment about hello
            hello.pkg-path = "hello"
            hello.version = "1.0"

            # keep this comment about ripgrep
            ripgrep.pkg-path = "ripgrep"
        "#});
        let mut manifest = Manifest::parse_toml_typed(&toml_str).unwrap();
        get_catalog_descriptor_mut(&mut manifest, "hello")
            .unwrap()
            .version = Some("2.0".to_string());
        manifest.update_raw_packages_from_typed_manifest().unwrap();
        let output = manifest.inner.raw.to_string();
        expect![[r#"
            schema-version = "1.19.0"

            [install]
            # keep this comment about hello
            hello.pkg-path = "hello"
            hello.version = "2.0"

            # keep this comment about ripgrep
            ripgrep.pkg-path = "ripgrep"

        "#]]
        .assert_eq(&output);
    }

    #[test]
    fn inline_comments_preserved_after_update() {
        let toml_str = with_latest_schema(indoc! {r#"
            [install]
            hello.pkg-path = "hello" # this is important
            hello.version = "1.0" # pin the version
        "#});
        let mut manifest = Manifest::parse_toml_typed(&toml_str).unwrap();
        get_catalog_descriptor_mut(&mut manifest, "hello")
            .unwrap()
            .version = Some("2.0".to_string());
        manifest.update_raw_packages_from_typed_manifest().unwrap();
        let output = manifest.inner.raw.to_string();
        expect![[r#"
            schema-version = "1.19.0"

            [install]
            hello.pkg-path = "hello" # this is important
            hello.version = "2.0" # pin the version

        "#]]
        .assert_eq(&output);
    }

    #[test]
    fn schema_version_key_preserved_after_package_update() {
        let toml_str = indoc! {r#"
            # this comment is above schema-version
            schema-version = "1.10.0"

            [install]
            hello.pkg-path = "hello"
        "#};
        let mut manifest = Manifest::parse_toml_typed(toml_str).unwrap();
        get_catalog_descriptor_mut(&mut manifest, "hello")
            .unwrap()
            .version = Some("1.0".to_string());
        manifest.update_raw_packages_from_typed_manifest().unwrap();
        let output = manifest.inner.raw.to_string();
        expect![[r#"
            # this comment is above schema-version
            schema-version = "1.10.0"

            [install]
            hello.pkg-path = "hello"
            hello.version = "1.0"
        "#]]
        .assert_eq(&output);
    }

    #[test]
    fn version_key_preserved_after_package_update() {
        let toml_str = indoc! {r#"
            # this comment is above version
            version = 1

            [install]
            hello.pkg-path = "hello"
        "#};
        let mut manifest = Manifest::parse_toml_typed(toml_str).unwrap();
        remove_from_install(&mut manifest, "hello");
        manifest.update_raw_packages_from_typed_manifest().unwrap();
        let output = manifest.inner.raw.to_string();
        expect![[r#"
            # this comment is above version
            version = 1

            [install]
        "#]]
        .assert_eq(&output);
    }

    #[test]
    fn removing_package_preserves_comment_above_removed_package() {
        let toml_str = with_latest_schema(indoc! {r#"
            [install]
            # this comment is above hello
            hello.pkg-path = "hello"

            ripgrep.pkg-path = "ripgrep"
        "#});
        let mut manifest = Manifest::parse_toml_typed(&toml_str).unwrap();
        remove_from_install(&mut manifest, "hello");
        manifest.update_raw_packages_from_typed_manifest().unwrap();
        let output = manifest.inner.raw.to_string();
        expect![[r#"
            schema-version = "1.19.0"

            [install]
            # this comment is above hello

            ripgrep.pkg-path = "ripgrep"

        "#]]
        .assert_eq(&output);
    }

    #[test]
    fn update_systems_noop_preserves_formatting() {
        let body = indoc! {r#"
            [options]
            systems = [
              "aarch64-darwin",
              "x86_64-darwin",
            ]
        "#};
        let mut manifest = Manifest::parse_toml_typed(with_latest_schema(body)).unwrap();
        manifest.update_systems().unwrap();
        let output = manifest.inner.raw.to_string();
        assert!(
            output.contains(body),
            "multi-line systems array should be preserved, got:\n{output}"
        );
    }

    #[test]
    fn update_systems_changes_replaces_formatting() {
        let toml_str = with_latest_schema(indoc! {r#"
            [options]
            systems = [
              "aarch64-darwin",
              "x86_64-darwin",
            ]
        "#});
        let mut manifest = Manifest::parse_toml_typed(&toml_str).unwrap();
        *manifest.inner.parsed.systems_mut() = Some(vec![
            "aarch64-darwin".to_string(),
            "x86_64-linux".to_string(),
        ]);
        manifest.update_systems().unwrap();
        let output = manifest.inner.raw.to_string();
        expect![[r#"
            schema-version = "1.19.0"

            [options]
            systems = ["aarch64-darwin", "x86_64-linux"]

        "#]]
        .assert_eq(&output);
    }

    #[test]
    fn update_packages_noop_preserves_formatting() {
        let body = indoc! {r#"
            [install]
            hello.pkg-path = "hello"
            hello.systems = [
              "aarch64-darwin",
              "x86_64-darwin",
            ]
            hello.outputs = [
              "out",
              "man",
            ]
        "#};
        let mut manifest = Manifest::parse_toml_typed(with_latest_schema(body)).unwrap();
        manifest.update_raw_packages_from_typed_manifest().unwrap();
        let output = manifest.inner.raw.to_string();
        assert!(
            output.contains(body),
            "multi-line per-package arrays should be preserved, got:\n{output}"
        );
    }

    #[test]
    fn update_packages_changes_replaces_formatting() {
        let toml_str = with_latest_schema(indoc! {r#"
            [install]
            hello.pkg-path = "hello"
            hello.systems = [
              "aarch64-darwin",
              "x86_64-darwin",
            ]
            hello.outputs = [
              "out",
              "man",
            ]
        "#});
        let mut manifest = Manifest::parse_toml_typed(&toml_str).unwrap();
        let desc = get_catalog_descriptor_mut(&mut manifest, "hello").unwrap();
        desc.systems = Some(vec![
            "aarch64-darwin".to_string(),
            "aarch64-linux".to_string(),
        ]);
        desc.outputs = Some(SelectedOutputs::Specific(vec!["out".to_string()]));
        manifest.update_raw_packages_from_typed_manifest().unwrap();
        let output = manifest.inner.raw.to_string();
        expect![[r#"
            schema-version = "1.19.0"

            [install]
            hello.pkg-path = "hello"
            hello.systems = ["aarch64-darwin", "aarch64-linux"]
            hello.outputs = ["out"]

        "#]]
        .assert_eq(&output);
    }

    #[test]
    fn migration_from_v1_preserves_comment_above_version_key() {
        let toml_str = indoc! {r#"
            # this comment is above version
            version = 1

            [install]
            hello.pkg-path = "hello"
        "#};
        let manifest = Manifest::parse_toml_typed(toml_str).unwrap();
        let migrated = manifest.migrate(None).unwrap();
        let output = migrated.inner.migrated_raw.to_string();
        expect![[r##"
            # this comment is above version
            schema-version = "1.19.0"

            [install]
            hello.pkg-path = "hello"
            hello.outputs = "all"
        "##]]
        .assert_eq(&output);
    }

    /// Round-trips a manifest the way `flox edit` and `flox install` write it
    /// back: `migrate` updates the schema version once, and
    /// `as_writable_maybe_in_original_schema_with_lockfile` updates it again
    /// on an already-migrated document.
    fn write_back_twice(toml_str: &str) -> String {
        use crate::interfaces::WriteManifest;

        let manifest = Manifest::parse_toml_typed(toml_str).unwrap();
        let migrated = manifest.migrate(None).unwrap();
        migrated
            .as_writable_maybe_in_original_schema_with_lockfile(None)
            .unwrap()
            .to_string()
    }

    #[test]
    fn header_comment_above_schema_version_survives_write_back() {
        let toml_str = indoc! {r#"
            # header comment
            # spanning two lines
            schema-version = "1.19.0" # trailing comment

            [install]
            hello.pkg-path = "hello"
        "#};
        let output = write_back_twice(toml_str);
        expect![[r#"
            # header comment
            # spanning two lines
            schema-version = "1.19.0" # trailing comment

            [install]
            hello.pkg-path = "hello"
        "#]]
        .assert_eq(&output);
    }

    #[test]
    fn header_comment_above_version_survives_write_back() {
        let toml_str = indoc! {r#"
            # header comment
            version = 1 # trailing comment

            [install]
            hello.pkg-path = "hello"
        "#};
        let output = write_back_twice(toml_str);
        assert!(
            output.starts_with("# header comment\n"),
            "header comment lost:\n{output}"
        );
        assert!(
            output.contains("# trailing comment\n"),
            "trailing comment lost:\n{output}"
        );
    }

    #[test]
    fn update_schema_version_in_place_keeps_key_decor() {
        let mut raw = indoc! {r#"
            # header comment
            schema-version = "1.18.0" # trailing comment
            description = "an environment"
        "#}
        .parse::<DocumentMut>()
        .unwrap();
        update_schema_version(&mut raw, KnownSchemaVersion::V1_19_0);
        expect![[r#"
            # header comment
            schema-version = "1.19.0" # trailing comment
            description = "an environment"
        "#]]
        .assert_eq(&raw.to_string());
    }

    #[test]
    fn update_schema_version_rename_keeps_key_decor_both_directions() {
        let mut raw = indoc! {r#"
            # header comment
            version = 1 # trailing comment
            description = "an environment"
        "#}
        .parse::<DocumentMut>()
        .unwrap();
        update_schema_version(&mut raw, KnownSchemaVersion::V1_19_0);
        expect![[r#"
            # header comment
            schema-version = "1.19.0" # trailing comment
            description = "an environment"
        "#]]
        .assert_eq(&raw.to_string());

        update_schema_version(&mut raw, KnownSchemaVersion::V1);
        expect![[r#"
            # header comment
            version = 1 # trailing comment
            description = "an environment"
        "#]]
        .assert_eq(&raw.to_string());
    }

    fn assert_store_path_values(
        descriptor: &str,
        expected_path: &str,
        expected_id: &str,
        expected_system: &System,
    ) {
        let StorePath {
            system,
            store_path,
            id,
        } = StorePath::parse(expected_system, descriptor).expect("valid store path");
        assert_eq!(&system, expected_system);
        assert_eq!(&store_path, Path::new(expected_path));
        assert_eq!(id, expected_id);
    }

    #[test]
    fn parses_store_path() {
        let dummy_system = &"dummy-system".to_string();

        // invalid store paths
        StorePath::parse(dummy_system, "foo").expect_err("store path must be a full path");
        StorePath::parse(dummy_system, "/nix/store/foo")
            .expect_err("store path must contain a '-' separated hash");
        StorePath::parse(dummy_system, "/nicht/speicher/hash-foo")
            .expect_err("store path must be in /nix/store");

        // hash is stripped from the id
        assert_store_path_values(
            "/nix/store/hash-foo",
            "/nix/store/hash-foo",
            "foo",
            dummy_system,
        );

        // version is stripped in the id
        assert_store_path_values(
            "/nix/store/hash-apache-httpd-2.0.48",
            "/nix/store/hash-apache-httpd-2.0.48",
            "apache-httpd",
            dummy_system,
        );
        // non version fields are retained
        assert_store_path_values(
            "/nix/store/hash-foo-bar",
            "/nix/store/hash-foo-bar",
            "foo-bar",
            dummy_system,
        );

        // extra path components are ignored
        assert_store_path_values(
            "/nix/store/hash-apache-httpd-2.0.48/bin/httpd",
            "/nix/store/hash-apache-httpd-2.0.48",
            "apache-httpd",
            dummy_system,
        );
    }

    mod table_like_set {
        use super::*;

        #[test]
        fn table_like_set_inserts_new_key() {
            let mut doc: DocumentMut = "".parse().unwrap();
            table_like_set(doc.as_table_mut(), "key", toml_string("value").into());
            expect![[r#"
                key = "value"
            "#]]
            .assert_eq(&doc.to_string());
        }

        #[test]
        fn table_like_set_updates_existing_value() {
            let input = indoc! {r#"
                key = "old"
            "#};
            let mut doc: DocumentMut = input.parse().unwrap();
            table_like_set(doc.as_table_mut(), "key", toml_string("new").into());
            expect![[r#"
                key = "new"
            "#]]
            .assert_eq(&doc.to_string());
        }

        #[test]
        fn table_like_set_preserves_comments() {
            let input = indoc! {r#"
                # key prefix comment
                key = "old" # value inline comment
            "#};
            let mut doc: DocumentMut = input.parse().unwrap();
            table_like_set(doc.as_table_mut(), "key", toml_string("new").into());
            expect![[r#"
                # key prefix comment
                key = "new" # value inline comment
            "#]]
            .assert_eq(&doc.to_string());
        }
    }

    mod table_like_set_string_array {
        use pretty_assertions::assert_eq;

        use super::*;

        #[test]
        fn table_like_set_string_array_inserts_when_key_missing() {
            let mut doc: DocumentMut = "".parse().unwrap();
            table_like_set_string_array(doc.as_table_mut(), "arr", &["a".into(), "b".into()]);
            expect![[r#"
                arr = ["a", "b"]
            "#]]
            .assert_eq(&doc.to_string());
        }

        #[test]
        fn table_like_set_string_array_noop_preserves_formatting() {
            let input = indoc! {r#"
                # key prefix comment
                arr = [
                  # value prefix comment
                  "a", # value inline comment
                  "b",
                ]
            "#};
            let mut doc: DocumentMut = input.parse().unwrap();
            table_like_set_string_array(doc.as_table_mut(), "arr", &["a".into(), "b".into()]);
            assert_eq!(
                doc.to_string(),
                input,
                "noop should preserve exact formatting"
            );
        }

        #[test]
        fn table_like_set_string_array_replaces_when_values_differ() {
            let input = indoc! {r#"
                # key prefix comment
                arr = [
                  # value prefix comment
                  "a", # value inline comment
                  "b",
                ]
            "#};
            let mut doc: DocumentMut = input.parse().unwrap();
            table_like_set_string_array(doc.as_table_mut(), "arr", &["a".into(), "c".into()]);

            // Comments and indentation are replaced.
            expect![[r#"
                # key prefix comment
                arr = ["a", "c"]
            "#]]
            .assert_eq(&doc.to_string());
        }

        #[test]
        fn table_like_set_string_array_replaces_when_length_differs() {
            let input = indoc! {r#"
                # key prefix comment
                arr = [
                  # value prefix comment
                  "a", # value inline comment
                  "b",
                ]
            "#};
            let mut doc: DocumentMut = input.parse().unwrap();
            table_like_set_string_array(doc.as_table_mut(), "arr", &["a".into()]);

            // Comments and indentation are replaced.
            expect![[r#"
                # key prefix comment
                arr = ["a"]
            "#]]
            .assert_eq(&doc.to_string());
        }

        #[test]
        fn table_like_set_string_array_replaces_non_array_value() {
            let input = indoc! {r#"
                # key prefix comment
                arr = "not an array"
            "#};
            let mut doc: DocumentMut = input.parse().unwrap();
            table_like_set_string_array(doc.as_table_mut(), "arr", &["a".into()]);

            // Comments are preserved.
            expect![[r#"
                # key prefix comment
                arr = ["a"]
            "#]]
            .assert_eq(&doc.to_string());
        }
    }
}
