//! Catalog interaction types.
//!
//! These types represent the domain model for catalog operations,
//! wrapping the auto-generated API types with richer semantics.

use std::collections::HashMap;
use std::fmt::Display;
use std::num::NonZeroU8;

use catalog_api_v1::types as api_types;
use serde::{Deserialize, Serialize};
use thiserror::Error;
use tracing::debug;
use url::Url;

use crate::DEFAULT_STABILITY;
use crate::error::FloxhubClientError;

// ---------------------------------------------------------------------------
// Result / pagination types (from models/search.rs)
// ---------------------------------------------------------------------------

pub type SearchLimit = Option<NonZeroU8>;
pub type ResultCount = Option<u64>;

/// Generic paginated result container.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ResultsPage<T> {
    pub results: Vec<T>,
    pub count: ResultCount,
}

pub use api_types::PackageInfoSearch as SearchResult;
pub type SearchResults = ResultsPage<SearchResult>;

pub use api_types::{
    BuildCoordinate,
    DeprecationInfo,
    DeprecationKind,
    PackageOutput,
    PackageOutputs,
    PackageVersionInfo as PackageBuild,
};

/// The builds the catalog lists for one pkg-path.
///
/// Unlike a search, the catalog reports a deprecation once for the whole
/// pkg-path rather than per build, so it sits beside the builds.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PackageDetails {
    pub results: Vec<PackageBuild>,
    pub count: ResultCount,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deprecation: Option<DeprecationInfo>,
}

// Build-inputs lookup (lockless catalog locking, ECO-93). Re-exported so
// consumers (e.g. nef-lock-catalog) depend only on floxhub-client.
pub use api_types::{
    BuildInputsLookupRequest,
    BuildInputsLookupResponse,
    DeepOverridesItemItem,
    GroupResult,
    LockedGitSource,
    LockedInputEntry,
    LookupGroup,
    ReferencePoint,
    ReferencesItem,
    UnresolvableEntry,
    UnresolvableLeaf,
};
// Command lookup. Unlike search, by-command is unpaginated, so the generated
// result type is already the whole answer and needs no `ResultsPage` wrapper.
pub use api_types::{ByCommandResult, CommandProvider};
// ---------------------------------------------------------------------------
// Package descriptors
// ---------------------------------------------------------------------------
/// Just an alias until the auto-generated PackageDescriptor diverges from what
/// we need.
pub use api_types::{
    PackageDescriptor,
    PackageSystem,
    ResolvedPackageDescriptor as PackageResolutionInfo,
};

#[derive(Debug, PartialEq, Clone)]
pub struct PackageGroup {
    pub name: String,
    pub descriptors: Vec<PackageDescriptor>,
    /// The catalog stability to resolve the group against, from the
    /// manifest's `pkg-groups.<name>.stability`. When `None`, `resolve()`
    /// falls back to the client-level pin on `FloxhubClientConfig`.
    pub stability: Option<String>,
}

impl TryFrom<PackageGroup> for api_types::PackageGroup {
    type Error = FloxhubClientError;

    fn try_from(package_group: PackageGroup) -> Result<Self, FloxhubClientError> {
        Ok(Self {
            descriptors: package_group.descriptors,
            name: package_group.name,
            stability: package_group.stability,
        })
    }
}

// ---------------------------------------------------------------------------
// Type aliases for API types used in trait signatures
// ---------------------------------------------------------------------------

// ---------------------------------------------------------------------------
// Resolution messages
// ---------------------------------------------------------------------------
pub use api_types::{
    BuildType,
    CatalogStoreConfig,
    CatalogStoreConfigNixCopy,
    CatalogStoreConfigPublisher,
    CheckBuildRequest,
    CheckBuildResponse,
    LockedBaseCatalogUrl,
    MessageLevel,
    NarInfo,
    NarInfos,
    PackageBuildResponse,
    PackageBuildWithNarInfo as UserBuildPublish,
    PackageDerivation as UserDerivationInfo,
    PublishInfoResponseCatalog as PublishResponse,
    PublishWarning,
    RegisteredSource,
    StoreInfo,
    StoreInfoRequest,
    StoreInfoResponse,
    StorepathStatusResponse,
};

/// Give callers a stable view of the published build without exposing the
/// generated response. An absent warning list is treated as empty.
#[derive(Debug, Clone, PartialEq)]
pub struct PublishReceipt {
    pub warnings: Vec<PublishWarning>,
    pub build_coordinate: BuildCoordinate,
    /// Whether the build's source is its base catalog, which shows only the
    /// base part of the coordinate.
    pub source_is_base_catalog: bool,
}

