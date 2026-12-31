//! FloxhubClient: shared catalog + factory SDK client.
//!
//! [`FloxhubClient`] fronts both the catalog and factory surfaces of FloxHub.
//! Both generated inner clients (`catalog_api_v1::Client` and
//! `factory_api_v1::Client`) share a single reqwest connection pool, a single
//! auth pre-request hook, and (when configured) a single record/replay
//! [`MockGuard`]. This means authentication, Sentry trace headers, timeouts,
//! and mock recording are wired once and apply to all outgoing requests
//! regardless of which API surface they target.

use std::cmp::min;
use std::collections::{BTreeMap, HashMap};
use std::fmt::Debug;
use std::future::{Future, ready};
use std::num::NonZeroU32;
use std::str::FromStr;
use std::sync::Arc;
use std::time::Duration;

use async_stream::try_stream;
use catalog_api_v1::types::{self as api_types};
use catalog_api_v1::{Client as CatalogApiClient, Error as APIError, RequestHooks};
use factory_api_v1::Client as FactoryApiClient;
use futures::stream::Stream;
use futures::{StreamExt, TryStreamExt};
use reqwest::StatusCode;
use reqwest::header::{self, HeaderMap};
use tracing::{debug, instrument};
use url::Url;

use crate::MapApiErrorExt;
use crate::accounts::AccountsApiClient;
use crate::auth::AuthContext;
use crate::config::FloxhubClientConfig;
use crate::error::{
    ByCommandError,
    FloxhubClientError,
    ResolveAuthError,
    ResolveError,
    SearchError,
    VersionsError,
};
use crate::mock::MockGuard;
use crate::types::*;

#[cfg(any(test, feature = "tests"))]
pub const EMPTY_SEARCH_RESPONSE: &api_types::PackageSearchResult =
    &api_types::PackageSearchResult {
        items: vec![],
        total_count: 0,
    };

/// What a 200 from `/info/systems` says about the realm's default systems.
#[derive(Debug, Clone, PartialEq)]
pub enum DefaultSystemsAnswer {
    /// The names flagged `default`, as sent. May be empty.
    Names(Vec<String>),
    /// `registered_systems` but no `systems`: a server older than the field.
    RegisteredOnly(Vec<String>),
    /// `systems` isn't a list of entries with a `name` and a `default`.
    UnreadableSystems,
}

/// Classify a 200 body the generated `SystemsResult` rejected, or `None` if it
/// isn't a systems answer.
///
/// The generated type also requires `registered_systems` and `deprecated`,
/// which the default doesn't need.
fn answer_from_unparsed(body: &[u8]) -> Option<DefaultSystemsAnswer> {
    #[derive(serde::Deserialize)]
    struct Row {
        name: String,
        default: bool,
    }

    let serde_json::Value::Object(mut fields) = serde_json::from_slice(body).ok()? else {
        return None;
    };
    let Some(systems) = fields.remove("systems") else {
        let registered = fields.remove("registered_systems")?;
        return serde_json::from_value(registered)
            .ok()
            .map(DefaultSystemsAnswer::RegisteredOnly);
    };
    Some(match serde_json::from_value::<Vec<Row>>(systems) {
        Ok(rows) => DefaultSystemsAnswer::Names(
            rows.into_iter()
                .filter(|row| row.default)
                .map(|row| row.name)
                .collect(),
        ),
        Err(_) => DefaultSystemsAnswer::UnreadableSystems,
    })
}

/// A client for the FloxHub catalog and factory service APIs.
///
/// Wraps both generated API clients (`catalog_api_v1::Client` and
/// `factory_api_v1::Client`) and handles:
/// - HTTP client construction with shared connection pool and timeouts
/// - Bearer token / Kerberos authentication via a shared pre-request hook
/// - Mock server recording/replay for testing (single guard covers both APIs)
///
/// The `base_url` / [`FloxhubClientConfig`] field fronts both the catalog
/// and factory surfaces; both inner clients target the same effective URL.
pub struct FloxhubClient {
    /// Catalog inner client.
    pub(crate) catalog: CatalogApiClient,
    /// Factory inner client, sharing the same reqwest client and auth hook.
    pub(crate) factory: FactoryApiClient,
    /// Accounts inner client (hand-written), sharing the same reqwest client.
    pub(crate) accounts: AccountsApiClient,
    config: FloxhubClientConfig,

    _mock_guard: Option<MockGuard>,
}

impl Debug for FloxhubClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FloxhubClient")
            .field("base_url", &self.config.base_url)
            .finish_non_exhaustive()
    }
}

impl FloxhubClient {
    /// Create a new client fronting both the catalog and factory surfaces.
    ///
    /// The reqwest connection pool, auth hook, and (when configured) the
    /// record/replay [`MockGuard`] are built once and shared by both inner
    /// clients. `reqwest::Client` clones share the underlying pool, so there
    /// is no double connection overhead.
    pub fn new(config: FloxhubClientConfig) -> Result<Self, FloxhubClientError> {
        // One MockGuard covers both surfaces.
        let mock_guard = MockGuard::new(&config);
        let effective_url = match mock_guard {
            Some(ref mock) => mock.url(),
            None => config.base_url.clone(),
        };

        // Build the shared auth closure once; wrap it in each crate's
        // RequestHooks. The Arc clone is cheap — both hooks share the closure.
        let pre_request = build_pre_request_hook(config.auth_context.clone());
        let catalog_hooks = RequestHooks {
            pre_request: Arc::clone(&pre_request),
        };
        let factory_hooks = factory_api_v1::RequestHooks {
            pre_request: Arc::clone(&pre_request),
        };

        // One reqwest::Client for both inner clients. Clones share the pool.
        let http_client = build_http_client(
            &config.extra_headers,
            config.user_agent.as_deref(),
            &config.base_url,
        )
        .map_err(FloxhubClientError::Other)?;

        let catalog =
            CatalogApiClient::new_with_client(&effective_url, http_client.clone(), catalog_hooks);
        let factory =
            FactoryApiClient::new_with_client(&effective_url, http_client.clone(), factory_hooks);
        let accounts = AccountsApiClient::new_with_client(&effective_url, http_client);

        Ok(Self {
            catalog,
            factory,
            accounts,
            config,
            _mock_guard: mock_guard,
        })
    }

    /// Access the underlying accounts API client for making requests.
    pub fn accounts(&self) -> &AccountsApiClient {
        &self.accounts
    }

    /// Access the underlying catalog API client for making requests.
    pub fn api(&self) -> &CatalogApiClient {
        &self.catalog
    }

    /// The realm's default systems from `/info/systems`, including names this
    /// client doesn't know.
    #[instrument(skip_all)]
    pub async fn get_default_systems(&self) -> Result<DefaultSystemsAnswer, FloxhubClientError> {
        let err = match self
            .catalog
            .get_systems_api_v1_catalog_info_systems_get()
            .await
        {
            Ok(res) => {
                let names = res
                    .into_inner()
                    .systems
                    .into_iter()
                    .filter(|system| system.default)
                    .map(|system| system.name)
                    .collect();
                return Ok(DefaultSystemsAnswer::Names(names));
            },
            Err(err) => err,
        };
        if let APIError::InvalidResponsePayload(body, _) = &err
            && let Some(answer) = answer_from_unparsed(body)
        {
            return Ok(answer);
        }
        Err(err).map_api_error().await
    }

    /// Get the configured base URL.
    pub fn base_url(&self) -> &str {
        &self.config.base_url
    }

    /// Clear mock recording state if in recording mode.
    ///
    /// Useful in tests where setup operations should not be captured.
    pub fn reset_recording(&mut self) {
        if let Some(ref mut guard) = self._mock_guard {
            guard.reset_recording();
        }
    }

    /// Configure JSON field names to remove from recorded request bodies.
    ///
    /// Any request body that is valid JSON and contains any of the given keys
    /// (at any nesting depth) will have those keys removed in the saved YAML
    /// file, and the matcher switched from exact `body` to
    /// `json_body_includes` (subset matching via
    /// `assert-json-diff::CompareMode::Inclusive`).  Replay therefore accepts
    /// any value for those fields, which makes recordings stable across
    /// machines when the fields vary per build (e.g. `registrationTime`,
    /// `deriver`).
    ///
    /// Only takes effect in `Record` mode; no-op in `Replay`/`None`.
    pub fn set_record_body_redact_keys(&mut self, keys: Vec<String>) {
        if let Some(ref mut guard) = self._mock_guard {
            guard.set_body_redact_keys(keys);
        }
    }

    /// Update the client configuration and recreate the client.
    pub fn update_config(
        &mut self,
        update: impl FnOnce(&mut FloxhubClientConfig),
    ) -> Result<(), FloxhubClientError> {
        let mut modified_config = self.config.clone();
        update(&mut modified_config);
        *self = Self::new(modified_config)?;
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// Catalog trait
// ---------------------------------------------------------------------------

const RESPONSE_PAGE_SIZE: NonZeroU32 = NonZeroU32::new(1000).unwrap();

/// Query describing a build to check for prior recording/publication via
/// [`CatalogClientTrait::check_build_already_recorded`].
///
/// Check the target package against its selected v2 closure and identity.
/// The ref and directory must describe the target, not one of its inputs
/// (see flox/floxhub#2609).
#[derive(Debug, Clone, Copy)]
pub struct CheckBuildQuery<'a> {
    pub catalog_name: &'a str,
    pub package_name: &'a str,
    pub source_url: &'a Url,
    pub source_rev: &'a str,
    pub nixpkgs_rev: &'a str,
    pub system: api_types::PackageSystem,
    pub locked_inputs: &'a BTreeMap<String, api_types::LockedInputEntry>,
    /// Forwarded, uninterpreted, from the caller's process environment.
    /// `None` for an ordinary `flox publish`.
    pub factory_run_token: Option<&'a str>,
    /// This package's selected root keys, identical to publish's roots.
    pub direct_inputs: &'a [String],
    /// The target's full upstream ref, e.g.
    /// `refs/heads/main`; publish records this as `UserBuildPublish.ref_`.
    pub source_ref: &'a str,
    /// Repository-relative path to `.flox`, e.g. `.flox` or `nested/.flox`;
    /// publish records this as
    /// `UserBuildPublish.dot_flox_dir`.
    pub dot_flox_dir: &'a str,
}

/// The complete catalog API interface.
///
/// This trait enables alternate implementations:
/// - **HTTP** (current): REST calls to FloxHub catalog API via [`FloxhubClient`]
/// - **Mock** (SDK tests): Canned responses without HTTP
/// - **Direct** (future): FloxHub server calls catalog logic in-process
#[allow(async_fn_in_trait)]
pub trait CatalogClientTrait {
    /// Resolve a list of [`PackageGroup`]s into [`ResolvedPackageGroup`]s.
    async fn resolve(
        &self,
        package_groups: Vec<PackageGroup>,
    ) -> Result<Vec<ResolvedPackageGroup>, ResolveError> {
        self.resolve_with_candidate_pages(package_groups, 0).await
    }

