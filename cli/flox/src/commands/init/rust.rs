use std::fs;
use std::path::Path;
use std::str::FromStr;

use anyhow::{Context, Result};
use flox_core::traceable_path;
use flox_manifest::raw::CatalogPackage;
use flox_rust_sdk::flox::Flox;
use flox_rust_sdk::models::environment::path_environment::InitCustomization;
use indoc::{formatdoc, indoc};
use semver::VersionReq;
use toml_edit::{DocumentMut, TableLike};
use tracing::{debug, warn};

use super::{
    AUTO_SETUP_HINT,
    InitHook,
    ProvidedVersion,
    format_customization,
    try_find_compatible_package,
};
use crate::utils::dialog::{Dialog, Select};
use crate::utils::message;

const CARGO_TOML_FILENAME: &str = "Cargo.toml";
const RUST_TOOLCHAIN_TOML_FILENAME: &str = "rust-toolchain.toml";
const RUST_TOOLCHAIN_FILENAME: &str = "rust-toolchain";

const LINUX_SYSTEMS: &[&str] = &["aarch64-linux", "x86_64-linux"];
const DARWIN_SYSTEMS: &[&str] = &["aarch64-darwin"];

/// Source file used to determine Rust toolchain preferences.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ToolchainSource {
    RustToolchainToml,
    RustToolchain,
}

impl ToolchainSource {
    fn filename(self) -> &'static str {
        match self {
            ToolchainSource::RustToolchainToml => RUST_TOOLCHAIN_TOML_FILENAME,
            ToolchainSource::RustToolchain => RUST_TOOLCHAIN_FILENAME,
        }
    }
}

/// Parsed channel request from a `rust-toolchain` or `rust-toolchain.toml` file.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
enum ToolchainChannel {
    #[default]
    Unspecified,
    Stable,
    Version(String),
    Unsupported(String),
}

impl ToolchainChannel {
    fn parse(raw: &str) -> Self {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return Self::Unspecified;
        }

        if trimmed == "stable"
            || trimmed
                .strip_prefix("stable-")
                .is_some_and(|rest| !rest.starts_with(|c: char| c.is_ascii_digit()))
        {
            return Self::Stable;
        }

        if let Some(version) = Self::extract_numeric_version(trimmed) {
            return Self::Version(version);
        }

        Self::Unsupported(trimmed.to_string())
    }

    /// Extracts `<major>[.<minor>[.<patch>]]` either standalone or followed by a
    /// rustup target triple suffix (e.g. `1.80.0-x86_64-unknown-linux-gnu`),
    /// leaving prereleases such as `1.80.0-beta.1` as unsupported.
    fn extract_numeric_version(raw: &str) -> Option<String> {
        let candidate = match raw.split_once('-') {
            Some((version_part, suffix))
                if suffix.contains('-')
                    && !suffix.starts_with("alpha")
                    && !suffix.starts_with("beta")
                    && !suffix.starts_with("rc")
                    && !suffix.starts_with(|c: char| c.is_ascii_digit()) =>
            {
                version_part
            },
            Some(_) => return None,
            None => raw,
        };

        let parts: Vec<&str> = candidate.split('.').collect();
        let valid_digits = (1..=3).contains(&parts.len())
            && parts
                .iter()
                .all(|part| !part.is_empty() && part.chars().all(|c| c.is_ascii_digit()));

        if valid_digits && VersionReq::parse(candidate).is_ok() {
            Some(candidate.to_string())
        } else {
            None
        }
    }
}

/// Optional Rust toolchain components mapped to Flox catalog packages.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
struct ToolchainComponents {
    clippy: bool,
    rustfmt: bool,
    rust_src: bool,
    rust_analyzer: bool,
}

impl ToolchainComponents {
    fn recommended() -> Self {
        Self {
            clippy: true,
            rustfmt: true,
            rust_src: true,
            rust_analyzer: true,
        }
    }