impl From<PackageBuildResponse> for PublishReceipt {
    fn from(value: PackageBuildResponse) -> Self {
        Self {
            warnings: value.warnings,
            build_coordinate: value.build_coordinate,
            source_is_base_catalog: value.source_is_base_catalog,
        }
    }
}

/// A build that check-build reported as already published. The server sets
/// every field but `version` on such an answer; the generated response
/// leaves them optional only because a miss carries none of them.
#[derive(Debug, Clone, PartialEq)]
pub struct AlreadyPublishedBuild {
    pub build_coordinate: BuildCoordinate,
    /// Whether the build's source is its base catalog, which shows only the
    /// base part of the coordinate.
    pub source_is_base_catalog: bool,
    pub version: Option<String>,
    pub published_at: chrono::DateTime<chrono::Utc>,
    pub source_rev: String,
}

impl TryFrom<CheckBuildResponse> for AlreadyPublishedBuild {
    type Error = FloxhubClientError;

    fn try_from(value: CheckBuildResponse) -> Result<Self, Self::Error> {
        match (
            value.build_coordinate,
            value.source_is_base_catalog,
            value.published_at,
            value.source_rev,
        ) {
            (
                Some(build_coordinate),
                Some(source_is_base_catalog),
                Some(published_at),
                Some(source_rev),
            ) => Ok(Self {
                build_coordinate,
                source_is_base_catalog,
                version: value.version,
                published_at,
                source_rev,
            }),
            (build_coordinate, source_is_base_catalog, published_at, source_rev) => {
                let missing: Vec<&str> = [
                    ("build_coordinate", build_coordinate.is_none()),
                    ("source_is_base_catalog", source_is_base_catalog.is_none()),
                    ("published_at", published_at.is_none()),
                    ("source_rev", source_rev.is_none()),
                ]
                .into_iter()
                .filter_map(|(field, is_missing)| is_missing.then_some(field))
                .collect();
                debug!(?missing, "check-build hit is missing fields");
                Err(FloxhubClientError::IncompleteAlreadyPublished)
            },
        }
    }
}

/// The content of a generic message.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct MsgGeneral {
    pub level: MessageLevel,
    pub msg: String,
}

/// The stability a pkg-group resolved at, and the stabilities that have a
/// build the package would accept.
///
/// Catalogs that don't report this leave it out of a message.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct StabilityAvailability {
    pub stability: String,
    /// Strictest first. Empty when no stability has such a build.
    pub available: Vec<String>,
}

/// A message indicating a package attr_path has no build at any stability.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct MsgAttrPathNotFoundNotInCatalog {
    pub level: MessageLevel,
    pub msg: String,
    pub attr_path: String,
    pub install_id: String,
}

/// A message indicating a package attr_path has builds, but only at
/// stabilities other than the one its pkg-group resolved at.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct MsgAttrPathNotFoundNotOnCurrentStability {
    pub level: MessageLevel,
    pub msg: String,
    pub attr_path: String,
    pub install_id: String,
    pub stability_availability: StabilityAvailability,
}

/// A message indicating no build of a package on `system` satisfies its
/// version constraint.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct MsgVersionNotFound {
    pub level: MessageLevel,
    pub msg: String,
    pub attr_path: String,
    pub install_id: String,
    pub system: String,
    pub stability_availability: Option<StabilityAvailability>,
}

/// A message indicating no single page contains a package for all requested
/// systems.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct MsgAttrPathNotFoundSystemsNotOnSamePage {
    pub level: MessageLevel,
    pub msg: String,
    pub attr_path: String,
    pub install_id: String,
    pub system_groupings: String,
}

/// A message indicating an attr_path is not found for all requested systems.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct MsgAttrPathNotFoundNotFoundForAllSystems {
    pub level: MessageLevel,
    pub msg: String,
    pub attr_path: String,
    pub install_id: String,
    pub valid_systems: Vec<String>,
}

/// A message indicating version constraints are too tight.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct MsgConstraintsTooTight {
    pub level: MessageLevel,
    pub msg: String,
}

/// A (yet) unknown message type.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct MsgUnknown {
    pub msg_type: String,
    pub level: MessageLevel,
    pub msg: String,
    pub context: HashMap<String, String>,
}