    /// Like [`Self::resolve`], additionally asking the catalog for up to
    /// `candidate_pages` pages of each group other than the one it resolved
    /// to, newest first, in [`ResolvedPackageGroup::candidate_pages`].
    ///
    /// Asking makes the catalog evaluate every page of the group, which it
    /// otherwise stops doing at the first complete one.
    /// A catalog that doesn't send the pages leaves the field empty.
    async fn resolve_with_candidate_pages(
        &self,
        package_groups: Vec<PackageGroup>,
        candidate_pages: u32,
    ) -> Result<Vec<ResolvedPackageGroup>, ResolveError>;

    /// Search for packages matching a search term, showing a spinner.
    async fn search_with_spinner(
        &self,
        search_term: impl AsRef<str> + Send + Sync,
        system: api_types::PackageSystem,
        limit: SearchLimit,
    ) -> Result<SearchResults, SearchError> {
        self.search(search_term, system, limit).await
    }

    /// Search for packages matching a search term.
    async fn search(
        &self,
        search_term: impl AsRef<str> + Send + Sync,
        system: api_types::PackageSystem,
        limit: SearchLimit,
    ) -> Result<SearchResults, SearchError>;

    /// Find packages that provide a named command.
    ///
    /// `limit` controls how many providers are returned:
    /// - `Some(n)` fetches a single page of at most `n` providers
    ///   (cheap; total_count is still the full catalog total).
    /// - `None` pages through the full result set and returns all providers.
    async fn by_command(
        &self,
        command_name: impl AsRef<str> + Send + Sync,
        system: api_types::PackageSystem,
        limit: Option<NonZeroU32>,
    ) -> Result<ByCommandResult, ByCommandError>;

    /// Get all versions of an attr_path.
    async fn package_versions(
        &self,
        attr_path: impl AsRef<str> + Send + Sync,
    ) -> Result<PackageDetails, VersionsError>;

    /// Get publish info for a package.
    async fn publish_info(
        &self,
        catalog_name: impl AsRef<str> + Send + Sync,
        package_name: impl AsRef<str> + Send + Sync,
    ) -> Result<PublishResponse, FloxhubClientError>;

    /// Look up and lock build inputs for one or more grouped reference sets in
    /// a single batched request (POST /build-inputs/lookup).
    async fn build_inputs_lookup(
        &self,
        request: BuildInputsLookupRequest,
    ) -> Result<BuildInputsLookupResponse, FloxhubClientError>;

    /// Create a package within a user catalog.
    async fn create_package(
        &self,
        catalog_name: impl AsRef<str> + Send + Sync,
        package_name: impl AsRef<str> + Send + Sync,
        original_url: impl AsRef<str> + Send + Sync,
    ) -> Result<(), FloxhubClientError>;

    /// Archive a package in a user catalog, recording an optional reason and
    /// replacement.
    ///
    /// Returns whether the package changed, which it does not when it was
    /// already archived with the same reason and replacement.
    async fn archive_package(
        &self,
        catalog_name: impl AsRef<str> + Send + Sync,
        package_name: impl AsRef<str> + Send + Sync,
        reason: Option<String>,
        replacement: Option<String>,
    ) -> Result<bool, FloxhubClientError>;

    /// Unarchive a package in a user catalog.
    ///
    /// Returns whether the package changed, which it does not when it was
    /// not archived.
    async fn unarchive_package(
        &self,
        catalog_name: impl AsRef<str> + Send + Sync,
        package_name: impl AsRef<str> + Send + Sync,
    ) -> Result<bool, FloxhubClientError>;

    /// Publish a build of a user package.
    ///
    /// Returns a [`PublishReceipt`] carrying any warnings the server
    /// returned.
    async fn publish_build(
        &self,
        catalog_name: impl AsRef<str> + Send + Sync,
        package_name: impl AsRef<str> + Send + Sync,
        build_info: &UserBuildPublish,
    ) -> Result<PublishReceipt, FloxhubClientError>;

    /// Get store info for a list of derivations.
    async fn get_store_info(
        &self,
        derivations: Vec<String>,
    ) -> Result<HashMap<String, Vec<StoreInfo>>, FloxhubClientError>;

    /// Checks whether the provided store paths have been successfully
    /// published.
    async fn is_publish_complete(&self, store_paths: &[String])
    -> Result<bool, FloxhubClientError>;

    /// Get information about the base catalog and available stabilities.
    async fn get_base_catalog_info(&self) -> Result<BaseCatalogInfo, FloxhubClientError>;

    /// Query the catalog to check whether a build matching the given source
    /// tuple (source URL, source rev, nixpkgs rev, system, package name, and
    /// direct closure inputs) has already been recorded/published.
    ///
    /// Callers must always provide the direct catalog inputs. An empty map
    /// means the build has no catalog dependencies and serialises as `{}` on
    /// the wire. Optionality at the generated request type level exists only
    /// for old-CLI compatibility and does not apply here.
    ///
    /// Returns provenance data (source rev date, rev) in `CheckBuildResponse`
    /// when `already_published` is true. Used for dedup pre-check before
    /// uploading/publishing.
    async fn check_build_already_recorded(
        &self,
        query: CheckBuildQuery<'_>,
    ) -> Result<CheckBuildResponse, FloxhubClientError>;
}

// ---------------------------------------------------------------------------
// CatalogClientTrait implementation for FloxhubClient
// ---------------------------------------------------------------------------

impl CatalogClientTrait for FloxhubClient {
    #[instrument(skip_all, fields(progress = "Resolving packages from catalog"))]
    async fn resolve_with_candidate_pages(
        &self,
        package_groups: Vec<PackageGroup>,
        candidate_pages: u32,
    ) -> Result<Vec<ResolvedPackageGroup>, ResolveError> {
        tracing::debug!(n_groups = package_groups.len(), "resolving package groups");

        let package_groups = api_types::PackageGroups {
            items: package_groups
                .into_iter()
                .map(TryInto::try_into)
                .collect::<Result<Vec<api_types::PackageGroup>, _>>()?
                .into_iter()
                .map(|mut group| {
                    // Fall back to the client's stability pin when a group
                    // doesn't carry its own value. A group's own value, from
                    // the manifest's `pkg-groups`, always wins over the
                    // config default, which is test/regen-only — see
                    // `FloxhubClientConfig::stability`.
                    group.stability = group.stability.or_else(|| self.config.stability.clone());
                    group
                })
                .collect(),
        };

        let response = self
            .catalog
            .resolve_api_v1_catalog_resolve_post(
                (candidate_pages > 0).then_some(i64::from(candidate_pages)),
                &package_groups,
            )
            .await
            .map_api_error()
            .await
            .map_err(|err| match err {
                FloxhubClientError::APIError(api)
                    if api.status() == Some(StatusCode::UNAUTHORIZED) =>
                {
                    ResolveError::Auth(classify_unauthorized_resolve(
                        api,
                        &self.config.auth_context,
                    ))
                },
                err => ResolveError::from(err),
            })?;

        let api_resolved_package_groups = response.into_inner();

        let resolved_package_groups = api_resolved_package_groups
            .items
            .into_iter()
            .map(ResolvedPackageGroup::from)
            .collect::<Vec<_>>();

        tracing::debug!(
            n_groups = resolved_package_groups.len(),
            "received resolved package groups"
        );

        Ok(resolved_package_groups)
    }