    fn apply_name(&mut self, component: &str) {
        match component.trim() {
            "clippy" | "clippy-preview" => self.clippy = true,
            "rustfmt" | "rustfmt-preview" => self.rustfmt = true,
            "rust-src" => self.rust_src = true,
            "rust-analyzer" | "rust-analyzer-preview" => self.rust_analyzer = true,
            "cargo" | "rustc" => {},
            other => {
                debug!(
                    component = other,
                    "ignoring unsupported rust-toolchain component"
                );
            },
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ToolchainProfile {
    Minimal,
    Default,
    Complete,
}

impl ToolchainProfile {
    fn parse(raw: &str) -> Option<Self> {
        match raw.trim() {
            "minimal" => Some(Self::Minimal),
            "default" => Some(Self::Default),
            "complete" => Some(Self::Complete),
            other => {
                debug!(profile = other, "ignoring unknown rust-toolchain profile");
                None
            },
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ToolchainConfig {
    source: ToolchainSource,
    channel: ToolchainChannel,
    components: Option<ToolchainComponents>,
}

impl ToolchainConfig {
    fn from_dir(path: &Path) -> Option<Self> {
        let toml_path = path.join(RUST_TOOLCHAIN_TOML_FILENAME);
        let (source, file_path) = if toml_path.is_file() {
            (ToolchainSource::RustToolchainToml, toml_path)
        } else {
            let legacy_path = path.join(RUST_TOOLCHAIN_FILENAME);
            if !legacy_path.is_file() {
                return None;
            }
            (ToolchainSource::RustToolchain, legacy_path)
        };

        let content = match fs::read_to_string(&file_path) {
            Ok(content) => content,
            Err(err) => {
                warn!(
                    path = traceable_path(&file_path),
                    %err,
                    "Failed to read Rust toolchain file, using defaults"
                );
                return None;
            },
        };

        Self::parse_content(source, &content)
    }

    /// Parses `rust-toolchain.toml` or `rust-toolchain`, falling back cleanly on
    /// malformed TOML or non-standard field types so detection never fails.
    fn parse_content(source: ToolchainSource, raw_content: &str) -> Option<Self> {
        let content = raw_content.strip_prefix('\u{feff}').unwrap_or(raw_content);

        if let Ok(doc) = DocumentMut::from_str(content) {
            return Self::from_toml_doc(source, &doc);
        }

        // Legacy `rust-toolchain` files accept a bare single-line channel name
        // rather than TOML; avoid misinterpreting broken TOML fragments as channels.
        if source == ToolchainSource::RustToolchain
            && let Some(channel) = Self::parse_legacy_channel(content)
        {
            return Some(Self {
                source,
                channel,
                components: None,
            });
        }

        warn!(
            file = source.filename(),
            "Failed to parse Rust toolchain file as TOML, using defaults"
        );
        None
    }

    fn from_toml_doc(source: ToolchainSource, doc: &DocumentMut) -> Option<Self> {
        let Some(toolchain_item) = doc.get("toolchain") else {
            if !doc.is_empty() {
                debug!(
                    file = source.filename(),
                    "rust-toolchain TOML missing [toolchain] table, using defaults"
                );
            }
            return None;
        };

        let Some(table) = toolchain_item.as_table_like() else {
            debug!(
                file = source.filename(),
                "rust-toolchain [toolchain] entry is not a table, using defaults"
            );
            return None;
        };

        let channel = Self::extract_channel(source, table);
        let components = Self::extract_components(source, table);

        Some(Self {
            source,
            channel,
            components,
        })
    }

    fn extract_channel(source: ToolchainSource, table: &dyn TableLike) -> ToolchainChannel {
        let Some(item) = table.get("channel") else {
            return ToolchainChannel::Unspecified;
        };
        let Some(raw) = item.as_str() else {
            debug!(
                file = source.filename(),
                "rust-toolchain channel is not a string, ignoring"
            );
            return ToolchainChannel::Unspecified;
        };
        ToolchainChannel::parse(raw)
    }

    fn extract_components(
        source: ToolchainSource,
        table: &dyn TableLike,
    ) -> Option<ToolchainComponents> {
        let profile = table
            .get("profile")
            .and_then(|item| item.as_str())
            .and_then(ToolchainProfile::parse);

        let parsed_names = table.get("components").and_then(|item| {
            let Some(array) = item.as_array() else {
                debug!(
                    file = source.filename(),
                    "rust-toolchain components is not an array, ignoring"
                );
                return None;
            };
            let names: Vec<&str> = array.iter().filter_map(|value| value.as_str()).collect();
            if names.is_empty() && !array.is_empty() {
                debug!(
                    file = source.filename(),
                    "rust-toolchain components array contained no strings, ignoring"
                );
                return None;
            }
            Some(names)
        });

        let mut base = match profile {
            Some(ToolchainProfile::Minimal) => Some(ToolchainComponents::default()),
            Some(ToolchainProfile::Default) => Some(ToolchainComponents {
                clippy: true,
                rustfmt: true,
                rust_src: false,
                rust_analyzer: false,
            }),
            Some(ToolchainProfile::Complete) => Some(ToolchainComponents::recommended()),
            None => None,
        };

        if let Some(names) = parsed_names {
            if names.is_empty() {
                return base;
            }
            let mut components = base.take().unwrap_or_default();
            for name in names {
                components.apply_name(name);
            }
            return Some(components);
        }

        base
    }

    fn parse_legacy_channel(content: &str) -> Option<ToolchainChannel> {
        let non_empty_lines: Vec<&str> = content
            .lines()
            .map(str::trim)
            .filter(|line| !line.is_empty() && !line.starts_with('#'))
            .collect();

        let [line] = non_empty_lines.as_slice() else {
            return None;
        };

        let has_toml_syntax = line.contains(['=', '[', ']', '{', '}', '"', '\'', ','])
            || line.contains(char::is_whitespace);
        if has_toml_syntax {
            return None;
        }

        Some(ToolchainChannel::parse(line))
    }
}

/// The Rust hook detects `Cargo.toml` projects (and optional `rust-toolchain` /
/// `rust-toolchain.toml` settings) and suggests a matching Rust toolchain with
/// native C/C++ build tooling.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct Rust {
    provided_rustc_version: ProvidedVersion,
    toolchain_source: Option<ToolchainSource>,
    requested_components: Option<ToolchainComponents>,
}

impl Rust {
    /// Creates and returns the [Rust] hook if `Cargo.toml` is present in `path`.
    pub async fn new(flox: &Flox, path: &Path) -> Result<Option<Self>> {
        let cargo_toml_path = path.join(CARGO_TOML_FILENAME);
        if !cargo_toml_path.is_file() {
            debug!(
                path = traceable_path(&cargo_toml_path),
                "Cargo.toml not located"
            );
            return Ok(None);
        }
        debug!(
            path = traceable_path(&cargo_toml_path),
            "Cargo.toml located"
        );

        let toolchain = ToolchainConfig::from_dir(path);
        let (channel, toolchain_source, requested_components) = match toolchain {
            Some(config) => (config.channel, Some(config.source), config.components),
            None => (ToolchainChannel::Unspecified, None, None),
        };

        let provided_rustc_version = Self::resolve_rustc_version(flox, channel).await?;

        Ok(Some(Self {
            provided_rustc_version,
            toolchain_source,
            requested_components,
        }))
    }

    async fn resolve_rustc_version(
        flox: &Flox,
        channel: ToolchainChannel,
    ) -> Result<ProvidedVersion> {
        match channel {
            ToolchainChannel::Unspecified | ToolchainChannel::Stable => {
                let compatible = try_find_compatible_package(flox, "rustc", None)
                    .await?
                    .context("Did not find rustc in the catalogs")?;
                Ok(ProvidedVersion::Compatible {
                    requested: None,
                    compatible,
                })
            },
            ToolchainChannel::Version(requested) => {
                if let Some(compatible) =
                    try_find_compatible_package(flox, "rustc", Some(&requested)).await?
                {
                    return Ok(ProvidedVersion::Compatible {
                        requested: Some(requested),
                        compatible,
                    });
                }

                debug!(
                    requested,
                    "rust-toolchain requests rustc version not found in catalog, falling back to default"
                );
                let substitute = try_find_compatible_package(flox, "rustc", None)
                    .await?
                    .context("Did not find rustc in the catalogs")?;
                Ok(ProvidedVersion::Incompatible {
                    requested,
                    substitute,
                })
            },
            ToolchainChannel::Unsupported(requested) => {
                debug!(
                    requested,
                    "rust-toolchain channel is not directly resolvable, falling back to default"
                );
                let substitute = try_find_compatible_package(flox, "rustc", None)
                    .await?
                    .context("Did not find rustc in the catalogs")?;
                Ok(ProvidedVersion::Incompatible {
                    requested,
                    substitute,
                })
            },
        }
    }

    fn components(&self) -> ToolchainComponents {
        self.requested_components
            .unwrap_or_else(ToolchainComponents::recommended)
    }

    fn prompt_summary(&self) -> String {
        let detection = match (&self.provided_rustc_version, self.toolchain_source) {
            (
                ProvidedVersion::Compatible {
                    requested: Some(_),
                    compatible,
                },
                Some(source),
            ) => {
                format!(
                    "Flox detected a Cargo.toml and a {} compatible with rustc {}",
                    source.filename(),
                    compatible.display_version
                )
            },
            (
                ProvidedVersion::Compatible {
                    requested: None, ..
                },
                Some(source),
            ) => {
                format!("Flox detected a Cargo.toml and a {}", source.filename())
            },
            (ProvidedVersion::Compatible { .. }, None) => "Flox detected a Cargo.toml".to_string(),
            (
                ProvidedVersion::Incompatible {
                    requested,
                    substitute,
                },
                Some(source),
            ) => {
                format!(
                    "Flox detected a Cargo.toml and a {} requesting toolchain '{requested}', which Flox cannot provide, but Flox can provide rustc {}",
                    source.filename(),
                    substitute.display_version
                )
            },
            (
                ProvidedVersion::Incompatible {
                    requested,
                    substitute,
                },
                None,
            ) => {
                format!(
                    "Flox detected a Cargo.toml requesting toolchain '{requested}', which Flox cannot provide, but Flox can provide rustc {}",
                    substitute.display_version
                )
            },
        };

        let components = self.components();
        let mut items = vec![format!(
            "* cargo and rustc {}",
            self.provided_rustc_version.display_version()
        )];
        if components.clippy {
            items.push("* clippy".to_string());
        }
        if components.rustfmt {
            items.push("* rustfmt".to_string());
        }
        if components.rust_src {
            items.push("* rust-lib-src (rustPlatform.rustLibSrc)".to_string());
        }
        if components.rust_analyzer {
            items.push("* rust-analyzer".to_string());
        }
        items.push(
            "* Native build tooling (pkg-config, gcc on Linux, clang and libiconv on macOS)"
                .to_string(),
        );

        formatdoc! {"
            {detection}

            Flox can add the following to your environment:
            {}
        ", items.join("\n")}
    }
}

impl InitHook for Rust {
    async fn prompt_user(&mut self, _flox: &Flox, _path: &Path) -> Result<bool> {
        message::plain(self.prompt_summary());

        let message = indoc! {
            "Would you like Flox to apply this suggestion?
            You can always change the environment's manifest with 'flox edit'"
        };

        let dialog = Dialog {
            message,
            help_message: Some(AUTO_SETUP_HINT),
            typed: Select {
                options: ["Yes", "No", "Show suggested modifications"].to_vec(),
            },
        };

        let (mut choice, _) = dialog.clone().raw_prompt()?;
        while choice == 2 {
            message::plain(format_customization(&self.get_init_customization())?);
            (choice, _) = dialog.clone().raw_prompt()?;
        }

        Ok(choice == 0)
    }

    fn get_init_customization(&self) -> InitCustomization {
        let rust_version = match &self.provided_rustc_version {
            ProvidedVersion::Compatible { requested, .. } => requested.clone(),
            ProvidedVersion::Incompatible { .. } => None,
        };
        let components = self.components();

        let mut packages = vec![
            catalog_package("cargo", "cargo", rust_version.clone(), None),
            catalog_package("rustc", "rustc", rust_version, None),
        ];

        // Keep optional toolchain packages in the same default package group without
        // pinning their own versions so catalog resolution aligns them with `rustc`
        // even when nixpkgs package version strings differ (e.g. `rust-lib-src`).
        if components.clippy {
            packages.push(catalog_package("clippy", "clippy", None, None));
        }
        if components.rustfmt {
            packages.push(catalog_package("rustfmt", "rustfmt", None, None));
        }
        if components.rust_src {
            packages.push(catalog_package(
                "rust-lib-src",
                "rustPlatform.rustLibSrc",
                None,
                None,
            ));
        }
        if components.rust_analyzer {
            packages.push(catalog_package(
                "rust-analyzer",
                "rust-analyzer",
                None,
                None,
            ));
        }

        packages.push(catalog_package("pkg-config", "pkg-config", None, None));
        packages.push(catalog_package("gcc", "gcc", None, Some(LINUX_SYSTEMS)));
        packages.push(catalog_package(
            "clang",
            "clang",
            None,
            Some(DARWIN_SYSTEMS),
        ));
        packages.push(catalog_package(
            "libiconv",
            "libiconv",
            None,
            Some(DARWIN_SYSTEMS),
        ));

        InitCustomization {
            packages: Some(packages),
            ..Default::default()
        }
    }
}

fn catalog_package(
    id: &str,
    pkg_path: &str,
    version: Option<String>,
    systems: Option<&[&str]>,
) -> CatalogPackage {
    CatalogPackage {
        id: id.to_string(),
        pkg_path: pkg_path.to_string(),
        version,
        systems: systems.map(|list| list.iter().map(|s| (*s).to_string()).collect()),
        outputs: None,
    }
}

#[cfg(test)]
mod tests {
    use flox_core::features::Features;
    use flox_manifest::raw::DEFAULT_SYSTEMS_STR;
    use flox_rust_sdk::flox::test_helpers::flox_instance;
    use flox_rust_sdk::providers::manifest_init::ManifestInitializer;
    use floxhub_client::FloxhubClient;
    use floxhub_client::client::test_helpers::client_config;
    use httpmock::MockServer;
    use pretty_assertions::assert_eq;
    use serde_json::json;

    use super::*;
    use crate::commands::init::ProvidedPackage;

    fn mock_rustc_found(
        server: &MockServer,
        expected_version: Option<&str>,
        resolved_version: &str,
    ) {
        let expected_version = expected_version.map(str::to_string);
        let resolved_version = resolved_version.to_string();
        server.mock(move |when, then| {
            when.method("POST")
                .path("/api/v1/catalog/resolve")
                .is_true(move |req| {
                    let Ok(json) = serde_json::from_slice::<serde_json::Value>(req.body_ref())
                    else {
                        return false;
                    };
                    let descriptor = &json["items"][0]["descriptors"][0];
                    descriptor["attr_path"] == "rustc"
                        && match &expected_version {
                            Some(ver) => descriptor["version"] == ver.as_str(),
                            None => descriptor.get("version").is_none_or(|v| v.is_null()),
                        }
                });
            then.status(200).json_body(json!({
                "items": [{
                    "name": "rustc",
                    "page": {
                        "page": 1142255,
                        "url": "",
                        "packages": [{
                            "catalog": "nixpkgs",
                            "attr_path": "rustc",
                            "pkg_path": "rustc",
                            "derivation": "/nix/store/dummy-rustc.drv",
                            "name": format!("rustc-{resolved_version}"),
                            "pname": "rustc",
                            "version": resolved_version,
                            "system": "aarch64-darwin",
                            "outputs": [{"name": "out", "store_path": "/nix/store/dummy-rustc"}],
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
                            "install_id": "rustc"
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

    fn mock_rustc_not_found(server: &MockServer, expected_version: &str) {
        let expected_version = expected_version.to_string();
        server.mock(move |when, then| {
            when.method("POST")
                .path("/api/v1/catalog/resolve")
                .is_true(move |req| {
                    let Ok(json) = serde_json::from_slice::<serde_json::Value>(req.body_ref())
                    else {
                        return false;
                    };
                    let descriptor = &json["items"][0]["descriptors"][0];
                    descriptor["attr_path"] == "rustc"
                        && descriptor["version"] == expected_version.as_str()
                });
            then.status(200).json_body(json!({
                "items": [{
                    "name": "rustc",
                    "page": null,
                    "candidate_pages": null,
                    "messages": [{
                        "level": "error",
                        "type": "version_not_found",
                        "message": "No compatible version found.",
                        "context": {}
                    }]
                }]
            }));
        });
    }

    #[tokio::test]
    async fn returns_none_when_cargo_toml_missing() {
        let (flox, temp_dir) = flox_instance();
        fs::write(
            temp_dir.path().join("rust-toolchain.toml"),
            "[toolchain]\nchannel = \"1.80.0\"\n",
        )
        .unwrap();

        let hook = Rust::new(&flox, temp_dir.path()).await.unwrap();
        assert_eq!(hook, None);
    }

    #[tokio::test]
    async fn returns_none_when_cargo_toml_is_directory() {
        let (flox, temp_dir) = flox_instance();
        fs::create_dir_all(temp_dir.path().join("Cargo.toml")).unwrap();

        let hook = Rust::new(&flox, temp_dir.path()).await.unwrap();
        assert_eq!(hook, None);
    }

    #[tokio::test]
    async fn detects_cargo_toml_without_toolchain_file() {
        let (mut flox, temp_dir) = flox_instance();
        let server = MockServer::start_async().await;
        mock_rustc_found(&server, None, "1.84.0");
        flox.floxhub_client = FloxhubClient::new(client_config(&server.base_url())).unwrap();

        fs::write(
            temp_dir.path().join("Cargo.toml"),
            "[package]\nname = \"demo\"\nversion = \"0.1.0\"\n",
        )
        .unwrap();

        let hook = Rust::new(&flox, temp_dir.path()).await.unwrap().unwrap();
        assert_eq!(hook, Rust {
            provided_rustc_version: ProvidedVersion::Compatible {
                requested: None,
                compatible: ProvidedPackage::new("rustc", ["rustc"], "1.84.0"),
            },
            toolchain_source: None,
            requested_components: None,
        });

        let customization = hook.get_init_customization();
        assert_eq!(customization, InitCustomization {
            packages: Some(vec![
                catalog_package("cargo", "cargo", None, None),
                catalog_package("rustc", "rustc", None, None),
                catalog_package("clippy", "clippy", None, None),
                catalog_package("rustfmt", "rustfmt", None, None),
                catalog_package("rust-lib-src", "rustPlatform.rustLibSrc", None, None),
                catalog_package("rust-analyzer", "rust-analyzer", None, None),
                catalog_package("pkg-config", "pkg-config", None, None),
                catalog_package("gcc", "gcc", None, Some(LINUX_SYSTEMS)),
                catalog_package("clang", "clang", None, Some(DARWIN_SYSTEMS)),
                catalog_package("libiconv", "libiconv", None, Some(DARWIN_SYSTEMS)),
            ]),
            ..Default::default()
        });

        let systems = DEFAULT_SYSTEMS_STR.iter().collect::<Vec<_>>();
        ManifestInitializer::new_documented(Features::default(), &systems, &customization)
            .expect("generated manifest must validate");

        assert_eq!(format_customization(&customization).unwrap(), indoc! {r#"
            [install]
            cargo.pkg-path = "cargo"
            rustc.pkg-path = "rustc"
            clippy.pkg-path = "clippy"
            rustfmt.pkg-path = "rustfmt"
            rust-lib-src.pkg-path = "rustPlatform.rustLibSrc"
            rust-analyzer.pkg-path = "rust-analyzer"
            pkg-config.pkg-path = "pkg-config"
            gcc.pkg-path = "gcc"
            gcc.systems = ["aarch64-linux", "x86_64-linux"]
            clang.pkg-path = "clang"
            clang.systems = ["aarch64-darwin"]
            libiconv.pkg-path = "libiconv"
            libiconv.systems = ["aarch64-darwin"]
        "#});
    }

    #[tokio::test]
    async fn detects_rust_toolchain_toml_channel_and_components() {
        let (mut flox, temp_dir) = flox_instance();
        let server = MockServer::start_async().await;
        mock_rustc_found(&server, Some("1.80.0"), "1.80.0");
        flox.floxhub_client = FloxhubClient::new(client_config(&server.base_url())).unwrap();

        fs::write(temp_dir.path().join("Cargo.toml"), "[workspace]\n").unwrap();
        fs::write(temp_dir.path().join("rust-toolchain.toml"), indoc! {r#"
            [toolchain]
            channel = "1.80.0"
            components = ["rustfmt", "clippy"]
            targets = ["wasm32-unknown-unknown"]
        "#})
        .unwrap();

        let hook = Rust::new(&flox, temp_dir.path()).await.unwrap().unwrap();
        assert_eq!(hook, Rust {
            provided_rustc_version: ProvidedVersion::Compatible {
                requested: Some("1.80.0".to_string()),
                compatible: ProvidedPackage::new("rustc", ["rustc"], "1.80.0"),
            },
            toolchain_source: Some(ToolchainSource::RustToolchainToml),
            requested_components: Some(ToolchainComponents {
                clippy: true,
                rustfmt: true,
                rust_src: false,
                rust_analyzer: false,
            }),
        });

        assert_eq!(hook.get_init_customization(), InitCustomization {
            packages: Some(vec![
                catalog_package("cargo", "cargo", Some("1.80.0".to_string()), None),
                catalog_package("rustc", "rustc", Some("1.80.0".to_string()), None),
                catalog_package("clippy", "clippy", None, None),
                catalog_package("rustfmt", "rustfmt", None, None),
                catalog_package("pkg-config", "pkg-config", None, None),
                catalog_package("gcc", "gcc", None, Some(LINUX_SYSTEMS)),
                catalog_package("clang", "clang", None, Some(DARWIN_SYSTEMS)),
                catalog_package("libiconv", "libiconv", None, Some(DARWIN_SYSTEMS)),
            ]),
            ..Default::default()
        });

        assert_eq!(hook.prompt_summary(), indoc! {"
            Flox detected a Cargo.toml and a rust-toolchain.toml compatible with rustc 1.80.0

            Flox can add the following to your environment:
            * cargo and rustc 1.80.0
            * clippy
            * rustfmt
            * Native build tooling (pkg-config, gcc on Linux, clang and libiconv on macOS)
        "});
    }

    #[tokio::test]
    async fn detects_legacy_rust_toolchain_plain_text_and_toml_precedence() {
        let (mut flox, temp_dir) = flox_instance();
        let server = MockServer::start_async().await;
        mock_rustc_found(&server, Some("1.81.0"), "1.81.0");
        mock_rustc_found(&server, Some("1.82.0"), "1.82.0");
        flox.floxhub_client = FloxhubClient::new(client_config(&server.base_url())).unwrap();

        fs::write(temp_dir.path().join("Cargo.toml"), "").unwrap();
        fs::write(
            temp_dir.path().join("rust-toolchain"),
            "1.81.0-x86_64-unknown-linux-gnu\n",
        )
        .unwrap();

        let legacy_hook = Rust::new(&flox, temp_dir.path()).await.unwrap().unwrap();
        assert_eq!(legacy_hook, Rust {
            provided_rustc_version: ProvidedVersion::Compatible {
                requested: Some("1.81.0".to_string()),
                compatible: ProvidedPackage::new("rustc", ["rustc"], "1.81.0"),
            },
            toolchain_source: Some(ToolchainSource::RustToolchain),
            requested_components: None,
        });

        // rust-toolchain.toml takes precedence when both files exist.
        fs::write(
            temp_dir.path().join("rust-toolchain.toml"),
            "[toolchain]\nchannel = \"1.82.0\"\n",
        )
        .unwrap();

        let toml_hook = Rust::new(&flox, temp_dir.path()).await.unwrap().unwrap();
        assert_eq!(toml_hook, Rust {
            provided_rustc_version: ProvidedVersion::Compatible {
                requested: Some("1.82.0".to_string()),
                compatible: ProvidedPackage::new("rustc", ["rustc"], "1.82.0"),
            },
            toolchain_source: Some(ToolchainSource::RustToolchainToml),
            requested_components: None,
        });
    }

    #[tokio::test]
    async fn falls_back_when_requested_channel_unavailable() {
        let (mut flox, temp_dir) = flox_instance();
        let server = MockServer::start_async().await;
        mock_rustc_not_found(&server, "1.50.0");
        mock_rustc_found(&server, None, "1.84.0");
        flox.floxhub_client = FloxhubClient::new(client_config(&server.base_url())).unwrap();

        fs::write(temp_dir.path().join("Cargo.toml"), "").unwrap();
        fs::write(
            temp_dir.path().join("rust-toolchain.toml"),
            "[toolchain]\nchannel = \"1.50.0\"\n",
        )
        .unwrap();

        let hook = Rust::new(&flox, temp_dir.path()).await.unwrap().unwrap();
        assert_eq!(hook, Rust {
            provided_rustc_version: ProvidedVersion::Incompatible {
                requested: "1.50.0".to_string(),
                substitute: ProvidedPackage::new("rustc", ["rustc"], "1.84.0"),
            },
            toolchain_source: Some(ToolchainSource::RustToolchainToml),
            requested_components: None,
        });

        // Unpinned versions when requested version is unavailable.
        let customization = hook.get_init_customization();
        let rustc_pkg = customization
            .packages
            .as_ref()
            .unwrap()
            .iter()
            .find(|p| p.id == "rustc")
            .unwrap();
        assert_eq!(rustc_pkg.version, None);

        assert!(hook.prompt_summary().contains(
            "requesting toolchain '1.50.0', which Flox cannot provide, but Flox can provide rustc 1.84.0"
        ));
    }

    #[tokio::test]
    async fn falls_back_gracefully_on_rust_toolchain_toml_quirks() {
        let (mut flox, temp_dir) = flox_instance();
        let server = MockServer::start_async().await;
        mock_rustc_found(&server, None, "1.84.0");
        flox.floxhub_client = FloxhubClient::new(client_config(&server.base_url())).unwrap();

        fs::write(temp_dir.path().join("Cargo.toml"), "not valid toml {{{").unwrap();

        // 1. Broken TOML syntax in rust-toolchain.toml
        fs::write(
            temp_dir.path().join("rust-toolchain.toml"),
            "[toolchain\nchannel = ",
        )
        .unwrap();
        let hook = Rust::new(&flox, temp_dir.path()).await.unwrap().unwrap();
        assert_eq!(hook, Rust {
            provided_rustc_version: ProvidedVersion::Compatible {
                requested: None,
                compatible: ProvidedPackage::new("rustc", ["rustc"], "1.84.0"),
            },
            toolchain_source: None,
            requested_components: None,
        });

        // 2. Valid TOML with unexpected types (float channel, string components) + BOM
        fs::write(
            temp_dir.path().join("rust-toolchain.toml"),
            "\u{feff}[toolchain]\nchannel = 1.80\ncomponents = \"clippy\"\n",
        )
        .unwrap();
        let hook = Rust::new(&flox, temp_dir.path()).await.unwrap().unwrap();
        assert_eq!(hook, Rust {
            provided_rustc_version: ProvidedVersion::Compatible {
                requested: None,
                compatible: ProvidedPackage::new("rustc", ["rustc"], "1.84.0"),
            },
            toolchain_source: Some(ToolchainSource::RustToolchainToml),
            requested_components: None,
        });

        // 3. Array containing mixed types retains valid string components
        fs::write(
            temp_dir.path().join("rust-toolchain.toml"),
            "[toolchain]\nchannel = \"stable\"\ncomponents = [\"rust-src\", 42]\n",
        )
        .unwrap();
        let hook = Rust::new(&flox, temp_dir.path()).await.unwrap().unwrap();
        assert_eq!(hook, Rust {
            provided_rustc_version: ProvidedVersion::Compatible {
                requested: None,
                compatible: ProvidedPackage::new("rustc", ["rustc"], "1.84.0"),
            },
            toolchain_source: Some(ToolchainSource::RustToolchainToml),
            requested_components: Some(ToolchainComponents {
                clippy: false,
                rustfmt: false,
                rust_src: true,
                rust_analyzer: false,
            }),
        });
    }

    #[tokio::test]
    async fn handles_nightly_channel_and_minimal_profile() {
        let (mut flox, temp_dir) = flox_instance();
        let server = MockServer::start_async().await;
        mock_rustc_found(&server, None, "1.84.0");
        flox.floxhub_client = FloxhubClient::new(client_config(&server.base_url())).unwrap();

        fs::write(temp_dir.path().join("Cargo.toml"), "").unwrap();
        fs::write(temp_dir.path().join("rust-toolchain.toml"), indoc! {r#"
            [toolchain]
            channel = "nightly-2024-05-01"
            profile = "minimal"
        "#})
        .unwrap();

        let hook = Rust::new(&flox, temp_dir.path()).await.unwrap().unwrap();
        assert_eq!(hook, Rust {
            provided_rustc_version: ProvidedVersion::Incompatible {
                requested: "nightly-2024-05-01".to_string(),
                substitute: ProvidedPackage::new("rustc", ["rustc"], "1.84.0"),
            },
            toolchain_source: Some(ToolchainSource::RustToolchainToml),
            requested_components: Some(ToolchainComponents {
                clippy: false,
                rustfmt: false,
                rust_src: false,
                rust_analyzer: false,
            }),
        });

        assert_eq!(hook.get_init_customization(), InitCustomization {
            packages: Some(vec![
                catalog_package("cargo", "cargo", None, None),
                catalog_package("rustc", "rustc", None, None),
                catalog_package("pkg-config", "pkg-config", None, None),
                catalog_package("gcc", "gcc", None, Some(LINUX_SYSTEMS)),
                catalog_package("clang", "clang", None, Some(DARWIN_SYSTEMS)),
                catalog_package("libiconv", "libiconv", None, Some(DARWIN_SYSTEMS)),
            ]),
            ..Default::default()
        });
    }

    #[test]
    fn parses_toolchain_channels() {
        assert_eq!(ToolchainChannel::parse(""), ToolchainChannel::Unspecified);
        assert_eq!(ToolchainChannel::parse("stable"), ToolchainChannel::Stable);
        assert_eq!(
            ToolchainChannel::parse("stable-aarch64-apple-darwin"),
            ToolchainChannel::Stable
        );
        assert_eq!(
            ToolchainChannel::parse("1.80.0"),
            ToolchainChannel::Version("1.80.0".to_string())
        );
        assert_eq!(
            ToolchainChannel::parse("1.80"),
            ToolchainChannel::Version("1.80".to_string())
        );
        assert_eq!(
            ToolchainChannel::parse("1.80.0-aarch64-apple-darwin"),
            ToolchainChannel::Version("1.80.0".to_string())
        );
        assert_eq!(
            ToolchainChannel::parse("1.80.0-beta.1"),
            ToolchainChannel::Unsupported("1.80.0-beta.1".to_string())
        );
        assert_eq!(
            ToolchainChannel::parse("nightly-2024-05-01"),
            ToolchainChannel::Unsupported("nightly-2024-05-01".to_string())
        );
        assert_eq!(
            ToolchainChannel::parse("stable-2024-05-02"),
            ToolchainChannel::Unsupported("stable-2024-05-02".to_string())
        );
    }
}