/// The kinds of resolution messages we can receive.
///
/// Constructed from [`ResolutionMessageGeneral`] by matching on `type_` and
/// interpreting the `context` field.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub enum ResolutionMessage {
    General(MsgGeneral),
    AttrPathNotFoundNotInCatalog(MsgAttrPathNotFoundNotInCatalog),
    AttrPathNotFoundNotOnCurrentStability(MsgAttrPathNotFoundNotOnCurrentStability),
    AttrPathNotFoundSystemsNotOnSamePage(MsgAttrPathNotFoundSystemsNotOnSamePage),
    AttrPathNotFoundNotFoundForAllSystems(MsgAttrPathNotFoundNotFoundForAllSystems),
    VersionNotFound(MsgVersionNotFound),
    ConstraintsTooTight(MsgConstraintsTooTight),
    Unknown(MsgUnknown),
}

impl ResolutionMessage {
    pub fn msg(&self) -> &str {
        match self {
            ResolutionMessage::General(msg) => &msg.msg,
            ResolutionMessage::AttrPathNotFoundNotInCatalog(msg) => &msg.msg,
            ResolutionMessage::AttrPathNotFoundNotOnCurrentStability(msg) => &msg.msg,
            ResolutionMessage::AttrPathNotFoundSystemsNotOnSamePage(msg) => &msg.msg,
            ResolutionMessage::AttrPathNotFoundNotFoundForAllSystems(msg) => &msg.msg,
            ResolutionMessage::VersionNotFound(msg) => &msg.msg,
            ResolutionMessage::ConstraintsTooTight(msg) => &msg.msg,
            ResolutionMessage::Unknown(msg) => &msg.msg,
        }
    }

    pub fn level(&self) -> MessageLevel {
        match self {
            ResolutionMessage::General(msg) => msg.level,
            ResolutionMessage::AttrPathNotFoundNotInCatalog(msg) => msg.level,
            ResolutionMessage::AttrPathNotFoundNotOnCurrentStability(msg) => msg.level,
            ResolutionMessage::AttrPathNotFoundSystemsNotOnSamePage(msg) => msg.level,
            ResolutionMessage::AttrPathNotFoundNotFoundForAllSystems(msg) => msg.level,
            ResolutionMessage::VersionNotFound(msg) => msg.level,
            ResolutionMessage::ConstraintsTooTight(msg) => msg.level,
            ResolutionMessage::Unknown(msg) => msg.level,
        }
    }

    fn attr_path_from_context(context: &HashMap<String, String>) -> String {
        context
            .get("attr_path")
            .cloned()
            .unwrap_or("default_attr_path".into())
    }

    fn valid_systems_from_context(context: &HashMap<String, String>) -> Vec<String> {
        let Some(valid_systems_string) = context.get("valid_systems") else {
            return Vec::new();
        };
        valid_systems_string
            .split(',')
            .filter(|s| !s.is_empty())
            .map(|s| s.to_string())
            .collect()
    }

    /// Present only when the catalog sent both `stability` and
    /// `available_stabilities`, the latter comma-separated.
    fn stability_availability_from_context(
        context: &HashMap<String, String>,
    ) -> Option<StabilityAvailability> {
        let stability = context.get("stability")?;
        let available = context.get("available_stabilities")?;
        Some(StabilityAvailability {
            stability: stability.clone(),
            available: available
                .split(',')
                .filter(|s| !s.is_empty())
                .map(|s| s.to_string())
                .collect(),
        })
    }

    fn install_id_from_context(context: &HashMap<String, String>) -> String {
        context
            .get("install_id")
            .map(|s| s.to_string())
            .unwrap_or("default_install_id".to_string())
    }
}