    #[instrument(skip_all, fields(
        search_term = %search_term.as_ref(),
        progress = format!("Searching for packages matching '{}' in catalog", search_term.as_ref())))]
    async fn search_with_spinner(
        &self,
        search_term: impl AsRef<str> + Send + Sync,
        system: api_types::PackageSystem,
        limit: SearchLimit,
    ) -> Result<SearchResults, SearchError> {
        self.search(search_term, system, limit).await
    }

    async fn search(
        &self,
        search_term: impl AsRef<str> + Send + Sync,
        system: api_types::PackageSystem,
        limit: SearchLimit,
    ) -> Result<SearchResults, SearchError> {
        tracing::debug!(
            search_term = search_term.as_ref().to_string(),
            ?system,
            ?limit,
            "sending search request"
        );
        let search_term = search_term.as_ref();

        let page_size = min(
            limit
                .map(Into::<NonZeroU32>::into)
                .unwrap_or(RESPONSE_PAGE_SIZE),
            RESPONSE_PAGE_SIZE,
        );
        let stream = make_depaging_stream(
            |page_number, page_size| async move {
                let response = self
                    .catalog
                    .search_api_v1_catalog_search_get(
                        None,
                        Some(page_number),
                        Some(page_size),
                        Some(
                            &api_types::SearchTerm::from_str(search_term)
                                .map_err(SearchError::InvalidSearchTerm)?,
                        ),
                        // No client-facing sort option exists yet; omitting
                        // preserves the server's relevance-ranked default.
                        None,
                        system,
                    )
                    .await
                    .map_api_error()
                    .await?;

                let packages = response.into_inner();

                Ok::<_, SearchError>((packages.total_count, packages.items))
            },
            page_size,
        );

        let (count, results) = collect_search_results(stream, limit).await?;
        let search_results = SearchResults { results, count };

        Ok(search_results)
    }

    async fn by_command(
        &self,
        command_name: impl AsRef<str> + Send + Sync,
        system: api_types::PackageSystem,
        limit: Option<NonZeroU32>,
    ) -> Result<ByCommandResult, ByCommandError> {
        tracing::debug!(
            command_name = command_name.as_ref().to_string(),
            ?system,
            ?limit,
            "sending by-command request"
        );
        let command_name = api_types::Name::from_str(command_name.as_ref())
            .map_err(ByCommandError::InvalidCommandName)?;

        match limit {
            Some(page_size) => {
                let response = self
                    .catalog
                    .by_command_api_v1_catalog_by_command_get(
                        &command_name,
                        Some(0),
                        Some(page_size.get() as u64),
                        system,
                    )
                    .await
                    .map_api_error()
                    .await?;
                Ok(response.into_inner())
            },
            None => {
                // Collect all providers across pages.
                let page_size = RESPONSE_PAGE_SIZE.get() as u64;
                // Fetch the first page to initialise the stable fields.
                let first = self
                    .catalog
                    .by_command_api_v1_catalog_by_command_get(
                        &command_name,
                        Some(0),
                        Some(page_size),
                        system,
                    )
                    .await
                    .map_api_error()
                    .await?
                    .into_inner();
                let listing_known = first.listing_known;
                let command_name_str = first.command_name;
                let total_count = first.total_count;
                let mut all_providers = first.providers;
                // Fetch subsequent pages until we have all providers.
                let mut page = 1u64;
                while (all_providers.len() as i64) < total_count {
                    let next = self
                        .catalog
                        .by_command_api_v1_catalog_by_command_get(
                            &command_name,
                            Some(page),
                            Some(page_size),
                            system,
                        )
                        .await
                        .map_api_error()
                        .await?
                        .into_inner();
                    let page_len = next.providers.len();
                    all_providers.extend(next.providers);
                    if page_len < page_size as usize {
                        break;
                    }
                    page += 1;
                }
                Ok(ByCommandResult {
                    command_name: command_name_str,
                    listing_known,
                    providers: all_providers,
                    total_count,
                })
            },
        }
    }

    async fn package_versions(
        &self,
        attr_path: impl AsRef<str> + Send + Sync,
    ) -> Result<PackageDetails, VersionsError> {
        let attr_path = attr_path.as_ref();
        // The deprecation belongs to the pkg-path, not to a page: the server
        // takes it from the first row before paginating
        // (catalog_server/db/catalog_db.py, `show_packages`), so the first
        // page's is enough.
        let deprecation = std::sync::Mutex::new(None);
        let deprecation_ref = &deprecation;
        let stream = make_depaging_stream(
            |page_number, page_size| async move {
                let response = self
                    .catalog
                    .packages_api_v1_catalog_packages_attr_path_get(
                        attr_path,
                        Some(page_number),
                        Some(page_size),
                    )
                    .await
                    .map_api_error()
                    .await
                    .map_err(|e| match e {
                        FloxhubClientError::APIError(APIError::ErrorResponse(response))
                            if response.status() == StatusCode::NOT_FOUND =>
                        {
                            VersionsError::NotFound
                        },
                        other => other.into(),
                    })?;

                let packages = response.into_inner();
                if page_number == 0 {
                    *deprecation_ref.lock().expect("deprecation lock poisoned") =
                        packages.deprecation;
                }

                Ok::<_, VersionsError>((packages.total_count, packages.items))
            },
            RESPONSE_PAGE_SIZE,
        );

        let (count, results) = collect_search_results(stream, None).await?;
        let search_results = PackageDetails {
            results,
            count,
            deprecation: deprecation.into_inner().expect("deprecation lock poisoned"),
        };

        Ok(search_results)
    }

    async fn build_inputs_lookup(
        &self,
        request: BuildInputsLookupRequest,
    ) -> Result<BuildInputsLookupResponse, FloxhubClientError> {
        tracing::debug!(n_groups = request.groups.len(), "looking up build inputs");

        // NOTE: unlike sibling catalog endpoints, the generated lookup endpoint
        // is typed with `HttpValidationError` (the default 422 envelope) rather
        // than the shared `ErrorResponse`, so the `map_api_error` machinery does
        // not apply. Map to a string error for now; richer token/4xx handling
        // lands with the lock binary in ECO-94. (Likely wants a backend schema
        // fix to declare `ErrorResponse` like the other endpoints.)
        let response = self
            .catalog
            .lookup_api_v1_catalog_build_inputs_lookup_post(&request)
            .await
            .map_err(|err| FloxhubClientError::Other(err.to_string()))?;

        Ok(response.into_inner())
    }

    async fn publish_info(
        &self,
        catalog_name: impl AsRef<str> + Send + Sync,
        package_name: impl AsRef<str> + Send + Sync,
    ) -> Result<PublishResponse, FloxhubClientError> {
        let catalog = str_to_catalog_name(catalog_name)?;
        let package = str_to_package_name(package_name)?;
        let body = api_types::PublishInfoRequest(serde_json::Map::new());
        self.catalog
            .publish_request_api_v1_catalog_catalogs_catalog_name_packages_package_name_publish_info_post(
                &catalog, &package, &body,
            )
            .await
            .map_api_error()
            .await
            .map(|resp| resp.into_inner())
    }

    async fn create_package(
        &self,
        catalog_name: impl AsRef<str> + Send + Sync,
        package_name: impl AsRef<str> + Send + Sync,
        original_url: impl AsRef<str> + Send + Sync,
    ) -> Result<(), FloxhubClientError> {
        let body = api_types::UserPackageCreate {
            original_url: Some(original_url.as_ref().to_string()),
        };
        let catalog = str_to_catalog_name(&catalog_name)?;
        let package = str_to_package_name(&package_name)?;
        self.catalog
            .create_catalog_package_api_v1_catalog_catalogs_catalog_name_packages_post(
                &catalog, &package, &body,
            )
            .await
            .map_api_error()
            .await?;

        debug!("successfully created package");
        Ok(())
    }

    async fn archive_package(
        &self,
        catalog_name: impl AsRef<str> + Send + Sync,
        package_name: impl AsRef<str> + Send + Sync,
        reason: Option<String>,
        replacement: Option<String>,
    ) -> Result<bool, FloxhubClientError> {
        let catalog = str_to_catalog_name(catalog_name)?;
        let package = str_to_package_name(package_name)?;
        let invalid = |field: &str, err: api_types::error::ConversionError| {
            FloxhubClientError::APIError(APIError::InvalidRequest(format!(
                "{field} does not meet API requirements: {err}."
            )))
        };
        let body = api_types::ArchiveRequest {
            message: reason
                .map(api_types::Message::try_from)
                .transpose()
                .map_err(|err| invalid("reason", err))?,
            replacement: replacement
                .map(api_types::Replacement::try_from)
                .transpose()
                .map_err(|err| invalid("replacement", err))?,
        };
        let response = self
            .catalog
            .archive_catalog_package_api_v1_catalog_catalogs_catalog_name_packages_package_name_archive_put(
                &catalog,
                &package,
                Some(&body),
            )
            .await
            .map_api_error()
            .await?;
        Ok(response.into_inner().changed)
    }

    async fn unarchive_package(
        &self,
        catalog_name: impl AsRef<str> + Send + Sync,
        package_name: impl AsRef<str> + Send + Sync,
    ) -> Result<bool, FloxhubClientError> {
        let catalog = str_to_catalog_name(catalog_name)?;
        let package = str_to_package_name(package_name)?;
        let response = self
            .catalog
            .unarchive_catalog_package_api_v1_catalog_catalogs_catalog_name_packages_package_name_archive_delete(
                &catalog,
                &package,
            )
            .await
            .map_api_error()
            .await?;
        Ok(response.into_inner().changed)
    }

    async fn publish_build(
        &self,
        catalog_name: impl AsRef<str> + Send + Sync,
        package_name: impl AsRef<str> + Send + Sync,
        build_info: &UserBuildPublish,
    ) -> Result<PublishReceipt, FloxhubClientError> {
        let catalog = str_to_catalog_name(catalog_name)?;
        let package = str_to_package_name(package_name)?;
        let response = self.catalog
            .create_package_build_api_v1_catalog_catalogs_catalog_name_packages_package_name_builds_post(
                &catalog, &package, build_info,
            )
            .await
            .map_api_error()
            .await
            .map_err(FloxhubClientError::classify_publish_error)?;
        Ok(response.into_inner().into())
    }

    async fn get_store_info(
        &self,
        derivations: Vec<String>,
    ) -> Result<HashMap<String, Vec<StoreInfo>>, FloxhubClientError> {
        let body = StoreInfoRequest {
            outpaths: derivations.iter().map(|s| s.to_string()).collect(),
        };
        let response = self
            .catalog
            .get_store_info_api_v1_catalog_store_post(&body)
            .await
            .map_api_error()
            .await?;
        let store_info = response.into_inner();
        Ok(store_info.items)
    }

    async fn is_publish_complete(
        &self,
        store_paths: &[String],
    ) -> Result<bool, FloxhubClientError> {
        let req = StoreInfoRequest {
            outpaths: store_paths.to_vec(),
        };
        let statuses = self
            .catalog
            .get_storepath_status_api_v1_catalog_store_status_post(&req)
            .await
            .map_api_error()
            .await?;
        let all_narinfo_available = statuses.items.values().all(|storepath_statuses_for_drv| {
            storepath_statuses_for_drv
                .iter()
                .all(|status| status.narinfo_known)
        });
        Ok(all_narinfo_available)
    }

    #[instrument(skip_all)]
    async fn get_base_catalog_info(&self) -> Result<BaseCatalogInfo, FloxhubClientError> {
        self.catalog
            .get_base_catalog_api_v1_catalog_info_base_catalog_get()
            .await
            .map_api_error()
            .await
            .map(|res| res.into_inner().into())
    }

    async fn check_build_already_recorded(
        &self,
        query: CheckBuildQuery<'_>,
    ) -> Result<CheckBuildResponse, FloxhubClientError> {
        let catalog = str_to_catalog_name(query.catalog_name)?;
        let package = str_to_package_name(query.package_name)?;
        // Keep the public query ordered for deterministic projections; only
        // the generated wire request needs the server's HashMap.
        let body = api_types::CheckBuildRequest {
            factory_run_token: query.factory_run_token.map(str::to_string),
            source_url: query.source_url.to_string(),
            source_rev: query.source_rev.to_string(),
            nixpkgs_rev: query.nixpkgs_rev.to_string(),
            system: query.system,
            locked_inputs: Some(query.locked_inputs.clone().into_iter().collect()),
            direct_inputs: Some(query.direct_inputs.to_vec()),
            source_ref: Some(query.source_ref.to_string()),
            dot_flox_dir: Some(query.dot_flox_dir.to_string()),
        };
        self.catalog
            .check_build_api_v1_catalog_catalogs_catalog_name_packages_package_name_check_build_post(
                &catalog,
                &package,
                &body,
            )
            .await
            .map_api_error()
            .await
            .map(|resp| resp.into_inner())
    }
}

// ---------------------------------------------------------------------------
// Helper functions
// ---------------------------------------------------------------------------

/// Converts a catalog name to a semantic type with API format validation.
pub fn str_to_catalog_name(
    name: impl AsRef<str>,
) -> Result<api_types::CatalogName, FloxhubClientError> {
    api_types::CatalogName::from_str(name.as_ref()).map_err(|_e| {
        FloxhubClientError::APIError(APIError::InvalidRequest(format!(
            "catalog name '{}' does not meet API requirements.",
            name.as_ref()
        )))
    })
}

/// Converts a package name to a semantic type with API format validation.
pub fn str_to_package_name(
    name: impl AsRef<str>,
) -> Result<api_types::PackageName, FloxhubClientError> {
    api_types::PackageName::from_str(name.as_ref()).map_err(|_e| {
        FloxhubClientError::APIError(APIError::InvalidRequest(format!(
            "package name '{}' does not meet API requirements.",
            name.as_ref()
        )))
    })
}

/// Shown in place of the `detail` of a 401 from `/resolve` that carries none.
/// Catalog-server always sends one, so these only guard against an empty
/// configured message.
const AUTH_REQUIRED_FALLBACK: &str = "Authentication is required to resolve packages.";
const AUTH_REJECTED_FALLBACK: &str = "the login is invalid, expired, or revoked.";

/// Classify a 401 from `/resolve`. The status alone means "log in", "your
/// login expired" and "your login was rejected"; the credential the request
/// carried tells them apart. The `detail` is never inspected, only shown: the
/// catalog decides what a logged-out user reads, and explains why it rejected
/// a login. An expired login gets the CLI's own message, since the catalog
/// answers it like an anonymous request.
fn classify_unauthorized_resolve(
    api: APIError<api_types::ErrorResponse>,
    auth_context: &AuthContext,
) -> ResolveAuthError {
    // Checked first: an expired JWT also counts as unauthenticated.
    if auth_context.is_expired() {
        return ResolveAuthError::Expired;
    }
    let detail = match api {
        APIError::ErrorResponse(response) => response.into_inner().detail,
        _ => String::new(),
    };
    let detail = (!detail.trim().is_empty()).then_some(detail);
    if !auth_context.is_unauthenticated() {
        return ResolveAuthError::Rejected {
            detail: detail.unwrap_or_else(|| AUTH_REJECTED_FALLBACK.to_string()),
        };
    }
    ResolveAuthError::Required {
        detail: detail.unwrap_or_else(|| AUTH_REQUIRED_FALLBACK.to_string()),
    }
}