impl From<api_types::ResolutionMessageGeneral> for ResolutionMessage {
    fn from(r_msg: api_types::ResolutionMessageGeneral) -> Self {
        match r_msg.type_ {
            api_types::MessageType::General => ResolutionMessage::General(MsgGeneral {
                level: r_msg.level,
                msg: r_msg.message,
            }),
            api_types::MessageType::ResolutionTrace => ResolutionMessage::General(MsgGeneral {
                level: MessageLevel::Trace,
                msg: r_msg.message,
            }),
            api_types::MessageType::AttrPathNotFoundNotInCatalog => {
                ResolutionMessage::AttrPathNotFoundNotInCatalog(MsgAttrPathNotFoundNotInCatalog {
                    level: r_msg.level,
                    msg: r_msg.message,
                    attr_path: Self::attr_path_from_context(&r_msg.context),
                    install_id: Self::install_id_from_context(&r_msg.context),
                })
            },
            api_types::MessageType::AttrPathNotFoundNotOnCurrentStability => {
                let attr_path = Self::attr_path_from_context(&r_msg.context);
                let install_id = Self::install_id_from_context(&r_msg.context);
                match Self::stability_availability_from_context(&r_msg.context) {
                    Some(stability_availability) => {
                        ResolutionMessage::AttrPathNotFoundNotOnCurrentStability(
                            MsgAttrPathNotFoundNotOnCurrentStability {
                                level: r_msg.level,
                                msg: r_msg.message,
                                attr_path,
                                install_id,
                                stability_availability,
                            },
                        )
                    },
                    // Without the stabilities there's nothing to suggest, so
                    // treat it as the package not being found.
                    None => ResolutionMessage::AttrPathNotFoundNotInCatalog(
                        MsgAttrPathNotFoundNotInCatalog {
                            level: r_msg.level,
                            msg: r_msg.message,
                            attr_path,
                            install_id,
                        },
                    ),
                }
            },
            api_types::MessageType::VersionNotFound => {
                ResolutionMessage::VersionNotFound(MsgVersionNotFound {
                    level: r_msg.level,
                    msg: r_msg.message,
                    attr_path: Self::attr_path_from_context(&r_msg.context),
                    install_id: Self::install_id_from_context(&r_msg.context),
                    system: r_msg.context.get("system").cloned().unwrap_or_default(),
                    stability_availability: Self::stability_availability_from_context(
                        &r_msg.context,
                    ),
                })
            },
            api_types::MessageType::AttrPathNotFoundSystemsNotOnSamePage => {
                ResolutionMessage::AttrPathNotFoundSystemsNotOnSamePage(
                    MsgAttrPathNotFoundSystemsNotOnSamePage {
                        level: r_msg.level,
                        msg: r_msg.message,
                        attr_path: Self::attr_path_from_context(&r_msg.context),
                        install_id: Self::install_id_from_context(&r_msg.context),
                        system_groupings: r_msg
                            .context
                            .get("system_groupings")
                            .cloned()
                            .unwrap_or("default_system_groupings".to_string()),
                    },
                )
            },
            api_types::MessageType::AttrPathNotFoundNotFoundForAllSystems => {
                ResolutionMessage::AttrPathNotFoundNotFoundForAllSystems(
                    MsgAttrPathNotFoundNotFoundForAllSystems {
                        level: r_msg.level,
                        msg: r_msg.message,
                        attr_path: Self::attr_path_from_context(&r_msg.context),
                        install_id: Self::install_id_from_context(&r_msg.context),
                        valid_systems: Self::valid_systems_from_context(&r_msg.context),
                    },
                )
            },
            api_types::MessageType::ConstraintsTooTight => {
                ResolutionMessage::ConstraintsTooTight(MsgConstraintsTooTight {
                    level: r_msg.level,
                    msg: r_msg.message,
                })
            },
            api_types::MessageType::Unknown(message_type) => {
                ResolutionMessage::Unknown(MsgUnknown {
                    msg_type: message_type,
                    level: r_msg.level,
                    msg: r_msg.message,
                    context: r_msg.context,
                })
            },
        }
    }
}

// ---------------------------------------------------------------------------
// Resolved package groups and catalog pages
// ---------------------------------------------------------------------------

/// A resolved package group.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ResolvedPackageGroup {
    pub msgs: Vec<ResolutionMessage>,
    pub name: String,
    pub page: Option<CatalogPage>,
    /// Pages other than [`Self::page`], newest first, that the catalog was
    /// asked to return with `resolve_with_candidate_pages`.
    ///
    /// Empty when none were asked for or the catalog sent none.
    #[serde(default)]
    pub candidate_pages: Vec<CatalogPage>,
}

impl ResolvedPackageGroup {
    pub fn packages(&self) -> impl Iterator<Item = PackageResolutionInfo> {
        if let Some(page) = &self.page {
            page.packages.clone().unwrap_or_default().into_iter()
        } else {
            vec![].into_iter()
        }
    }
}

impl From<api_types::ResolvedPackageGroup> for ResolvedPackageGroup {
    fn from(resolved_package_group: api_types::ResolvedPackageGroup) -> Self {
        Self {
            name: resolved_package_group.name,
            page: resolved_package_group.page.map(CatalogPage::from),
            candidate_pages: resolved_package_group
                .candidate_pages
                .unwrap_or_default()
                .into_iter()
                .map(CatalogPage::from)
                .collect(),
            msgs: resolved_package_group
                .messages
                .into_iter()
                .map(|msg| msg.into())
                .collect::<Vec<_>>(),
        }
    }
}

/// Packages from a single revision of the catalog.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct CatalogPage {
    pub complete: bool,
    pub packages: Option<Vec<PackageResolutionInfo>>,
    pub page: i64,
    pub url: String,
    pub msgs: Vec<ResolutionMessage>,
}

impl From<api_types::CatalogPage> for CatalogPage {
    fn from(catalog_page: api_types::CatalogPage) -> Self {
        Self {
            complete: catalog_page.complete,
            packages: catalog_page.packages,
            page: catalog_page.page,
            url: catalog_page.url,
            msgs: catalog_page
                .messages
                .into_iter()
                .map(|msg| msg.into())
                .collect::<Vec<_>>(),
        }
    }
}

// ---------------------------------------------------------------------------
// Base catalog info
// ---------------------------------------------------------------------------

pub use api_types::{PageInfo, StabilityInfo};

#[derive(Debug, Error)]
#[error(transparent)]
pub struct BaseCatalogUrlError(pub(crate) url::ParseError);

/// Fetchers supported for catalog nixpkgs sources.
#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum CatalogFlakeFetcher {
    #[default]
    Git,
    Github,
    Gitlab,
}

/// A base catalog url as tracked by the catalog server.
///
/// Used to associate expression builds with a catalog page and derive a nix
/// flakeref. The url acts as a key, so we store it as a raw string to avoid
/// escaping changes from [`Url`] parsing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BaseCatalogUrl(String);

impl BaseCatalogUrl {
    pub fn as_flake_ref(&self, fetcher: CatalogFlakeFetcher) -> Result<Url, BaseCatalogUrlError> {
        let scheme = match fetcher {
            CatalogFlakeFetcher::Git => {
                let mut url =
                    Url::parse(&format!("git+{}", self.0)).map_err(BaseCatalogUrlError)?;
                url.query_pairs_mut().append_pair("shallow", "1");
                return Ok(url);
            },
            CatalogFlakeFetcher::Github => "github",
            CatalogFlakeFetcher::Gitlab => "gitlab",
        };
        let origin = Url::parse(&self.0).map_err(BaseCatalogUrlError)?;
        let path = origin.path().trim_matches('/').trim_end_matches(".git");
        let (namespace, repo) = path.rsplit_once('/').unwrap_or(("", path));
        // Nix decodes the URL path before splitting owner/repo. Encode subgroup
        // slashes twice so the first decode leaves %2F inside the owner component.
        // https://github.com/NixOS/nix/issues/6435
        let namespace = namespace.replace('/', "%252F");
        let mut flake_ref =
            Url::parse(&format!("{scheme}:{namespace}/{repo}")).map_err(BaseCatalogUrlError)?;
        // Native forge fetchers accept either rev or ref. Prefer the pinned revision.
        let has_revision = origin.query_pairs().any(|(key, _)| key == "rev");
        // Carry only query parameters shared with native forge references.
        flake_ref
            .query_pairs_mut()
            .extend_pairs(origin.query_pairs().filter(|(key, _)| {
                matches!(key.as_ref(), "rev" | "dir" | "narHash") || (key == "ref" && !has_revision)
            }));
        // host()/host_str() omit an explicit port.
        flake_ref.query_pairs_mut().append_pair(
            "host",
            &origin[url::Position::BeforeHost..url::Position::AfterPort],
        );
        Ok(flake_ref)
    }

    pub fn rev(&self) -> Option<String> {
        Url::parse(&self.0)
            .ok()?
            .query_pairs()
            .find(|(k, _)| k == "rev")
            .map(|(_, v)| v.into_owned())
    }
}

impl From<String> for BaseCatalogUrl {
    fn from(value: String) -> Self {
        BaseCatalogUrl(value)
    }
}

impl From<&str> for BaseCatalogUrl {
    fn from(value: &str) -> Self {
        BaseCatalogUrl(value.to_owned())
    }
}

impl Display for BaseCatalogUrl {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        Display::fmt(&self.0, f)
    }
}

#[derive(Debug, Clone, PartialEq, derive_more::From, Serialize, Deserialize)]
pub struct BaseCatalogInfo(api_types::BaseCatalogInfo);