/// Collects a stream of results into a container, returning the total count.
async fn collect_search_results<T, E>(
    stream: impl Stream<Item = Result<StreamItem<T>, E>>,
    limit: SearchLimit,
) -> Result<(ResultCount, Vec<T>), E> {
    let mut count = None;
    let actual_limit = if let Some(checked_limit) = limit {
        checked_limit.get() as usize
    } else {
        usize::MAX
    };
    let results = stream
        .try_filter_map(|item| {
            let new_item = match item {
                StreamItem::TotalCount(total) => {
                    count = Some(total);
                    None
                },
                StreamItem::Result(res) => Some(res),
            };
            ready(Ok(new_item))
        })
        .take(actual_limit)
        .try_collect::<Vec<_>>()
        .await?;
    Ok((count, results))
}

/// Collects all results from a stream, returning the total count and all items.
pub(crate) async fn collect_all_results<T, E>(
    stream: impl Stream<Item = Result<StreamItem<T>, E>>,
) -> Result<(ResultCount, Vec<T>), E> {
    let mut count = None;
    let results = stream
        .try_filter_map(|item| {
            let new_item = match item {
                StreamItem::TotalCount(total) => {
                    count = Some(total);
                    None
                },
                StreamItem::Result(res) => Some(res),
            };
            ready(Ok(new_item))
        })
        .try_collect::<Vec<T>>()
        .await?;

    Ok((count, results))
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) enum StreamItem<T> {
    TotalCount(u64),
    Result(T),
}

impl<T> From<T> for StreamItem<T> {
    fn from(value: T) -> Self {
        Self::Result(value)
    }
}

/// Create a depaging stream from a page-fetching function.
///
/// Takes a function that returns `(total_count, items)` for a given page, and
/// yields `TotalCount` once followed by all `Result` items across pages.
pub(crate) fn make_depaging_stream<T, E, Fut>(
    generator: impl Fn(u64, u64) -> Fut,
    page_size: NonZeroU32,
) -> impl Stream<Item = Result<StreamItem<T>, E>>
where
    Fut: Future<Output = Result<(i64, Vec<T>), E>>,
{
    try_stream! {
        let mut page_number = 0;
        let mut total_count_yielded = false;

        loop {
            let (total_count, results) = generator(page_number, page_size.get().into()).await?;

            let items_on_page = results.len();

            if !total_count_yielded {
                yield StreamItem::TotalCount(total_count as u64);
                total_count_yielded = true;
            }

            for result in results {
                yield StreamItem::Result(result)
            }

            if items_on_page < page_size.get() as usize {
                break;
            }
            // Stop once the pages requested cover the server's declared total
            // (or when `total_count` is non-positive), avoiding signed overflow
            // so a response that keeps returning full pages cannot loop forever.
            let covered = (page_number + 1).saturating_mul(u64::from(page_size.get()));
            if total_count <= 0 || covered >= total_count as u64 {
                break;
            }
            page_number += 1;
        }
    }
}

// ---------------------------------------------------------------------------
// Shared HTTP client construction helpers (pub(crate) for factory module)
// ---------------------------------------------------------------------------

/// Build the pre-request closure that injects Sentry trace headers and the
/// bearer/Kerberos `Authorization` header on every outgoing request.
///
/// The returned `Arc` can be wrapped in either `catalog_api_v1::RequestHooks`
/// or `factory_api_v1::RequestHooks`; both accept the same closure type.
/// Capturing `credential` by value means a single SPNEGO token is negotiated
/// per Kerberos session, which is the intended behaviour.
pub(crate) fn build_pre_request_hook(
    credential: AuthContext,
) -> Arc<dyn Fn(&mut reqwest::Request) + Send + Sync> {
    Arc::new(move |request: &mut reqwest::Request| {
        // Propagate the Sentry trace ID to the backend service.
        // This is a no-op when metrics are disabled because Sentry will
        // not have been initialized.
        if let Some(span) = sentry::configure_scope(|scope| scope.get_span()) {
            for (k, v) in span.iter_headers() {
                if let Ok(value) = reqwest::header::HeaderValue::from_str(&v) {
                    request.headers_mut().append(k, value);
                }
            }
        }

        // The one place the secret is unavoidable, and the point the deferred
        // read is paid for: a request is going out that needs to carry it.
        if let Some(result) = credential.authorization_header(request.url()) {
            match result {
                Ok(value) => {
                    if let Ok(header_value) = reqwest::header::HeaderValue::from_str(&value) {
                        request
                            .headers_mut()
                            .insert(reqwest::header::AUTHORIZATION, header_value);
                    } else {
                        tracing::warn!("Could not encode authorization header");
                    }
                },
                Err(e) => {
                    tracing::warn!(error = %e, "Failed to produce authorization header")
                },
            }
        }
    })
}

/// Build a configured `reqwest::Client` with standard timeouts and the
/// provided extra headers and user-agent.
///
/// Authentication is injected per-request via the hook returned by
/// [`build_pre_request_hook`], not baked into the default headers here.
///
/// `base_url` is used only in the debug log line.
pub(crate) fn build_http_client(
    extra_headers: &BTreeMap<String, String>,
    user_agent: Option<&str>,
    base_url: &str,
) -> Result<reqwest::Client, String> {
    let headers = build_header_map(extra_headers)?;

    debug!(
        base_url = %base_url,
        extra_headers = extra_headers.len(),
        "building HTTP client"
    );

    let client_builder = reqwest::Client::builder()
        .default_headers(headers)
        .connect_timeout(Duration::from_secs(15))
        .timeout(Duration::from_secs(60));

    let client_builder = if let Some(ua) = user_agent {
        client_builder.user_agent(ua)
    } else {
        client_builder
    };

    client_builder.build().map_err(|e| e.to_string())
}

/// Build the default header map from extra headers.
///
/// Authentication headers are NOT included here — they are injected
/// per-request via the hook returned by [`build_pre_request_hook`].
pub(crate) fn build_header_map(
    extra_headers: &BTreeMap<String, String>,
) -> Result<HeaderMap, String> {
    let mut header_map = HeaderMap::new();

    for (key, value) in extra_headers {
        let name = header::HeaderName::from_str(key)
            .map_err(|_| format!("invalid extra header name '{key}'"))?;
        let value = header::HeaderValue::from_str(value)
            .map_err(|_| format!("invalid value for extra header '{key}'"))?;
        header_map.insert(name, value);
    }

    Ok(header_map)
}

/// Test helpers for constructing [`FloxhubClient`] instances.
///
/// Intentionally not behind `#[cfg(test)]` so that other crates' (also
/// non-gated) test helpers can build a client without enabling a feature.
/// Nothing here should be used in production code.
pub mod test_helpers {
    use super::FloxhubClient;
    use crate::auth::AuthContext;
    use crate::config::FloxhubClientConfig;

    /// Build an unauthenticated [`FloxhubClientConfig`] pointed at `url`,
    /// with no mock mode, extra headers, or user agent.
    pub fn client_config(url: &str) -> FloxhubClientConfig {
        FloxhubClientConfig {
            base_url: url.to_string(),
            extra_headers: Default::default(),
            mock_mode: Default::default(),
            auth_context: AuthContext::new_from_token(None),
            user_agent: None,
            stability: None,
        }
    }

    /// Build a no-op client for tests that need a structurally valid
    /// [`FloxhubClient`] but never issue a request.
    ///
    /// Pointed at an unroutable dummy URL with no mock mode, so an unexpected
    /// catalog or factory call fails fast and locally rather than reaching a
    /// real server. Tests that exercise the network install a replay client.
    pub fn new_noop() -> FloxhubClient {
        FloxhubClient::new(client_config("http://localhost:0"))
            .expect("failed to build no-op FloxhubClient")
    }
}

#[cfg(test)]
pub mod tests {
    use std::collections::BTreeMap;
    use std::num::NonZeroU8;

    use httpmock::MockServer;
    use itertools::Itertools;
    use proptest::prelude::*;
    use proptest::proptest;
    use serde_json::json;
    use tracing::Instrument;
    use tracing_subscriber::layer::SubscriberExt;

    use super::test_helpers::client_config;
    use super::*;
    use crate::auth::test_helpers::FAKE_EXPIRED_TOKEN;
    use crate::types::{DeprecationInfo, DeprecationKind};
    const SENTRY_TRACE_HEADER: &str = "sentry-trace";

    async fn default_systems_from(
        status: u16,
        body: serde_json::Value,
    ) -> Result<DefaultSystemsAnswer, FloxhubClientError> {
        let server = MockServer::start_async().await;
        server.mock(|when, then| {
            when.method("GET").path("/api/v1/catalog/info/systems");
            then.status(status).json_body(body);
        });
        let client = FloxhubClient::new(client_config(server.base_url().as_str())).unwrap();
        client.get_default_systems().await
    }

    fn names(names: &[&str]) -> DefaultSystemsAnswer {
        DefaultSystemsAnswer::Names(names.iter().map(|name| name.to_string()).collect())
    }

    #[tokio::test]
    async fn get_default_systems_returns_the_names_flagged_default() {
        let answer = default_systems_from(
            200,
            json!({
                "registered_systems": ["aarch64-linux", "riscv64-linux", "x86_64-darwin", "x86_64-linux"],
                "systems": [
                    { "name": "aarch64-linux", "default": true, "deprecated": false },
                    { "name": "riscv64-linux", "default": true, "deprecated": false },
                    { "name": "x86_64-darwin", "default": false, "deprecated": true },
                    { "name": "x86_64-linux", "default": true, "deprecated": false },
                ],
            }),
        )
        .await
        .unwrap();

        assert_eq!(
            answer,
            names(&["aarch64-linux", "riscv64-linux", "x86_64-linux"])
        );
    }

    #[tokio::test]
    async fn get_default_systems_classifies_rejected_200s() {
        let unreadable = Ok(DefaultSystemsAnswer::UnreadableSystems);
        let cases = vec![
            (
                "no systems field",
                json!({ "registered_systems": ["x86_64-linux"] }),
                Ok(DefaultSystemsAnswer::RegisteredOnly(vec![
                    "x86_64-linux".to_string(),
                ])),
            ),
            (
                "registered_systems is not a list of names",
                json!({ "registered_systems": "x86_64-linux" }),
                Err(()),
            ),
            (
                "systems is not a list",
                json!({ "registered_systems": [], "systems": "x86_64-linux" }),
                unreadable.clone(),
            ),
            (
                "entry without name",
                json!({ "registered_systems": [], "systems": [{ "default": true }] }),
                unreadable.clone(),
            ),
            (
                "entry without default",
                json!({ "registered_systems": [], "systems": [{ "name": "x86_64-linux" }] }),
                unreadable.clone(),
            ),
            (
                "default is not a boolean",
                json!({ "registered_systems": [], "systems": [{ "name": "x86_64-linux", "default": "yes" }] }),
                unreadable,
            ),
            (
                "entries need neither deprecated nor registered_systems",
                json!({ "systems": [
                    { "name": "aarch64-linux", "default": false },
                    { "name": "x86_64-linux", "default": true },
                ] }),
                Ok(names(&["x86_64-linux"])),
            ),
            (
                "an object that isn't a systems answer",
                json!({ "detail": "welcome" }),
                Err(()),
            ),
            (
                "a body that isn't an object",
                json!("<html>login</html>"),
                Err(()),
            ),
        ];

        for (label, body, expected) in cases {
            let answer = default_systems_from(200, body).await;
            match expected {
                Ok(expected) => assert_eq!(
                    answer.unwrap_or_else(|e| panic!("{label}: {e}")),
                    expected,
                    "{label}"
                ),
                Err(()) => assert!(
                    matches!(
                        answer,
                        Err(FloxhubClientError::APIError(
                            APIError::InvalidResponsePayload(..)
                        ))
                    ),
                    "{label}: {answer:?}"
                ),
            }
        }
    }