impl BaseCatalogInfo {
    /// Return the url for the newest page with the given stability.
    pub fn url_for_latest_page_with_stability(&self, stability: &str) -> Option<BaseCatalogUrl> {
        let page_info = self.0.scraped_pages.iter().find(|page| {
            page.stability_tags
                .iter()
                .any(|page_stability| page_stability == stability)
        })?;

        let url = BaseCatalogUrl::from(format!(
            "{base_url}?rev={rev}",
            base_url = self.0.base_url,
            rev = page_info.rev
        ));

        Some(url)
    }

    /// Return a url for the "default" stability.
    pub fn url_for_latest_page_with_default_stability(&self) -> Option<BaseCatalogUrl> {
        self.url_for_latest_page_with_stability(DEFAULT_STABILITY)
    }

    /// Return the names of available stabilities.
    pub fn available_stabilities(&self) -> Vec<&str> {
        self.0
            .stabilities
            .iter()
            .map(|stability_info| &*stability_info.name)
            .collect()
    }

    /// Create a mock BaseCatalogInfo for testing.
    #[cfg(feature = "tests")]
    pub fn new_mock() -> Self {
        api_types::BaseCatalogInfo {
            base_url: "https://mock.flox.dev".parse().unwrap(),
            scraped_pages: [
                api_types::PageInfo {
                    rev: "".into(),
                    rev_count: 3,
                    stability_tags: ["not-default".into()].to_vec(),
                },
                api_types::PageInfo {
                    rev: "".into(),
                    rev_count: 2,
                    stability_tags: [DEFAULT_STABILITY.into(), "not-default".into()].to_vec(),
                },
            ]
            .to_vec(),
            stabilities: [
                api_types::StabilityInfo {
                    name: DEFAULT_STABILITY.into(),
                    ref_: DEFAULT_STABILITY.into(),
                },
                api_types::StabilityInfo {
                    name: "not-default".into(),
                    ref_: "not-default".into(),
                },
            ]
            .to_vec(),
        }
        .into()
    }
}

#[cfg(test)]
mod tests {
    use catalog_api_v1::types as api_types;

    use super::*;

    /// A local fixture with two pages that share the "not-default" stability
    /// tag but have *distinct*, non-empty revs. The distinct revs let the
    /// first-match-wins ordering assertion observe which page was selected,
    /// and make every URL assertion below exercise a real rev value.
    fn two_page_fixture() -> BaseCatalogInfo {
        api_types::BaseCatalogInfo {
            base_url: "https://fixture.flox.dev".parse().unwrap(),
            scraped_pages: [
                api_types::PageInfo {
                    rev: "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa1".into(),
                    rev_count: 10,
                    stability_tags: ["not-default".into()].to_vec(),
                },
                api_types::PageInfo {
                    rev: "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb2".into(),
                    rev_count: 5,
                    stability_tags: [DEFAULT_STABILITY.into(), "not-default".into()].to_vec(),
                },
            ]
            .to_vec(),
            stabilities: [
                api_types::StabilityInfo {
                    name: DEFAULT_STABILITY.into(),
                    ref_: DEFAULT_STABILITY.into(),
                },
                api_types::StabilityInfo {
                    name: "not-default".into(),
                    ref_: "not-default".into(),
                },
            ]
            .to_vec(),
        }
        .into()
    }

    /// A stability present on a page returns `Some` with a URL of the form
    /// `{base_url}?rev={rev}` carrying that page's rev.
    #[test]
    fn url_for_latest_page_with_stability_returns_some_for_known_stability() {
        let info = two_page_fixture();

        // "not-default" first appears on page0.
        let url = info.url_for_latest_page_with_stability("not-default");
        assert_eq!(
            url,
            Some(BaseCatalogUrl::from(
                "https://fixture.flox.dev?rev=aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa1"
            ))
        );
    }

    /// The default stability selects the page tagged with it.
    #[test]
    fn url_for_latest_page_with_default_stability_returns_page_with_stable_tag() {
        let info = two_page_fixture();

        // page1 carries the default stability.
        let url = info.url_for_latest_page_with_default_stability();
        assert_eq!(
            url,
            Some(BaseCatalogUrl::from(
                "https://fixture.flox.dev?rev=bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb2"
            ))
        );
    }

    /// A stability that does not appear on any page returns `None`.
    #[test]
    fn url_for_latest_page_with_stability_returns_none_for_missing_stability() {
        let info = two_page_fixture();

        let url = info.url_for_latest_page_with_stability("does-not-exist");
        assert_eq!(url, None);
    }