    #[tokio::test]
    async fn get_default_systems_with_no_default_is_an_empty_list() {
        let answer = default_systems_from(
            200,
            json!({
                "registered_systems": ["x86_64-darwin"],
                "systems": [{ "name": "x86_64-darwin", "default": false, "deprecated": true }],
            }),
        )
        .await
        .unwrap();

        assert_eq!(answer, names(&[]));
    }

    #[tokio::test]
    async fn lookup_reads_not_lockable_from_http_response() {
        let server = MockServer::start_async().await;
        let mock = server.mock(|when, then| {
            when.method("POST")
                .path("/api/v1/catalog/build-inputs/lookup")
                .json_body(
                    json!({"groups": [{"key": "default", "references": ["nixpkgs.hello"]}]}),
                );
            then.status(200).json_body(json!({
                "version": 1,
                "groups": {"default": {
                    "lock": {}, "matched": {}, "unresolvable": [],
                    "not_lockable": {"nixpkgs.hello": {"kind": "base_catalog"}}
                }}
            }));
        });
        let client = FloxhubClient::new(client_config(server.base_url().as_str())).unwrap();
        let request: BuildInputsLookupRequest = serde_json::from_value(json!({
            "groups": [{"key": "default", "references": ["nixpkgs.hello"]}],
        }))
        .unwrap();

        let response = client.build_inputs_lookup(request).await.unwrap();
        mock.assert();
        assert_eq!(response.version, 1);
        assert_eq!(
            response.groups["default"].not_lockable["nixpkgs.hello"].kind,
            "base_catalog"
        );
    }

    #[tokio::test]
    async fn lookup_defaults_absent_envelope_version() {
        let server = MockServer::start_async().await;
        let mock = server.mock(|when, then| {
            when.method("POST")
                .path("/api/v1/catalog/build-inputs/lookup");
            then.status(200).json_body(json!({"groups": {"default": {
                "lock": {}, "matched": {}, "unresolvable": [], "not_lockable": {}
            }}}));
        });
        let client = FloxhubClient::new(client_config(server.base_url().as_str())).unwrap();
        let request: BuildInputsLookupRequest = serde_json::from_value(json!({
            "groups": [{"key": "default", "references": ["nixpkgs.hello"]}],
        }))
        .unwrap();
        let response = client.build_inputs_lookup(request).await.unwrap();
        assert_eq!(response.version, 1);
        mock.assert();
    }

    /// The candidate pages are requested with `candidate_pages` and read
    /// from the response.
    #[tokio::test]
    async fn resolve_with_candidate_pages_asks_for_and_reads_them() {
        let server = MockServer::start_async().await;
        let mock = server.mock(|when, then| {
            when.method("POST")
                .path("/api/v1/catalog/resolve")
                .query_param("candidate_pages", "1");
            then.status(200).json_body(json!({ "items": [{
                "name": "toplevel",
                "messages": [],
                "page": null,
                "candidate_pages": [{
                    "page": 101,
                    "url": "",
                    "complete": false,
                    "messages": [],
                    "packages": [],
                }],
            }]}));
        });
        let client = FloxhubClient::new(client_config(server.base_url().as_str())).unwrap();

        let groups = client
            .resolve_with_candidate_pages(vec![], 1)
            .await
            .unwrap();

        mock.assert();
        assert_eq!(groups, vec![ResolvedPackageGroup {
            candidate_pages: vec![CatalogPage {
                complete: false,
                packages: Some(vec![]),
                page: 101,
                url: "".to_string(),
                msgs: vec![],
            }],
            msgs: vec![],
            name: "toplevel".to_string(),
            page: None,
        }]);
    }

    /// Resolving without asking for candidate pages sends no
    /// `candidate_pages` parameter.
    #[tokio::test]
    async fn resolve_sends_no_candidate_pages_parameter() {
        let server = MockServer::start_async().await;
        let with_parameter = server.mock(|when, then| {
            when.method("POST")
                .path("/api/v1/catalog/resolve")
                .query_param_exists("candidate_pages");
            then.status(500);
        });
        let without_parameter = server.mock(|when, then| {
            when.method("POST").path("/api/v1/catalog/resolve");
            then.status(200).json_body(json!({ "items": [] }));
        });
        let client = FloxhubClient::new(client_config(server.base_url().as_str())).unwrap();

        client.resolve(vec![]).await.unwrap();

        with_parameter.assert_calls(0);
        without_parameter.assert();
    }

    /// A catalog that reports where a package is available adds `stability`
    /// and `available_stabilities` to a message's context; one that doesn't
    /// leaves them out. `not_on_current_stability` is only meaningful with
    /// them, and reads as `not_in_catalog` without.
    #[tokio::test]
    async fn resolve_response_reads_stability_availability() {
        let json_response = json!({ "items": [{
            "name": "group",
            "page": null,
            "messages": [
                {
                    "type": "version_not_found",
                    "level": "error",
                    "message": "no 3.12 at lts",
                    "context": {
                        "attr_path": "python3",
                        "install_id": "python3",
                        "system": "x86_64-linux",
                        "stability": "lts",
                        "available_stabilities": "stable,staging,unstable",
                    },
                },
                {
                    "type": "attr_path_not_found.not_on_current_stability",
                    "level": "error",
                    "message": "hello is not at lts",
                    "context": {
                        "attr_path": "hello",
                        "install_id": "hello",
                        "stability": "lts",
                        "available_stabilities": "unstable",
                    },
                },
                {
                    "type": "attr_path_not_found.not_on_current_stability",
                    "level": "error",
                    "message": "no context",
                    "context": {
                        "attr_path": "hello",
                        "install_id": "hello",
                    },
                },
                {
                    "type": "attr_path_not_found.not_in_catalog",
                    "level": "error",
                    "message": "no nope",
                    "context": {
                        "attr_path": "nope",
                        "install_id": "nope",
                    },
                },
                {
                    "type": "version_not_found",
                    "level": "error",
                    "message": "no 3.12",
                    "context": {
                        "attr_path": "python3",
                        "install_id": "python3",
                        "system": "x86_64-linux",
                    },
                },
            ],
        }]});
        let server = MockServer::start_async().await;
        let mock = server.mock(|_when, then| {
            then.status(200).json_body(json_response);
        });
        let client = FloxhubClient::new(client_config(server.base_url().as_str())).unwrap();

        let res = client
            .resolve(vec![PackageGroup {
                name: "group".to_string(),
                descriptors: vec![],
                stability: None,
            }])
            .await
            .unwrap();

        let lts = |available: &[&str]| StabilityAvailability {
            stability: "lts".to_string(),
            available: available.iter().map(|s| s.to_string()).collect(),
        };
        assert_eq!(res[0].msgs, vec![
            ResolutionMessage::VersionNotFound(MsgVersionNotFound {
                level: MessageLevel::Error,
                msg: "no 3.12 at lts".to_string(),
                attr_path: "python3".to_string(),
                install_id: "python3".to_string(),
                system: "x86_64-linux".to_string(),
                stability_availability: Some(lts(&["stable", "staging", "unstable"])),
            }),
            ResolutionMessage::AttrPathNotFoundNotOnCurrentStability(
                MsgAttrPathNotFoundNotOnCurrentStability {
                    level: MessageLevel::Error,
                    msg: "hello is not at lts".to_string(),
                    attr_path: "hello".to_string(),
                    install_id: "hello".to_string(),
                    stability_availability: lts(&["unstable"]),
                }
            ),
            // `not_on_current_stability` without stabilities is read as
            // `not_in_catalog`, keeping the catalog's message.
            ResolutionMessage::AttrPathNotFoundNotInCatalog(MsgAttrPathNotFoundNotInCatalog {
                level: MessageLevel::Error,
                msg: "no context".to_string(),
                attr_path: "hello".to_string(),
                install_id: "hello".to_string(),
            }),
            ResolutionMessage::AttrPathNotFoundNotInCatalog(MsgAttrPathNotFoundNotInCatalog {
                level: MessageLevel::Error,
                msg: "no nope".to_string(),
                attr_path: "nope".to_string(),
                install_id: "nope".to_string(),
            }),
            ResolutionMessage::VersionNotFound(MsgVersionNotFound {
                level: MessageLevel::Error,
                msg: "no 3.12".to_string(),
                attr_path: "python3".to_string(),
                install_id: "python3".to_string(),
                system: "x86_64-linux".to_string(),
                stability_availability: None,
            }),
        ]);
        mock.assert();
    }

    #[tokio::test]
    async fn resolve_response_with_new_message_type() {
        let user_message = "User consumable Message";
        let user_message_type = "willnevereverexist_ihope";
        let json_response = json!(
        {
        "items": [
            {
            "messages": [
                {
                    "type": user_message_type,
                    "level": "error",
                    "message": user_message,
                    "context": {},
                }
            ],
            "name": "group",
            "page": null,
            } ]
        });
        let resolve_req = vec![PackageGroup {
            name: "group".to_string(),
            descriptors: vec![],
            stability: None,
        }];

        let server = MockServer::start_async().await;
        let mock = server.mock(|_when, then| {
            then.status(200).json_body(json_response);
        });

        let client = FloxhubClient::new(client_config(server.base_url().as_str())).unwrap();
        let res = client.resolve(resolve_req).await.unwrap();
        match &res[0].msgs[0] {
            ResolutionMessage::Unknown(msg_struct) => {
                assert!(msg_struct.msg == user_message);
                assert!(msg_struct.msg_type == user_message_type);
            },
            _ => {
                panic!();
            },
        };
        mock.assert();
    }

    #[tokio::test]
    async fn resolve_retries_service_unavailable_responses() {
        let server = MockServer::start_async().await;
        let mock = server.mock(|when, then| {
            when.method("POST").path("/api/v1/catalog/resolve");
            then.status(StatusCode::SERVICE_UNAVAILABLE.as_u16())
                .header("retry-after", "0")
                .json_body(json!({"detail": "try again"}));
        });
        let client = FloxhubClient::new(client_config(&server.base_url())).unwrap();

        let result = client
            .resolve(vec![PackageGroup {
                name: "group".to_string(),
                descriptors: vec![],
                stability: None,
            }])
            .await;

        assert!(result.is_err());
        mock.assert_calls(3);
    }

    #[tokio::test]
    async fn resolve_returns_other_error_responses_without_retrying() {
        let server = MockServer::start_async().await;
        let mock = server.mock(|when, then| {
            when.method("POST").path("/api/v1/catalog/resolve");
            then.status(StatusCode::INTERNAL_SERVER_ERROR.as_u16())
                .json_body(json!({"detail": "internal error"}));
        });
        let client = FloxhubClient::new(client_config(&server.base_url())).unwrap();

        let result = client
            .resolve(vec![PackageGroup {
                name: "group".to_string(),
                descriptors: vec![],
                stability: None,
            }])
            .await;

        let error = match result.unwrap_err() {
            ResolveError::FloxhubClientError(FloxhubClientError::APIError(error)) => error,
            other => panic!("expected an API error, got {other:?}"),
        };
        assert_eq!(error.status(), Some(StatusCode::INTERNAL_SERVER_ERROR));
        mock.assert_calls(1);
    }

    /// `resolve()` applies `FloxhubClientConfig::stability` to every
    /// outgoing group, regardless of what (if anything) `TryFrom` set.
    #[tokio::test]
    async fn resolve_applies_config_stability_to_each_group() {
        let server = MockServer::start_async().await;
        let mock = server.mock(|when, then| {
            when.method("POST")
                .path("/api/v1/catalog/resolve")
                .json_body(json!({
                    "items": [{
                        "descriptors": [],
                        "name": "group-one",
                        "stability": "lts",
                    }, {
                        "descriptors": [],
                        "name": "group-two",
                        "stability": "lts",
                    }]
                }));
            then.status(200).json_body(json!({"items": []}));
        });

        let config = FloxhubClientConfig {
            stability: Some("lts".to_string()),
            ..client_config(&server.base_url())
        };
        let client = FloxhubClient::new(config).unwrap();
        client
            .resolve(vec![
                PackageGroup {
                    name: "group-one".to_string(),
                    descriptors: vec![],
                    stability: None,
                },
                PackageGroup {
                    name: "group-two".to_string(),
                    descriptors: vec![],
                    stability: None,
                },
            ])
            .await
            .unwrap();
        mock.assert();
    }

    /// A group's own stability wins over `FloxhubClientConfig::stability`;
    /// groups without one still fall back to the config value.
    #[tokio::test]
    async fn resolve_prefers_group_stability_over_config() {
        let server = MockServer::start_async().await;
        let mock = server.mock(|when, then| {
            when.method("POST")
                .path("/api/v1/catalog/resolve")
                .json_body(json!({
                    "items": [{
                        "descriptors": [],
                        "name": "group-one",
                        "stability": "staging",
                    }, {
                        "descriptors": [],
                        "name": "group-two",
                        "stability": "lts",
                    }]
                }));
            then.status(200).json_body(json!({"items": []}));
        });

        let config = FloxhubClientConfig {
            stability: Some("lts".to_string()),
            ..client_config(&server.base_url())
        };
        let client = FloxhubClient::new(config).unwrap();
        client
            .resolve(vec![
                PackageGroup {
                    name: "group-one".to_string(),
                    descriptors: vec![],
                    stability: Some("staging".to_string()),
                },
                PackageGroup {
                    name: "group-two".to_string(),
                    descriptors: vec![],
                    stability: None,
                },
            ])
            .await
            .unwrap();
        mock.assert();
    }

    /// When `FloxhubClientConfig::stability` is `None`, the outgoing group
    /// carries no `stability` key at all (not a `null`).
    #[tokio::test]
    async fn resolve_omits_stability_when_config_unset() {
        let server = MockServer::start_async().await;
        let mock = server.mock(|when, then| {
            when.method("POST")
                .path("/api/v1/catalog/resolve")
                .json_body(json!({
                    "items": [{
                        "descriptors": [],
                        "name": "group",
                    }]
                }));
            then.status(200).json_body(json!({"items": []}));
        });

        let client = FloxhubClient::new(client_config(server.base_url().as_str())).unwrap();
        client
            .resolve(vec![PackageGroup {
                name: "group".to_string(),
                descriptors: vec![],
                stability: None,
            }])
            .await
            .unwrap();
        mock.assert();
    }

    fn hello_group() -> Vec<PackageGroup> {
        vec![PackageGroup {
            name: "group".to_string(),
            descriptors: vec![],
            stability: None,
        }]
    }

    /// A logged-out `resolve()` still contacts the catalog, so whether login
    /// is required is decided server-side and can be backed out there.
    #[tokio::test]
    async fn resolve_contacts_catalog_when_logged_out() {
        let server = MockServer::start_async().await;
        let mock = server.mock(|when, then| {
            when.method("POST")
                .path("/api/v1/catalog/resolve")
                .header_missing("authorization");
            then.status(200).json_body(json!({"items": []}));
        });

        let client = FloxhubClient::new(client_config(&server.base_url())).unwrap();
        client.resolve(hello_group()).await.unwrap();
        mock.assert();
    }

    /// A 401 to a request without a credential is a login prompt that leads
    /// with the catalog's own explanation.
    #[tokio::test]
    async fn resolve_maps_unauthorized_to_required_login_when_logged_out() {
        let server = MockServer::start_async().await;
        server.mock(|when, then| {
            when.method("POST").path("/api/v1/catalog/resolve");
            then.status(401)
                .json_body(json!({"detail": "Authentication is required to resolve packages."}));
        });

        let client = FloxhubClient::new(client_config(&server.base_url())).unwrap();
        let ResolveError::Auth(err) = client.resolve(hello_group()).await.unwrap_err() else {
            panic!("expected an auth error");
        };
        assert_eq!(err, ResolveAuthError::Required {
            detail: "Authentication is required to resolve packages.".to_string(),
        });
    }

    /// A 401 to a request carrying a credential whose known expiry has passed
    /// says the login expired, rather than asking for a first login.
    #[tokio::test]
    async fn resolve_maps_unauthorized_to_expired_login() {
        let server = MockServer::start_async().await;
        server.mock(|when, then| {
            when.method("POST").path("/api/v1/catalog/resolve");
            then.status(401)
                .json_body(json!({"detail": "Authentication is required to resolve packages."}));
        });

        let config = FloxhubClientConfig {
            auth_context: AuthContext::new_from_token(Some(FAKE_EXPIRED_TOKEN)),
            ..client_config(&server.base_url())
        };
        let client = FloxhubClient::new(config).unwrap();
        let ResolveError::Auth(err) = client.resolve(hello_group()).await.unwrap_err() else {
            panic!("expected an auth error");
        };
        assert_eq!(err, ResolveAuthError::Expired);
    }

    /// A credential the catalog rejects with 401 is reported as a rejected
    /// login with the catalog's reason, rather than a raw API error.
    #[tokio::test]
    async fn resolve_maps_unauthorized_to_rejected_login() {
        let server = MockServer::start_async().await;
        server.mock(|when, then| {
            when.method("POST").path("/api/v1/catalog/resolve");
            then.status(401)
                .json_body(json!({"detail": "Unable to verify token"}));
        });

        let config = FloxhubClientConfig {
            auth_context: AuthContext::new_from_token(Some("flox_pat_revoked")),
            ..client_config(&server.base_url())
        };
        let client = FloxhubClient::new(config).unwrap();
        let ResolveError::Auth(err) = client.resolve(hello_group()).await.unwrap_err() else {
            panic!("expected an auth error");
        };
        assert_eq!(err, ResolveAuthError::Rejected {
            detail: "Unable to verify token".to_string()
        });
    }

    #[tokio::test]
    async fn extra_headers_set_on_all_requests() {
        let mut extra_headers: BTreeMap<String, String> = BTreeMap::new();
        extra_headers.insert("flox-test".to_string(), "test-value".to_string());
        extra_headers.insert("flox-test2".to_string(), "test-value2".to_string());

        let server = MockServer::start_async().await;
        let mock = server.mock(|when, then| {
            when.header("flox-test", "test-value")
                .and(|when| when.header("flox-test2", "test-value2"));
            then.status(200).json_body_obj(EMPTY_SEARCH_RESPONSE);
        });

        let config = FloxhubClientConfig {
            extra_headers,
            ..client_config(&server.base_url())
        };

        let client = FloxhubClient::new(config).unwrap();
        let _ = client.package_versions("some-package").await;
        mock.assert();
    }