    /// First-match-wins: when a stability tag appears on both pages, the URL
    /// from the *first* page in `scraped_pages` order is returned.
    #[test]
    fn url_for_latest_page_with_stability_first_match_wins() {
        let info = two_page_fixture();

        // "not-default" appears on both pages; page0 must win.
        let url = info
            .url_for_latest_page_with_stability("not-default")
            .expect("should find not-default");

        let expected = BaseCatalogUrl::from(
            "https://fixture.flox.dev?rev=aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa1",
        );
        assert_eq!(url, expected, "first page in scraped_pages order must win");

        // Confirm page1's rev is NOT selected.
        assert_ne!(
            url,
            BaseCatalogUrl::from(
                "https://fixture.flox.dev?rev=bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb2"
            )
        );
    }

    /// `available_stabilities` returns the names from the `stabilities` list.
    #[test]
    fn available_stabilities_returns_expected_names() {
        let info = two_page_fixture();

        let mut stabilities = info.available_stabilities();
        stabilities.sort_unstable();

        assert_eq!(stabilities, vec!["not-default", DEFAULT_STABILITY]);
    }

    #[test]
    fn base_catalog_url_rev_extracts_rev() {
        let url = BaseCatalogUrl::from(
            "https://github.com/NixOS/nixpkgs?rev=4d2650789dfa690b56eb541754c06b624fe2ea03",
        );
        assert_eq!(
            url.rev().as_deref(),
            Some("4d2650789dfa690b56eb541754c06b624fe2ea03")
        );
    }

    #[test]
    fn base_catalog_url_rev_handles_additional_params() {
        let url = BaseCatalogUrl::from("https://github.com/NixOS/nixpkgs?rev=abc123&foo=bar");
        assert_eq!(url.rev().as_deref(), Some("abc123"));
    }

    #[test]
    fn base_catalog_url_rev_returns_none_without_rev() {
        let url = BaseCatalogUrl::from("https://github.com/NixOS/nixpkgs");
        assert_eq!(url.rev(), None);
    }

    #[test]
    fn base_catalog_url_rev_handles_non_first_param() {
        let url = BaseCatalogUrl::from("https://github.com/NixOS/nixpkgs?ref=main&rev=abc123");
        assert_eq!(url.rev().as_deref(), Some("abc123"));
    }

    #[test]
    fn base_catalog_url_rev_decodes_percent_encoded() {
        let url = BaseCatalogUrl::from("https://github.com/NixOS/nixpkgs?rev=abc%2Fdef");
        assert_eq!(url.rev().as_deref(), Some("abc/def"));
    }

    #[test]
    fn base_catalog_url_rev_returns_none_for_malformed_url() {
        let url = BaseCatalogUrl::from("not a url");
        assert_eq!(url.rev(), None);
    }

    #[test]
    fn extracts_valid_systems_from_context() {
        let context = [(
            "valid_systems".to_string(),
            "aarch64-darwin,x86_64-linux".to_string(),
        )]
        .into();
        let systems = ResolutionMessage::valid_systems_from_context(&context);
        assert_eq!(systems, vec![
            "aarch64-darwin".to_string(),
            "x86_64-linux".to_string()
        ]);
    }

    #[test]
    fn extracts_valid_systems_from_context_with_suffix_comma() {
        let context = [("valid_systems".to_string(), "aarch64-darwin,".to_string())].into();
        let systems = ResolutionMessage::valid_systems_from_context(&context);
        assert_eq!(systems, vec!["aarch64-darwin".to_string()]);
    }

    #[test]
    fn extracts_valid_systems_from_context_if_empty() {
        let context = [("valid_systems".to_string(), "".to_string())].into();
        let systems = ResolutionMessage::valid_systems_from_context(&context);
        assert_eq!(systems, Vec::<String>::new());
    }

    #[test]
    fn as_flake_ref_with_query_string_appends_ampersand() {
        let url = BaseCatalogUrl::from("https://github.com/flox/nixpkgs?rev=abc123");
        let flake_ref = url
            .as_flake_ref(CatalogFlakeFetcher::Git)
            .expect("should parse");
        assert_eq!(
            flake_ref.as_str(),
            "git+https://github.com/flox/nixpkgs?rev=abc123&shallow=1"
        );
    }

    #[test]
    fn as_flake_ref_plain_https_no_query_appends_question_mark() {
        let url = BaseCatalogUrl::from("https://github.com/NixOS/nixpkgs");
        let flake_ref = url
            .as_flake_ref(CatalogFlakeFetcher::Git)
            .expect("should parse");
        assert_eq!(
            flake_ref.as_str(),
            "git+https://github.com/NixOS/nixpkgs?shallow=1"
        );
    }