    #[tokio::test]
    async fn user_agent_set_on_all_requests() {
        let expected_agent = "my-custom-user-agent";

        let server = MockServer::start_async().await;
        let mock = server.mock(|when, then| {
            when.header("user-agent", expected_agent);
            then.status(200).json_body_obj(EMPTY_SEARCH_RESPONSE);
        });

        let config = FloxhubClientConfig {
            user_agent: Some(expected_agent.to_owned()),
            ..client_config(&server.base_url())
        };

        let client = FloxhubClient::new(config).unwrap();
        let _ = client.package_versions("some-package").await;
        mock.assert();
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn tracing_headers_present_when_sentry_enabled() {
        let server = MockServer::start_async().await;
        let client = FloxhubClient::new(client_config(server.base_url().as_str())).unwrap();

        // The following are needed, in this order, for headers to be added:
        //
        // 1. Tracing subscriber with Sentry layer. This is normally initialized
        //    globally by the CLI regardless of whether metrics and Sentry are
        //    enabled. For this test it is scoped.
        let subscriber =
            tracing_subscriber::Registry::default().with(sentry::integrations::tracing::layer());
        let _subscriber_guard = tracing::subscriber::set_default(subscriber);

        let mock = server.mock(|when, then| {
            when.header_exists(SENTRY_TRACE_HEADER); // Ensure present.
            then.status(200).json_body_obj(EMPTY_SEARCH_RESPONSE);
        });

        // 2. Sentry client and hub. This is normally initialized globally by the
        //    CLI only if metrics and Sentry are enabled. For this test it is
        //    scoped.

        sentry::test::with_captured_envelopes(|| {
            // 3. An active span. This is normally already created by the CLI, typically
            //    from `flox::commands`.

            tokio::task::block_in_place(move || {
                tokio::runtime::Handle::current().block_on(async move {
                    let res = client
                        .package_versions("some-package")
                        .instrument(tracing::info_span!("test span"))
                        .await;
                    mock.assert();
                    assert!(res.is_ok(), "Expected successful response, got: {:?}", res);
                })
                // do something async
            });
        });
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn tracing_headers_absent_when_sentry_disabled() {
        let server = MockServer::start_async().await;
        let client = FloxhubClient::new(client_config(server.base_url().as_str())).unwrap();

        let subscriber =
            tracing_subscriber::Registry::default().with(sentry::integrations::tracing::layer());
        let _subscriber_guard = tracing::subscriber::set_default(subscriber);

        let mock = server.mock(|when, then| {
            when.header_missing(SENTRY_TRACE_HEADER); // Ensure absent.
            then.status(200).json_body_obj(EMPTY_SEARCH_RESPONSE);
        });

        // This does the same as the previous test except for initializing the
        // Sentry client and hub. It would give false positives if the
        // subscriber and span weren't also present.

        let res = client
            .package_versions("some-package")
            .instrument(tracing::info_span!("test span"))
            .await;
        mock.assert();
        assert!(res.is_ok(), "Expected successful response, got: {:?}", res);
    }

    /// The deprecation the catalog reports for a pkg-path is passed on with
    /// its builds.
    #[tokio::test]
    async fn package_versions_returns_the_deprecation() {
        let server = MockServer::start_async().await;

        let mock = server.mock(|_, then| {
            then.status(200)
                .header("content-type", "application/json")
                .json_body(json!({
                    "items": [],
                    "total_count": 0,
                    "deprecation": {
                        "kind": "removed",
                        "message": "php81 is EOL",
                        "replacement": null,
                    },
                }));
        });

        let client = FloxhubClient::new(client_config(server.base_url().as_str())).unwrap();
        let details = client.package_versions("php81").await.unwrap();

        mock.assert();
        assert_eq!(details, PackageDetails {
            results: vec![],
            count: Some(0),
            deprecation: Some(DeprecationInfo {
                kind: DeprecationKind::Removed,
                message: Some("php81 is EOL".to_string()),
                replacement: None,
            }),
        });
    }

    #[tokio::test]
    async fn package_versions_without_deprecation() {
        let server = MockServer::start_async().await;

        let mock = server.mock(|_, then| {
            then.status(200)
                .header("content-type", "application/json")
                .json_body(json!({"items": [], "total_count": 0, "deprecation": null}));
        });

        let client = FloxhubClient::new(client_config(server.base_url().as_str())).unwrap();
        let details = client.package_versions("pkg").await.unwrap();

        mock.assert();
        assert_eq!(details, PackageDetails {
            results: vec![],
            count: Some(0),
            deprecation: None,
        });
    }

    // region: Error response handling
    //
    // Client errors and response error handling of the progenitor generated client
    // follows the client spec.
    // For example the package version API is expected
    // to return 404 and 422 error responses with a json body
    // of the form `{ "detail": <String> }`.
    // Erroneous responses (!= 200) _not_ matching these two cases,
    // are represented as `APIError::UnexpectedResponse`s.
    // Responses with expected status but not matching the expected body schema,
    // will turn into `APIError::InvalidResponsePayload`.

    /// 404 errors are mapped to [VersionsError::NotFound],
    /// so consumers dont need to inspect raw error response
    #[tokio::test]
    async fn versions_error_response_not_found() {
        let server = MockServer::start_async().await;

        let mock = server.mock(|_, then| {
            then.status(404)
                .header("content-type", "application/json")
                .json_body(json! ({"detail" : "(╯°□°)╯︵ ┻━┻ "}));
        });

        let client = FloxhubClient::new(client_config(server.base_url().as_str())).unwrap();
        let result = client.package_versions("some-package").await;
        assert!(
            matches!(result, Err(VersionsError::NotFound)),
            "expected VersionsError::NotFound, found: {result:?}"
        );
        mock.assert()
    }

    /// Other known error responses are detected
    #[tokio::test]
    async fn version_error_response() {
        let server = MockServer::start_async().await;

        let mock = server.mock(|_, then| {
            then.status(422)
                .header("content-type", "application/json")
                .json_body(json! ({"detail" : "(╯°□°)╯︵ ┻━┻ "}));
        });

        let client = FloxhubClient::new(client_config(server.base_url().as_str())).unwrap();
        let result = client.package_versions("some-package").await;
        assert!(
            matches!(
                result,
                Err(VersionsError::FloxhubClientError(
                    FloxhubClientError::APIError(APIError::ErrorResponse(_))
                ))
            ),
            "expected ErrorResponse, found: {result:?}"
        );
        mock.assert()
    }

    /// Other unknown error responses are [APIError::UnexpectedResponse]s
    #[tokio::test]
    async fn version_unknown_response() {
        let server = MockServer::start_async().await;

        let mock = server.mock(|_, then| {
            then.status(418)
                .header("content-type", "application/json")
                .json_body(json! ({"unknown" : "ceramic"}));
        });

        let client = FloxhubClient::new(client_config(server.base_url().as_str())).unwrap();
        let result = client.package_versions("some-package").await;
        assert!(
            matches!(
                result,
                Err(VersionsError::FloxhubClientError(
                    FloxhubClientError::APIError(APIError::UnexpectedResponse(_))
                ))
            ),
            "expected APIError::UnexpectedResponse, found: {result:?}"
        );
        mock.assert()
    }

    // endregion

    /// make_depaging_stream collects items from multiple pages
    #[tokio::test]
    async fn depage_multiple_pages() {
        let results = vec![vec![1, 2, 3], vec![4, 5, 6], vec![7, 8, 9]];
        let n_pages = results.len();
        let page_size = NonZeroU32::new(3).unwrap();
        let expected_results = results
            .iter()
            .flat_map(|chunk| chunk.iter())
            .map(|&item| StreamItem::from(item))
            .collect::<Vec<_>>();
        let total_results = results.iter().flat_map(|chunk| chunk.iter()).count() as i64;
        let results = &results;
        let stream = make_depaging_stream(
            |page_number, _page_size| async move {
                if page_number as usize >= n_pages {
                    return Ok((total_results, vec![]));
                }
                let page_data = results[page_number as usize].clone();
                Ok::<_, VersionsError>((total_results, page_data))
            },
            page_size,
        );

        // First item is the total count, skip it
        let collected_results = stream.skip(1).try_collect::<Vec<_>>().await.unwrap();

        assert_eq!(collected_results, expected_results);
    }

    /// make_depaging_stream stops if a page has fewer than page_size items
    #[tokio::test]
    async fn depage_stops_on_small_page() {
        let results = (1..=9)
            .chunks(3)
            .into_iter()
            .map(|chunk| chunk.collect::<Vec<_>>())
            .collect::<Vec<_>>();
        let total_results = results.iter().flat_map(|chunk| chunk.iter()).count() as i64;
        let page_size = NonZeroU32::new(4).unwrap();
        let results = &results;
        let stream = make_depaging_stream(
            |page_number, _page_size| async move {
                if page_number >= results.len() as u64 {
                    return Ok((total_results, vec![]));
                }
                // This is a bad response from the server since 9 should actually be 3
                let page_data = results[page_number as usize].clone();
                Ok::<_, VersionsError>((total_results, page_data))
            },
            page_size,
        );

        // First item is the total count, skip it
        let collected: Vec<StreamItem<i32>> = stream.skip(1).try_collect().await.unwrap();

        assert_eq!(collected, (1..=3).map(StreamItem::from).collect::<Vec<_>>());
    }

    /// make_depaging_stream stops when total_count is reached
    #[tokio::test]
    async fn depage_stops_at_total_count() {
        let results = (1..=9)
            .chunks(3)
            .into_iter()
            .map(|chunk| chunk.collect::<Vec<_>>())
            .collect::<Vec<_>>();
        let results = &results;
        // note that this isn't the _real_ total_count, we just want to make sure that
        // none of the items _after_ this number are collected
        let total_count = 3;
        let page_size = NonZeroU32::new(3).unwrap();
        let stream = make_depaging_stream(
            |page_number, _page_size| async move {
                if page_number >= results.len() as u64 {
                    return Ok((total_count, vec![]));
                }
                Ok::<_, VersionsError>((total_count, results[page_number as usize].clone()))
            },
            page_size,
        );

        let collected: Vec<StreamItem<i32>> = stream.try_collect().await.unwrap();

        assert_eq!(collected, [
            StreamItem::TotalCount(3),
            StreamItem::Result(1),
            StreamItem::Result(2),
            StreamItem::Result(3)
        ]);
    }

    /// A catalog that keeps returning full pages *past* its declared
    /// `total_count` must not drive the stream without bound, including when
    /// `total_count` is not a multiple of `page_size`.
    #[tokio::test]
    async fn depage_stops_when_server_overserves_full_pages() {
        // Declares 4 items but hands back full 3-item pages indefinitely.
        let total_count = 4i64;
        let page_size = NonZeroU32::new(3).unwrap();
        let stream = make_depaging_stream(
            |page_number, _page_size| async move {
                // Two 3-item pages cover total=4. Fail fast on a third request
                // instead of hanging until CI's global timeout.
                assert!(
                    page_number < 2,
                    "depaging requested page {page_number}: loop is unbounded"
                );
                let base = page_number as i32 * 3;
                Ok::<_, VersionsError>((total_count, vec![base + 1, base + 2, base + 3]))
            },
            page_size,
        );

        let collected: Vec<StreamItem<i32>> = stream.try_collect().await.unwrap();

        // Covers total_count (4) after 2 pages of 3, then stops.
        assert_eq!(collected, [
            StreamItem::TotalCount(4),
            StreamItem::Result(1),
            StreamItem::Result(2),
            StreamItem::Result(3),
            StreamItem::Result(4),
            StreamItem::Result(5),
            StreamItem::Result(6)
        ]);
    }

    #[tokio::test]
    async fn depage_stops_on_nonpositive_total_count_even_with_full_pages() {
        for total_count in [0_i64, -1_i64] {
            let page_size = NonZeroU32::new(2).unwrap();
            let stream = make_depaging_stream(
                move |page_number, _page_size| async move {
                    assert!(
                        page_number == 0,
                        "depaging requested page {page_number} past nonpositive total_count {total_count}"
                    );
                    Ok::<_, VersionsError>((total_count, vec![1, 2]))
                },
                page_size,
            );

            let collected: Vec<StreamItem<i32>> = stream.try_collect().await.unwrap();
            assert_eq!(collected, [
                StreamItem::TotalCount(total_count as u64),
                StreamItem::Result(1),
                StreamItem::Result(2),
            ]);
        }
    }

    proptest! {
        #[test]
        fn collects_correct_number_of_results(results in proptest::collection::vec(any::<i32>(), 0..10), raw_limit in 0..10_u8) {
            let total = results.len();
            let results_ref = &results;
            let stream = async_stream::stream! {
                yield Ok::<StreamItem<i32>, String>(StreamItem::TotalCount(total as u64));
                for item in results_ref.iter() {
                    yield Ok(StreamItem::Result(*item));
                }
            };
            let limit = NonZeroU8::new(raw_limit); // None if raw_limit == 0
            let (found_count, collected_results) = tokio::runtime::Runtime::new()
                .unwrap()
                .block_on(collect_search_results(stream, limit))
                .unwrap();
            prop_assert_eq!(found_count, Some(total as u64));

            let expected_results = if limit.is_some() {
                results.into_iter().take(raw_limit as usize).collect::<Vec<_>>()
            } else {
                results
            };
            prop_assert_eq!(expected_results, collected_results);
        }
    }

    // ---------------------------------------------------------------------------
    // check_build_already_recorded — closure-aware dedup pre-check
    // ---------------------------------------------------------------------------

    const CHECK_BUILD_PATH: &str = "/api/v1/catalog/catalogs/myorg/packages/mypkg/check-build";

    fn check_build_query<'a>(
        source_url: &'a Url,
        locked_inputs: &'a BTreeMap<String, api_types::LockedInputEntry>,
        direct_inputs: &'a [String],
    ) -> CheckBuildQuery<'a> {
        CheckBuildQuery {
            catalog_name: "myorg",
            package_name: "mypkg",
            source_url,
            source_rev: "deadbeef",
            nixpkgs_rev: "cafebabe",
            system: api_types::PackageSystem::X8664Linux,
            locked_inputs,
            factory_run_token: None,
            direct_inputs,
            source_ref: "refs/heads/main",
            dot_flox_dir: ".flox",
        }
    }

    #[tokio::test]
    async fn check_build_sends_closure_and_target_identity() {
        use catalog_api_v1::types as api_types;

        let server = MockServer::start_async().await;
        let mock = server.mock(|when, then| {
            when.method("POST")
                .path(CHECK_BUILD_PATH)
                .json_body_includes(
                    json!({
                        "locked_inputs": {
                            "dep-key": {
                                "catalog": "nixpkgs",
                                "attr_path": ["hello"],
                                "build_type": "manifest",
                                "locked_inputs_hash": "sha256:aabbcc",
                                "version": null,
                                "build": null
                            }
                        },
                        "direct_inputs": ["dep-key"],
                        "factory_run_token": "factory:abc123",
                        "source_ref": "refs/heads/release",
                        "dot_flox_dir": "nested/.flox"
                    })
                    .to_string(),
                );
            then.status(200).json_body(json!({
                "already_published": false
            }));
        });

        let client = FloxhubClient::new(client_config(server.base_url().as_str())).unwrap();

        let entry = api_types::LockedInputEntry {
            catalog: "nixpkgs".to_string(),
            attr_path: vec!["hello".to_string()],
            build_type: api_types::BuildType::Manifest,
            deep_overrides: None,
            source: api_types::LockedGitSource {
                type_: "git".to_string(),
                url: "https://github.com/NixOS/nixpkgs".to_string(),
                rev: "abc123".to_string(),
                ref_: "main".to_string(),
                dir: ".".to_string(),
                extra: BTreeMap::new(),
            },
            inputs: None,
            locked_inputs_hash: "sha256:aabbcc".to_string(),
            version: None,
            build: None,
        };
        let mut locked_inputs = BTreeMap::new();
        locked_inputs.insert("dep-key".to_string(), entry);
        let direct_inputs = vec!["dep-key".to_string()];
        let source_url: Url = "https://example.com/repo".parse().unwrap();

        let mut query = check_build_query(&source_url, &locked_inputs, &direct_inputs);
        query.source_ref = "refs/heads/release";
        query.dot_flox_dir = "nested/.flox";
        query.factory_run_token = Some("factory:abc123");
        let result = client.check_build_already_recorded(query).await;

        mock.assert();
        assert_eq!(result.expect("expected Ok"), CheckBuildResponse {
            already_published: false,
            lineage_changed: false,
            published_at: None,
            registered_source: None,
            source_rev: None,
            source_rev_date: None,
            build_coordinate: None,
            source_is_base_catalog: None,
            version: None,
        });
    }

    /// Empty roots must still be present to select v2 on the server.
    #[tokio::test]
    async fn check_build_sends_empty_locked_inputs_and_direct_inputs() {
        let server = MockServer::start_async().await;
        let mock = server.mock(|when, then| {
            when.method("POST")
                .path(CHECK_BUILD_PATH)
                .json_body_includes(
                    json!({ "locked_inputs": {}, "direct_inputs": [] }).to_string(),
                );
            then.status(200).json_body(json!({
                "already_published": false
            }));
        });

        let client = FloxhubClient::new(client_config(server.base_url().as_str())).unwrap();
        let source_url: Url = "https://example.com/repo".parse().unwrap();

        let result = client
            .check_build_already_recorded(check_build_query(&source_url, &BTreeMap::new(), &[]))
            .await;

        mock.assert();
        assert_eq!(result.expect("expected Ok"), CheckBuildResponse {
            already_published: false,
            lineage_changed: false,
            published_at: None,
            registered_source: None,
            source_rev: None,
            source_rev_date: None,
            build_coordinate: None,
            source_is_base_catalog: None,
            version: None,
        });
    }

    /// already_published=true → Ok with all provenance fields populated.
    #[tokio::test]
    async fn check_build_returns_already_published_true() {
        let server = MockServer::start_async().await;
        let mock = server.mock(|when, then| {
            when.method("POST").path(CHECK_BUILD_PATH);
            then.status(200).json_body(json!({
                "already_published": true,
                "source_rev": "deadbeef",
                "published_at": "2024-01-01T00:00:00Z"
            }));
        });

        let client = FloxhubClient::new(client_config(server.base_url().as_str())).unwrap();
        let source_url: Url = "https://example.com/repo".parse().unwrap();

        let result = client
            .check_build_already_recorded(check_build_query(&source_url, &BTreeMap::new(), &[]))
            .await;

        mock.assert();
        let expected: CheckBuildResponse = serde_json::from_value(json!({
            "already_published": true,
            "source_rev": "deadbeef",
            "published_at": "2024-01-01T00:00:00Z",
        }))
        .unwrap();
        assert_eq!(result.expect("expected Ok"), expected);
    }

    /// A 5xx error from the server is returned as Err, not panicked or swallowed.
    #[tokio::test]
    async fn check_build_server_error_returns_err() {
        let server = MockServer::start_async().await;
        let mock = server.mock(|when, then| {
            when.method("POST").path(CHECK_BUILD_PATH);
            then.status(500);
        });

        let client = FloxhubClient::new(client_config(server.base_url().as_str())).unwrap();
        let source_url: Url = "https://example.com/repo".parse().unwrap();

        let result = client
            .check_build_already_recorded(check_build_query(&source_url, &BTreeMap::new(), &[]))
            .await;

        mock.assert();
        assert!(result.is_err(), "expected Err from 5xx, got: {result:?}");
    }

    // ---------------------------------------------------------------------------
    // factory_run_token: forwarded uninterpreted on check-build and
    // publish, omitted rather than sent null when absent.
    // ---------------------------------------------------------------------------

    const PUBLISH_PATH: &str = "/api/v1/catalog/catalogs/myorg/packages/mypkg/builds";

    /// A structurally valid [`UserBuildPublish`] for wire-shape tests. Every
    /// field but `factory_run_token` is an arbitrary value satisfying the
    /// schema.
    fn minimal_build_info(factory_run_token: Option<&str>) -> UserBuildPublish {
        use catalog_api_v1::types as api_types;

        UserBuildPublish {
            allow_lineage_change: false,
            build_type: None,
            cache_uri: None,
            deep_overrides: None,
            derivation: api_types::PackageDerivation {
                broken: None,
                description: None,
                drv_path: "/nix/store/deadbeef-mypkg".to_string(),
                license: None,
                licenses: None,
                name: "mypkg".to_string(),
                outputs: api_types::PackageOutputs(vec![]),
                outputs_to_install: None,
                pname: None,
                system: api_types::PackageSystem::X8664Linux,
                unfree: None,
                version: None,
            },
            direct_inputs: None,
            dot_flox_dir: ".flox".to_string(),
            expected_registered_source: None,
            factory_run_token: factory_run_token.map(str::to_string),
            locked_base_catalog_url: "https://example.com/nixpkgs?rev=deadbeef"
                .try_into()
                .unwrap(),
            locked_inputs: None,
            narinfos: None,
            narinfos_source_url: None,
            narinfos_source_version: None,
            ref_: None,
            rev: "deadbeef".to_string(),
            rev_count: 1,
            rev_date: chrono::Utc::now(),
            url: "https://example.com/repo".to_string(),
        }
    }

    fn build_response_body() -> serde_json::Value {
        json!({
            "build_coordinate": {
                "src_rev_count": 42,
                "catalog_inputs_index": 2,
                "base_rev_count": 1078696
            },
            "source_is_base_catalog": false
        })
    }

    #[tokio::test]
    async fn publish_build_receipt_carries_the_build_coordinate() {
        let server = MockServer::start_async().await;
        server.mock(|when, then| {
            when.method("POST").path(PUBLISH_PATH);
            then.status(201).json_body(build_response_body());
        });
        let client = FloxhubClient::new(client_config(server.base_url().as_str())).unwrap();
        let receipt = client
            .publish_build("myorg", "mypkg", &minimal_build_info(None))
            .await
            .expect("expected Ok");
        assert_eq!(receipt, PublishReceipt {
            warnings: Vec::new(),
            build_coordinate: BuildCoordinate {
                src_rev_count: 42,
                catalog_inputs_index: 2,
                base_rev_count: 1078696,
            },
            source_is_base_catalog: false,
        });
    }

    /// A token on the build info is forwarded, uninterpreted, on the
    /// publish request body. The check-build endpoint takes the same
    /// `Option<String>` field through the same generated
    /// `skip_serializing_if`, so one endpoint proving inclusion on the
    /// wire covers both; omission is proven separately by the four
    /// existing publish cassettes replaying byte-identical.
    #[tokio::test]
    async fn publish_build_includes_factory_run_token_when_present() {
        let server = MockServer::start_async().await;
        let mock = server.mock(|when, then| {
            when.method("POST")
                .path(PUBLISH_PATH)
                .json_body_includes(json!({ "factory_run_token": "factory:abc123" }).to_string());
            then.status(200).json_body(build_response_body());
        });

        let client = FloxhubClient::new(client_config(server.base_url().as_str())).unwrap();
        let build_info = minimal_build_info(Some("factory:abc123"));

        client
            .publish_build("myorg", "mypkg", &build_info)
            .await
            .expect("expected Ok");

        mock.assert();
    }

    const ARCHIVE_PATH: &str = "/api/v1/catalog/catalogs/myorg/packages/mypkg/archive";

    #[tokio::test]
    async fn archive_package_sends_only_the_given_values() {
        for (reason, replacement, body) in [
            (None, None, json!({})),
            (Some("superseded"), None, json!({ "message": "superseded" })),
            (
                None,
                Some("neworg/mypkg"),
                json!({ "replacement": "neworg/mypkg" }),
            ),
            (None, Some("hello"), json!({ "replacement": "hello" })),
            (
                Some("superseded"),
                Some("neworg/mypkg"),
                json!({ "message": "superseded", "replacement": "neworg/mypkg" }),
            ),
        ] {
            let server = MockServer::start_async().await;
            let mock = server.mock(|when, then| {
                when.method("PUT")
                    .path(ARCHIVE_PATH)
                    .json_body(body.clone());
                then.status(200).json_body(json!({ "changed": true }));
            });
            let client = FloxhubClient::new(client_config(server.base_url().as_str())).unwrap();

            let changed = client
                .archive_package(
                    "myorg",
                    "mypkg",
                    reason.map(str::to_string),
                    replacement.map(str::to_string),
                )
                .await
                .unwrap();

            mock.assert();
            assert!(changed, "{body}");
        }
    }

    #[tokio::test]
    async fn archive_package_rejects_values_over_the_api_limits() {
        for (reason, replacement, expected) in [
            (
                "a".repeat(1025),
                "hello".to_string(),
                "Invalid Request: reason does not meet API requirements: longer than 1024 characters.",
            ),
            (
                "superseded".to_string(),
                "a".repeat(257),
                "Invalid Request: replacement does not meet API requirements: longer than 256 characters.",
            ),
        ] {
            let server = MockServer::start_async().await;
            let mock = server.mock(|when, then| {
                when.method("PUT").path(ARCHIVE_PATH);
                then.status(200).json_body(json!({ "changed": true }));
            });
            let client = FloxhubClient::new(client_config(server.base_url().as_str())).unwrap();

            let result = client
                .archive_package("myorg", "mypkg", Some(reason), Some(replacement))
                .await
                .map_err(|err| err.to_string());

            mock.assert_calls(0);
            assert_eq!(result, Err(expected.to_string()));
        }
    }
}