    #[test]
    fn as_flake_ref_uses_gitlab_subgroups() {
        let url = BaseCatalogUrl::from(
            "https://gitlab.example.org/group/subgroup/nixpkgs.git?rev=abc123",
        );
        assert_eq!(
            url.as_flake_ref(CatalogFlakeFetcher::Gitlab)
                .unwrap()
                .as_str(),
            "gitlab:group%252Fsubgroup/nixpkgs?rev=abc123&host=gitlab.example.org"
        );
    }

    #[test]
    fn as_flake_ref_preserves_the_forge_port() {
        let url = BaseCatalogUrl::from("https://gitlab.example.org:8443/group/repo?rev=abc123");
        assert_eq!(
            url.as_flake_ref(CatalogFlakeFetcher::Gitlab)
                .unwrap()
                .as_str(),
            "gitlab:group/repo?rev=abc123&host=gitlab.example.org%3A8443"
        );
    }

    #[test]
    fn as_flake_ref_drops_git_only_query_parameters() {
        let url = BaseCatalogUrl::from(
            "https://gitlab.example.org/group/repo?rev=abc123&ref=stable&shallow=1&submodules=1&allRefs=1&dir=pkgs&narHash=sha256-example",
        );
        assert_eq!(
            url.as_flake_ref(CatalogFlakeFetcher::Gitlab)
                .unwrap()
                .as_str(),
            "gitlab:group/repo?rev=abc123&dir=pkgs&narHash=sha256-example&host=gitlab.example.org"
        );
    }

    fn make_package_group() -> PackageGroup {
        PackageGroup {
            name: "toplevel".to_string(),
            descriptors: vec![],
            stability: None,
        }
    }

    /// Regression guard: `TryFrom` must not read
    /// `_FLOX_RESOLVE_STABILITY` even when it is set, now that the read
    /// site lives on `FloxhubClientConfig`.
    #[test]
    fn package_group_convert_ignores_stability_env_var() {
        temp_env::with_var(crate::FLOX_RESOLVE_STABILITY_VAR, Some("lts"), || {
            let api_group: api_types::PackageGroup = make_package_group().try_into().unwrap();
            assert_eq!(api_group, api_types::PackageGroup {
                descriptors: vec![],
                name: "toplevel".to_string(),
                stability: None,
            });
        });
    }

    /// A catalog message of type `attr_path_not_found.systems_not_on_same_page`
    /// parses to [ResolutionMessage::AttrPathNotFoundSystemsNotOnSamePage],
    /// carrying the system groupings from its context.
    #[test]
    fn systems_not_on_same_page_message_parses() {
        let message: api_types::ResolutionMessageGeneral = serde_json::from_str(
            r#"{
                "level": "error",
                "type": "attr_path_not_found.systems_not_on_same_page",
                "message": "The package 'python311Packages.torchvision-bin' is not found for all requested systems on the same page, consider package groups with the following system groupings: (aarch64-linux), (x86_64-darwin), (aarch64-linux,x86_64-darwin), (aarch64-darwin,aarch64-linux,x86_64-darwin).",
                "context": {
                    "attr_path": "python311Packages.torchvision-bin",
                    "install_id": "torchvision-bin",
                    "system_groupings": "(aarch64-linux), (x86_64-darwin), (aarch64-linux,x86_64-darwin), (aarch64-darwin,aarch64-linux,x86_64-darwin)"
                }
            }"#,
        )
        .unwrap();

        assert_eq!(
            ResolutionMessage::from(message),
            ResolutionMessage::AttrPathNotFoundSystemsNotOnSamePage(
                MsgAttrPathNotFoundSystemsNotOnSamePage {
                    level: MessageLevel::Error,
                    msg: "The package 'python311Packages.torchvision-bin' is not found for all requested systems on the same page, consider package groups with the following system groupings: (aarch64-linux), (x86_64-darwin), (aarch64-linux,x86_64-darwin), (aarch64-darwin,aarch64-linux,x86_64-darwin).".to_string(),
                    attr_path: "python311Packages.torchvision-bin".to_string(),
                    install_id: "torchvision-bin".to_string(),
                    system_groupings: "(aarch64-linux), (x86_64-darwin), (aarch64-linux,x86_64-darwin), (aarch64-darwin,aarch64-linux,x86_64-darwin)"
                        .to_string(),
                }
            )
        );
    }
}
