//! Factory Service client surface, fronted by [`FloxhubClient`].
//!
//! [`FloxhubClientConfig`] is the single configuration type for both the
//! catalog and factory surfaces. [`FloxhubClient`] holds both generated
//! inner clients, constructed from a shared reqwest client and auth hook.
//!
//! The endpoints for Factory runs are exposed via [`FactoryClientTrait`], which
//! is implemented for [`FloxhubClient`]. Callers construct a [`FloxhubClient`]
//! and use it for both catalog and factory operations.

use std::fmt;
use std::num::{NonZeroU32, NonZeroU64};
use std::str::FromStr;

use chrono::{DateTime, Utc};
use factory_api_v1::types::{
    EffectiveRunStatus,
    ErrorResponse,
    PkgPathItem,
    RunDetailResponse,
    RunResponse,
    SourceCommitShaItem,
    SystemItem,
};
use factory_api_v1::{ByteStream, Error as APIError, ResponseValue};

use crate::client::{collect_all_results, make_depaging_stream};
use crate::types::ResultsPage;

/// The Factory listing endpoint caps `page_size` at 200; depage at that size.
const FACTORY_PAGE_SIZE: NonZeroU32 = NonZeroU32::new(200).unwrap();

/// Alias for the expected error type in the API spec.
pub type ApiErrorResponse = ErrorResponse;
pub type ApiErrorResponseValue = ResponseValue<ApiErrorResponse>;

/// Common error type for factory API operations.
#[derive(Debug, thiserror::Error)]
pub enum FactoryClientError {
    /// The requested Factory run was not found (HTTP 404).
    ///
    /// Deliberately carries no detail: the calling verb knows what it asked
    /// for and renders the user-facing message.
    #[error("not found")]
    NotFound,

    /// The Flox Factory service could not be reached (transport failure).
    ///
    /// progenitor renders this case with the request URL in the message; this
    /// variant lets callers show a product-level message without that detail.
    #[error("could not reach the Flox Factory")]
    Transport(#[source] reqwest::Error),

    /// Authentication or authorization was rejected (HTTP 401/403).
    ///
    /// Distinct from a generic API error because it is never retryable: the
    /// caller must re-authenticate, not back off. Wraps the underlying error so
    /// the server's `detail` still renders, matching the `APIError` variant.
    #[error("{}", fmt_api_error(.0))]
    AuthRejected(APIError<ErrorResponse>),

    /// The cancel endpoint reported HTTP 409, 422, or 5xx.
    ///
    /// Distinct from [`FactoryClientError::Transport`] because the host did
    /// respond. The status distinguishes a dispatch still in flight (409) from
    /// service failures, some of which may persist (502). Wraps the underlying
    /// error so the server's `detail` remains available.
    #[error("{}", fmt_api_error(.0))]
    Server(APIError<ErrorResponse>),

    /// Any other factory API error, rendered from the generated error type.
    ///
    /// This includes an unrecognised response (a non-auth 4xx, or a 200 whose
    /// body did not parse as a `RunResponse`): it degrades to this generic
    /// case rather than escalating to a bespoke variant.
    #[error("{}", fmt_api_error(.0))]
    APIError(APIError<ErrorResponse>),
}

/// Extension trait for converting `factory-api-v1` errors into
/// [`FactoryClientError`].
#[allow(async_fn_in_trait)]
pub trait MapApiErrorExt<T> {
    async fn map_api_error(self) -> Result<T, FactoryClientError>;
}

impl<T: Send> MapApiErrorExt<T> for Result<T, APIError<ErrorResponse>> {
    async fn map_api_error(self) -> Result<T, FactoryClientError> {
        let err = match self {
            Ok(v) => return Ok(v),
            Err(err) => err,
        };

        match err {
            // progenitor renders a transport failure with the request URL in
            // the message; classify it so the caller can show a product-level
            // message without that detail.
            APIError::CommunicationError(source) => Err(FactoryClientError::Transport(source)),
            APIError::UnexpectedResponse(resp) => parse_api_error(resp).await,
            other => Err(FactoryClientError::APIError(other)),
        }
    }
}

async fn parse_api_error<T>(resp: reqwest::Response) -> Result<T, FactoryClientError> {
    let status = resp.status();
    match ApiErrorResponseValue::from_response::<ErrorResponse>(resp).await {
        Ok(resp_parsed) => Err(FactoryClientError::APIError(APIError::ErrorResponse(
            resp_parsed,
        ))),
        Err(_) => {
            let resp_bare = http::Response::builder()
                .status(status)
                .body("response body omitted by error parsing")
                .expect("failed to rebuild response while parsing error response")
                .into();
            Err(FactoryClientError::APIError(APIError::UnexpectedResponse(
                resp_bare,
            )))
        },
    }
}

fn fmt_api_error(api_error: &APIError<ErrorResponse>) -> String {
    match api_error {
        APIError::ErrorResponse(error_response) => {
            let status = error_response.status();
            let details = &error_response.detail;
            format!("{status}: {details}")
        },
        APIError::UnexpectedResponse(resp) => {
            let status = resp.status();
            format!("{status}")
        },
        _ => format!("{api_error}"),
    }
}

/// Reclassify a 404 from a resource-specific endpoint as
/// [`FactoryClientError::NotFound`].
///
/// Only callers where a 404 unambiguously means the requested resource does
/// not exist (such as [`FactoryClientTrait::get_factory_run`]) should apply this. A
/// 404 from a listing endpoint or from a misconfigured base URL is a route or
/// configuration error, not a missing resource, and is left as the underlying
/// API error so the message describes what is actually wrong.
fn not_found_on_404(err: FactoryClientError) -> FactoryClientError {
    match err {
        FactoryClientError::APIError(api)
            if api.status() == Some(reqwest::StatusCode::NOT_FOUND) =>
        {
            FactoryClientError::NotFound
        },
        other => other,
    }
}

/// Classify a single-run resource error into the typed variants that the
/// cancel verb's exit-code space distinguishes.
///
/// Applied by [`FactoryClientTrait::cancel_factory_run`], whose caller must
/// tell apart a missing run, an auth rejection, a server-side fault, and a 200
/// whose body did not come from Factory Service. Builds on [`not_found_on_404`]
/// for the 404 case. `get_factory_run` and `get_factory_run_logs` call only
/// [`not_found_on_404`], and `list_factory_runs` calls neither.
fn classify_run_error(err: FactoryClientError) -> FactoryClientError {
    let api = match not_found_on_404(err) {
        FactoryClientError::APIError(api) => api,
        // NotFound, Transport, and the typed variants are already classified.
        other => return other,
    };

    match api.status().map(|status| status.as_u16()) {
        // Auth failures are never retryable; keep them distinct from 5xx.
        Some(401 | 403) => FactoryClientError::AuthRejected(api),
        // 5xx is a service fault. 422 only arises from a non-integer path
        // (FastAPI request validation), which an `i64` never produces, so it is
        // mapped here defensively rather than left as a generic API error. 409
        // is the cancel endpoint's "the coordinator does not know the run
        // yet, its dispatch is in flight" answer, which the spec documents as
        // retry with backoff.
        Some(409 | 422 | 500..=599) => FactoryClientError::Server(api),
        // Everything else (a non-auth 4xx, or a 200 whose body did not parse as
        // a `RunResponse`) degrades to the generic API error.
        _ => FactoryClientError::APIError(api),
    }
}

// ---------------------------------------------------------------------------
// FactoryRunId
// ---------------------------------------------------------------------------

/// The ID of a Flox Factory run.
///
/// Server run IDs are positive `i64`. Parsing rejects zero, negative,
/// non-numeric, and out-of-range values, so a holder only ever carries an ID
/// the server could have assigned.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FactoryRunId(i64);

impl From<FactoryRunId> for i64 {
    fn from(id: FactoryRunId) -> Self {
        id.0
    }
}

/// Rejection of a string that does not name a possible Factory run ID.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
#[error("Invalid Flox Factory run ID '{0}'; expected a positive integer.")]
pub struct ParseFactoryRunIdError(String);

impl FromStr for FactoryRunId {
    type Err = ParseFactoryRunIdError;

    /// Accept only a positive `i64`. Parsing as `i64` first rejects values
    /// above `i64::MAX` as overflow rather than wrapping them onto the wire.
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.parse::<i64>() {
            Ok(id) if id >= 1 => Ok(FactoryRunId(id)),
            _ => Err(ParseFactoryRunIdError(s.to_string())),
        }
    }
}

impl fmt::Display for FactoryRunId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

// ---------------------------------------------------------------------------
// FactoryRunFilters
// ---------------------------------------------------------------------------

/// Server-side filters for [`FactoryClientTrait::list_factory_runs`], one field per
/// query parameter.
///
/// Every field holds an already-parsed value: the prefix and system fields are
/// the generated newtypes, which the schema pins as non-empty, while the status
/// vocabulary and the `since` instant are parsed at the CLI flag boundary.
/// Empty collections and `None` mean "no
/// filter": a default `FactoryRunFilters` requests every run, and the emitted
/// request omits the filter parameters entirely, so it is byte-identical to an
/// unfiltered call. The server ORs the values within a field (any match) and
/// ANDs across fields (all must match).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct FactoryRunFilters {
    /// Match runs whose effective status is any of these.
    pub status: Vec<EffectiveRunStatus>,
    /// Match runs for any of these systems, compared exactly. The server owns
    /// the system vocabulary and rejects a name outside it.
    pub system: Vec<SystemItem>,
    /// Match runs whose `<catalog>/<attr_path>` contains any of these terms,
    /// ignoring case.
    pub pkg_path: Vec<PkgPathItem>,
    /// Match runs whose source commit SHA starts with any of these prefixes.
    pub source_commit_sha: Vec<SourceCommitShaItem>,
    /// Restrict to runs created at or after this instant. Resolving a time
    /// expression to an instant is the caller's job, so every page of one
    /// listing is evaluated against the same bound.
    pub since: Option<DateTime<Utc>>,
}

// ---------------------------------------------------------------------------
// FactoryClientTrait
// ---------------------------------------------------------------------------

/// The client interface for the Factory's run endpoints, implemented for
/// [`FloxhubClient`].
///
/// Methods return domain types (`ResultsPage<RunResponse>`, `RunResponse`,
/// `RunDetailResponse`, `ByteStream`) and domain errors
/// (`FactoryClientError`), keeping generated HTTP types contained within the
/// `floxhub-client` crate.
#[allow(async_fn_in_trait)]
pub trait FactoryClientTrait {
    /// Return all Factory runs across pages, narrowed by `filters`.
    async fn list_factory_runs(
        &self,
        filters: &FactoryRunFilters,
    ) -> Result<ResultsPage<RunResponse>, FactoryClientError>;

    /// Fetch a single Factory run by its ID, with the outputs it published.
    async fn get_factory_run(
        &self,
        run_id: FactoryRunId,
    ) -> Result<RunDetailResponse, FactoryClientError>;

    /// Cancel a single Factory run by its ID (DELETE).
    ///
    /// Idempotent: a satisfied-intent cancel returns the run with its
    /// effective `status`; the caller reads that field to distinguish a
    /// just-initiated cancellation from an already-terminal run.
    async fn cancel_factory_run(
        &self,
        run_id: FactoryRunId,
    ) -> Result<RunResponse, FactoryClientError>;

    /// Proxy the raw log stream for a Factory run.
    async fn get_factory_run_logs(
        &self,
        run_id: FactoryRunId,
    ) -> Result<ByteStream, FactoryClientError>;
}

// ---------------------------------------------------------------------------
// FactoryClientTrait implementation for FloxhubClient
// ---------------------------------------------------------------------------

impl FactoryClientTrait for crate::FloxhubClient {
    async fn list_factory_runs(
        &self,
        filters: &FactoryRunFilters,
    ) -> Result<ResultsPage<RunResponse>, FactoryClientError> {
        // Map empty collections to None so an unfiltered call omits the query
        // parameter entirely. These references are Copy, so the per-page
        // closure reuses them each call.
        let status = (!filters.status.is_empty()).then_some(&filters.status);
        let system = (!filters.system.is_empty()).then_some(&filters.system);
        let pkg_path = (!filters.pkg_path.is_empty()).then_some(&filters.pkg_path);
        let source_commit_sha =
            (!filters.source_commit_sha.is_empty()).then_some(&filters.source_commit_sha);
        let since = filters.since.as_ref();

        let stream = make_depaging_stream(
            |page_number, page_size| async move {
                let response = self
                    .factory
                    .list_runs_api_v1_factory_runs_get(
                        None,
                        // The Factory API types `page` as `i64`.
                        Some(page_number as i64),
                        NonZeroU64::new(page_size),
                        pkg_path,
                        None,
                        since,
                        None,
                        source_commit_sha,
                        status,
                        system,
                    )
                    .await
                    .map_api_error()
                    .await?
                    .into_inner();

                Ok::<_, FactoryClientError>((response.total, response.runs))
            },
            FACTORY_PAGE_SIZE,
        );

        let (count, results) = collect_all_results(stream).await?;
        Ok(ResultsPage { results, count })
    }

    async fn get_factory_run(
        &self,
        run_id: FactoryRunId,
    ) -> Result<RunDetailResponse, FactoryClientError> {
        // A 404 on this resource-specific endpoint means the run ID does not
        // exist; reclassify it so the `status` verb can report it as such. Other
        // endpoints leave a 404 as the underlying API error.
        Ok(self
            .factory
            .get_run_api_v1_factory_runs_run_id_get(run_id.into())
            .await
            .map_api_error()
            .await
            .map_err(not_found_on_404)?
            .into_inner())
    }

    async fn cancel_factory_run(
        &self,
        run_id: FactoryRunId,
    ) -> Result<RunResponse, FactoryClientError> {
        // The slice's one destructive call. Every HTTP and transport outcome is
        // classified here so the verb can map each to a distinct exit code
        // without re-inspecting raw responses at the call site.
        Ok(self
            .factory
            .cancel_run_api_v1_factory_runs_run_id_delete(run_id.into())
            .await
            .map_api_error()
            .await
            .map_err(classify_run_error)?
            .into_inner())
    }

    async fn get_factory_run_logs(
        &self,
        run_id: FactoryRunId,
    ) -> Result<ByteStream, FactoryClientError> {
        // A 404 on this resource-specific endpoint means there are no logs to
        // serve: the run does not exist, was never dispatched, or its
        // coordinator counterpart is gone. Reclassify it so the caller can say
        // so. Other endpoints leave a 404 as the underlying API error.
        Ok(self
            .factory
            .get_run_logs_api_v1_factory_runs_run_id_logs_get(run_id.into())
            .await
            .map_api_error()
            .await
            .map_err(not_found_on_404)?
            .into_inner())
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
pub mod tests {
    use std::collections::BTreeMap;

    use http::{HeaderMap, StatusCode};
    use httpmock::MockServer;
    use serde_json::json;

    use super::*;
    use crate::client::test_helpers::client_config;
    use crate::{AccessToken, AuthContext, FloxhubClientConfig, FloxhubMockMode};

    /// A `since` bound, spelled as both the parsed filter value and the query
    /// param it is expected to reach the wire as. Using one string for both
    /// pins the serialization the server's `format: date-time` requires.
    const SINCE: &str = "2026-07-17T12:00:00Z";

    /// Build a bearer credential for tests. A personal access token is just a
    /// string, so no JWT construction is needed to test header handling.
    fn make_test_auth(secret: &str) -> AuthContext {
        AuthContext::from_access_token(AccessToken::new(secret.to_string()))
    }

    #[test]
    fn run_id_accepts_the_positive_i64_range() {
        assert_eq!("1".parse::<FactoryRunId>().map(i64::from), Ok(1));
        assert_eq!(
            i64::MAX.to_string().parse::<FactoryRunId>().map(i64::from),
            Ok(i64::MAX)
        );
    }

    #[test]
    fn run_id_rejects_zero_negative_overflow_and_garbage() {
        assert!("0".parse::<FactoryRunId>().is_err());
        assert!("-1".parse::<FactoryRunId>().is_err());
        assert!(u64::MAX.to_string().parse::<FactoryRunId>().is_err());
        assert!("abc".parse::<FactoryRunId>().is_err());
    }

    /// Exercise `list_factory_runs` against a mock server, asserting:
    /// 1. The Authorization header carries the token supplied at construction.
    /// 2. The paginated response collapses into a `ResultsPage` correctly.
    #[tokio::test]
    async fn list_factory_runs_sends_auth_header_and_deserialises_response() {
        let server = MockServer::start_async().await;

        let auth = make_test_auth("flox_pat_test");
        let expected_header = "bearer flox_pat_test";

        let mock = server.mock(|when, then| {
            when.method("GET")
                .path("/api/v1/factory/runs")
                .header("authorization", expected_header);
            then.status(200).json_body(json!({
                "runs": [],
                "page": 1,
                "page_size": 20,
                "total": 0
            }));
        });

        let config = FloxhubClientConfig {
            base_url: server.base_url(),
            auth_context: auth,
            ..client_config(&server.base_url())
        };
        let client = crate::FloxhubClient::new(config).unwrap();
        let result = client
            .list_factory_runs(&FactoryRunFilters::default())
            .await
            .unwrap();

        mock.assert();
        assert_eq!(result, ResultsPage {
            results: vec![],
            count: Some(0),
        });
    }

    /// Verify `list_factory_runs` forwards each status as a repeated `status` query
    /// param; the server ORs them.
    #[tokio::test]
    async fn list_factory_runs_forwards_status_filter() {
        let server = MockServer::start_async().await;

        let mock = server.mock(|when, then| {
            when.method("GET")
                .path("/api/v1/factory/runs")
                .query_param("status", "running")
                .query_param("status", "failed");
            then.status(200).json_body(json!({
                "runs": [],
                "page": 0,
                "page_size": 50,
                "total": 0
            }));
        });

        let config = FloxhubClientConfig {
            base_url: server.base_url(),
            ..client_config(&server.base_url())
        };
        let client = crate::FloxhubClient::new(config).unwrap();
        let filters = FactoryRunFilters {
            status: vec![EffectiveRunStatus::Running, EffectiveRunStatus::Failed],
            ..Default::default()
        };
        let result = client.list_factory_runs(&filters).await.unwrap();

        mock.assert();
        assert_eq!(result, ResultsPage {
            results: vec![],
            count: Some(0),
        });
    }

    /// Verify `list_factory_runs` forwards the system, pkg_path, source_commit_sha,
    /// and since filters as query params.
    #[tokio::test]
    async fn list_factory_runs_forwards_remaining_filter_params() {
        let server = MockServer::start_async().await;

        let mock = server.mock(|when, then| {
            when.method("GET")
                .path("/api/v1/factory/runs")
                .query_param("system", "aarch64-darwin")
                .query_param("pkg_path", "hello")
                .query_param("source_commit_sha", "abc123")
                .query_param("since", SINCE);
            then.status(200).json_body(json!({
                "runs": [],
                "page": 0,
                "page_size": 50,
                "total": 0
            }));
        });

        let config = FloxhubClientConfig {
            base_url: server.base_url(),
            ..client_config(&server.base_url())
        };
        let client = crate::FloxhubClient::new(config).unwrap();
        let filters = FactoryRunFilters {
            system: vec!["aarch64-darwin".parse().unwrap()],
            pkg_path: vec!["hello".parse().unwrap()],
            source_commit_sha: vec!["abc123".parse().unwrap()],
            since: Some(SINCE.parse().unwrap()),
            ..Default::default()
        };
        let result = client.list_factory_runs(&filters).await.unwrap();

        mock.assert();
        assert_eq!(result, ResultsPage {
            results: vec![],
            count: Some(0),
        });
    }

    /// The filters are re-sent on every page, not just the first. The depaging
    /// loop holds them across iterations, so a change that dropped them after
    /// page one would return unfiltered runs presented as matches: a wrong
    /// answer with no error to signal it.
    #[tokio::test]
    async fn list_factory_runs_forwards_filters_on_every_page() {
        let server = MockServer::start_async().await;

        // A full page is what makes the loop ask for a second one, and the
        // total must exceed one page so it does not stop on the count check.
        let full_page: Vec<serde_json::Value> = (0..200)
            .map(|_| valid_run_json(EffectiveRunStatus::Completed))
            .collect();

        let page_zero = server.mock(|when, then| {
            when.method("GET")
                .path("/api/v1/factory/runs")
                .query_param("page", "0")
                .query_param("status", "running")
                .query_param("system", "aarch64-darwin")
                .query_param("pkg_path", "hello")
                .query_param("source_commit_sha", "abc123")
                .query_param("since", SINCE);
            then.status(200).json_body(json!({
                "runs": full_page,
                "page": 0,
                "page_size": 200,
                "total": 201
            }));
        });

        let page_one = server.mock(|when, then| {
            when.method("GET")
                .path("/api/v1/factory/runs")
                .query_param("page", "1")
                .query_param("status", "running")
                .query_param("system", "aarch64-darwin")
                .query_param("pkg_path", "hello")
                .query_param("source_commit_sha", "abc123")
                .query_param("since", SINCE);
            then.status(200).json_body(json!({
                "runs": [valid_run_json(EffectiveRunStatus::Completed)],
                "page": 1,
                "page_size": 200,
                "total": 201
            }));
        });

        let config = FloxhubClientConfig {
            base_url: server.base_url(),
            ..client_config(&server.base_url())
        };
        let client = crate::FloxhubClient::new(config).unwrap();
        let filters = FactoryRunFilters {
            status: vec![EffectiveRunStatus::Running],
            system: vec!["aarch64-darwin".parse().unwrap()],
            pkg_path: vec!["hello".parse().unwrap()],
            source_commit_sha: vec!["abc123".parse().unwrap()],
            since: Some(SINCE.parse().unwrap()),
        };
        let result = client.list_factory_runs(&filters).await.unwrap();

        // The second mock only matches a request carrying the filters, so both
        // assertions passing is what proves they survived the page boundary.
        page_zero.assert();
        page_one.assert();
        assert_eq!(result.count, Some(201));
        assert_eq!(result.results.len(), 201);
    }

    /// A default (empty) `FactoryRunFilters` sends no filter query params, so the
    /// request is byte-identical to an unfiltered call.
    #[tokio::test]
    async fn list_factory_runs_empty_filters_send_no_filter_params() {
        let server = MockServer::start_async().await;

        let mock = server.mock(|when, then| {
            when.method("GET")
                .path("/api/v1/factory/runs")
                .query_param_missing("status")
                .query_param_missing("system")
                .query_param_missing("pkg_path")
                .query_param_missing("source_commit_sha")
                .query_param_missing("since");
            then.status(200).json_body(json!({
                "runs": [],
                "page": 0,
                "page_size": 50,
                "total": 0
            }));
        });

        let config = FloxhubClientConfig {
            base_url: server.base_url(),
            ..client_config(&server.base_url())
        };
        let client = crate::FloxhubClient::new(config).unwrap();
        let result = client
            .list_factory_runs(&FactoryRunFilters::default())
            .await
            .unwrap();

        mock.assert();
        assert_eq!(result, ResultsPage {
            results: vec![],
            count: Some(0),
        });
    }

    /// Verify extra headers are forwarded on factory requests.
    #[tokio::test]
    async fn extra_headers_set_on_all_requests() {
        let mut extra_headers: BTreeMap<String, String> = BTreeMap::new();
        extra_headers.insert("flox-test".to_string(), "test-value".to_string());
        extra_headers.insert("flox-test2".to_string(), "test-value2".to_string());

        let server = MockServer::start_async().await;
        let mock = server.mock(|when, then| {
            when.header("flox-test", "test-value")
                .and(|when| when.header("flox-test2", "test-value2"));
            then.status(200).json_body(json!({
                "runs": [],
                "page": 1,
                "page_size": 20,
                "total": 0
            }));
        });

        let config = FloxhubClientConfig {
            extra_headers,
            ..client_config(&server.base_url())
        };

        let client = crate::FloxhubClient::new(config).unwrap();
        let _ = client
            .list_factory_runs(&FactoryRunFilters::default())
            .await;
        mock.assert();
    }

    // -------------------------------------------------------------------------
    // FactoryClientError / MapApiErrorExt tests
    // -------------------------------------------------------------------------

    #[tokio::test]
    async fn map_api_error_ok() {
        let expected = 1234u32;
        let result: Result<u32, APIError<ErrorResponse>> = Ok(expected);
        let mapped = result.map_api_error().await.unwrap();
        assert_eq!(mapped, expected);
    }

    #[tokio::test]
    async fn map_api_error_known_error_response() {
        let status = StatusCode::FORBIDDEN;
        let error_body = ErrorResponse {
            detail: "context specific message".to_string(),
        };

        let mut headers = HeaderMap::new();
        headers.insert("content-type", "application/json".parse().unwrap());
        let resp_val = ResponseValue::new(error_body.clone(), status, headers);

        let result: Result<(), APIError<ErrorResponse>> = Err(APIError::ErrorResponse(resp_val));
        let err = result.map_api_error().await.unwrap_err();
        assert_eq!(err.to_string(), "403 Forbidden: context specific message");
    }

    #[tokio::test]
    async fn map_api_error_unexpected_response_parsed() {
        let status = StatusCode::FORBIDDEN;
        let body = serde_json::json!({
            "detail": "context specific message",
        });
        let resp = http::Response::builder()
            .status(status)
            .header("content-type", "application/json")
            .body(body.to_string())
            .unwrap()
            .into();

        let result: Result<(), APIError<ErrorResponse>> = Err(APIError::UnexpectedResponse(resp));
        let err = result.map_api_error().await.unwrap_err();
        assert_eq!(err.to_string(), "403 Forbidden: context specific message");
    }

    #[tokio::test]
    async fn map_api_error_unexpected_response_unparsed_text() {
        let status = StatusCode::FORBIDDEN;
        let body = "not valid JSON";
        let resp = http::Response::builder()
            .status(status)
            .body(body.to_string())
            .unwrap()
            .into();

        let result: Result<(), APIError<ErrorResponse>> = Err(APIError::UnexpectedResponse(resp));
        let err = result.map_api_error().await.unwrap_err();
        assert_eq!(err.to_string(), "403 Forbidden");
    }

    #[tokio::test]
    async fn map_api_error_unexpected_response_unparsed_json() {
        let status = StatusCode::FORBIDDEN;
        let body = serde_json::json!({
            "something": "else",
        });
        let resp = http::Response::builder()
            .status(status)
            .body(body.to_string())
            .unwrap()
            .into();

        let result: Result<(), APIError<ErrorResponse>> = Err(APIError::UnexpectedResponse(resp));
        let err = result.map_api_error().await.unwrap_err();
        assert_eq!(err.to_string(), "403 Forbidden");
    }

    #[tokio::test]
    async fn map_api_error_does_not_collapse_404_error_response() {
        // The shared funnel no longer treats a 404 as a missing resource; only
        // resource-specific callers (get_factory_run) do that. A 404 here stays an
        // APIError carrying the server detail.
        let status = StatusCode::NOT_FOUND;
        let error_body = ErrorResponse {
            detail: "Run not found".to_string(),
        };

        let mut headers = HeaderMap::new();
        headers.insert("content-type", "application/json".parse().unwrap());
        let resp_val = ResponseValue::new(error_body, status, headers);

        let result: Result<(), APIError<ErrorResponse>> = Err(APIError::ErrorResponse(resp_val));
        let err = result.map_api_error().await.unwrap_err();
        assert_eq!(err.to_string(), "404 Not Found: Run not found");
    }

    #[tokio::test]
    async fn map_api_error_does_not_collapse_404_unexpected_response() {
        let status = StatusCode::NOT_FOUND;
        let resp = http::Response::builder()
            .status(status)
            .body("Run not found".to_string())
            .unwrap()
            .into();

        let result: Result<(), APIError<ErrorResponse>> = Err(APIError::UnexpectedResponse(resp));
        let err = result.map_api_error().await.unwrap_err();
        assert_eq!(err.to_string(), "404 Not Found");
    }

    #[tokio::test]
    async fn map_api_error_communication_error_is_transport() {
        // A deterministic transport failure: port 0 is never a valid
        // connection target, so the request always fails at the transport
        // layer, with no reliance on a particular port being closed.
        let transport_err = reqwest::get("http://127.0.0.1:0").await.unwrap_err();

        let result: Result<(), APIError<ErrorResponse>> =
            Err(APIError::CommunicationError(transport_err));
        let err = result.map_api_error().await.unwrap_err();
        assert!(
            matches!(err, FactoryClientError::Transport(_)),
            "expected Transport, got {err:?}"
        );
        // The classification drops progenitor's URL-bearing transport text.
        assert_eq!(err.to_string(), "could not reach the Flox Factory");
    }

    #[tokio::test]
    async fn get_factory_run_maps_404_to_not_found() {
        // On a resource-specific endpoint a 404 unambiguously means the run
        // does not exist, so get_factory_run classifies it as NotFound.
        let server = MockServer::start_async().await;
        let mock = server.mock(|when, then| {
            when.method("GET")
                .path(format!("/api/v1/factory/runs/{RUN_ID}"));
            then.status(404)
                .json_body(json!({ "detail": "Run not found" }));
        });

        let config = FloxhubClientConfig {
            base_url: server.base_url(),
            ..client_config(&server.base_url())
        };
        let client = crate::FloxhubClient::new(config).unwrap();
        let err = client
            .get_factory_run(FactoryRunId(RUN_ID))
            .await
            .unwrap_err();

        mock.assert();
        assert!(
            matches!(err, FactoryClientError::NotFound),
            "expected NotFound, got {err:?}"
        );
    }

    // -------------------------------------------------------------------------
    // cancel_factory_run / classify_run_error
    //
    // Each test drives `cancel_factory_run` against a mock and asserts the DELETE
    // outcome maps to the right `FactoryClientError` variant — the exhaustive
    // coverage of the classification the verb's exit-code space depends on.
    // -------------------------------------------------------------------------

    /// The run ID every single-run mock in this module serves.
    const RUN_ID: i64 = 7;

    /// A complete `RunResponse` body with the given effective `status`, built
    /// from the typed `RunResponse` and serialized so the wire fixture fails
    /// loudly if a required field is added or changed, rather than silently
    /// omitting it and parsing a degenerate body.
    fn valid_run_json(status: EffectiveRunStatus) -> serde_json::Value {
        serde_json::to_value(RunResponse {
            attr_path: "hello".to_string(),
            run_id: RUN_ID,
            build_type: "nixpkgs".to_string(),
            catalog_name: "my-catalog".to_string(),
            created_at: "2025-01-01T00:00:00Z".parse().unwrap(),
            exit_code: None,
            nixpkgs_revision: "deadbeef1234567890deadbeef1234567890dead".to_string(),
            published_package: None,
            rerun_of: None,
            source_commit_sha: "a1b2c3d4e5f6a1b2c3d4e5f6a1b2c3d4e5f6a1b2".to_string(),
            source_repo_url: "https://github.com/example/repo".to_string(),
            status,
            system: "x86_64-linux".to_string(),
            task: None,
            // Trigger provenance isn't under test here.
            trigger: None,
        })
        .expect("RunResponse serializes")
    }

    /// Start a mock server returning `status`/`body` for the single-run DELETE,
    /// then call `cancel_factory_run` and return its result.
    async fn cancel_factory_run_against_mock(
        status: u16,
        body: serde_json::Value,
    ) -> Result<RunResponse, FactoryClientError> {
        let server = MockServer::start_async().await;
        let mock = server.mock(|when, then| {
            when.method("DELETE")
                .path(format!("/api/v1/factory/runs/{RUN_ID}"));
            then.status(status).json_body(body);
        });

        let config = FloxhubClientConfig {
            base_url: server.base_url(),
            ..client_config(&server.base_url())
        };
        let client = crate::FloxhubClient::new(config).unwrap();
        let result = client.cancel_factory_run(FactoryRunId(RUN_ID)).await;

        mock.assert();
        result
    }

    #[tokio::test]
    async fn cancel_factory_run_returns_run_on_200() {
        // A satisfied cancel returns the run; the caller reads the effective
        // `status` to tell a fresh cancellation from an already-terminal run.
        let run =
            cancel_factory_run_against_mock(200, valid_run_json(EffectiveRunStatus::Cancelled))
                .await
                .unwrap();
        let expected = RunResponse {
            attr_path: "hello".to_string(),
            run_id: RUN_ID,
            build_type: "nixpkgs".to_string(),
            catalog_name: "my-catalog".to_string(),
            created_at: "2025-01-01T00:00:00Z".parse().unwrap(),
            exit_code: None,
            nixpkgs_revision: "deadbeef1234567890deadbeef1234567890dead".to_string(),
            published_package: None,
            rerun_of: None,
            source_commit_sha: "a1b2c3d4e5f6a1b2c3d4e5f6a1b2c3d4e5f6a1b2".to_string(),
            source_repo_url: "https://github.com/example/repo".to_string(),
            status: EffectiveRunStatus::Cancelled,
            system: "x86_64-linux".to_string(),
            task: None,
            trigger: None,
        };
        assert_eq!(run, expected);
    }

    #[tokio::test]
    async fn cancel_factory_run_maps_404_to_not_found() {
        let err = cancel_factory_run_against_mock(404, json!({ "detail": "Run not found" }))
            .await
            .unwrap_err();
        assert!(
            matches!(err, FactoryClientError::NotFound),
            "expected NotFound, got {err:?}"
        );
    }

    #[tokio::test]
    async fn cancel_factory_run_maps_401_to_auth_rejected() {
        let err = cancel_factory_run_against_mock(401, json!({ "detail": "Unauthorized" }))
            .await
            .unwrap_err();
        assert!(
            matches!(err, FactoryClientError::AuthRejected(_)),
            "expected AuthRejected, got {err:?}"
        );
    }

    #[tokio::test]
    async fn cancel_factory_run_maps_403_to_auth_rejected() {
        let err = cancel_factory_run_against_mock(403, json!({ "detail": "Forbidden" }))
            .await
            .unwrap_err();
        assert!(
            matches!(err, FactoryClientError::AuthRejected(_)),
            "expected AuthRejected, got {err:?}"
        );
    }

    #[tokio::test]
    async fn cancel_factory_run_maps_502_to_server() {
        let err = cancel_factory_run_against_mock(
            502,
            json!({ "detail": "Build Coordinator unreachable" }),
        )
        .await
        .unwrap_err();
        assert!(
            matches!(err, FactoryClientError::Server(_)),
            "expected Server, got {err:?}"
        );
        // The typed variant still renders the server's own `detail`, so callers
        // like `flox factory status` keep the diagnostic context.
        assert!(
            err.to_string().contains("Build Coordinator unreachable"),
            "expected the server detail to survive, got {err}"
        );
    }

    #[tokio::test]
    async fn cancel_factory_run_maps_409_to_server() {
        let err = cancel_factory_run_against_mock(
            409,
            json!({ "detail": "Run registration still in flight" }),
        )
        .await
        .unwrap_err();
        assert!(
            matches!(err, FactoryClientError::Server(_)),
            "expected Server, got {err:?}"
        );
    }

    #[tokio::test]
    async fn cancel_factory_run_maps_422_to_server() {
        let err = cancel_factory_run_against_mock(422, json!({ "detail": "Unprocessable" }))
            .await
            .unwrap_err();
        assert!(
            matches!(err, FactoryClientError::Server(_)),
            "expected Server, got {err:?}"
        );
    }

    #[tokio::test]
    async fn cancel_factory_run_maps_200_wrong_shape_to_api_error() {
        // A 200 whose body is not a `RunResponse` degrades to the generic API
        // error rather than escalating to a bespoke variant; the verb reports it
        // as a retryable service error.
        let err = cancel_factory_run_against_mock(200, json!({ "unexpected": "shape" }))
            .await
            .unwrap_err();
        assert!(
            matches!(err, FactoryClientError::APIError(_)),
            "expected APIError, got {err:?}"
        );
    }

    #[tokio::test]
    async fn cancel_factory_run_maps_connection_failure_to_transport() {
        // Port 0 is never a valid connection target, so the DELETE always fails
        // at the transport layer regardless of which ports are closed.
        let config = FloxhubClientConfig {
            base_url: "http://127.0.0.1:0".to_string(),
            ..client_config("http://127.0.0.1:0")
        };
        let client = crate::FloxhubClient::new(config).unwrap();
        let err = client
            .cancel_factory_run(FactoryRunId(7))
            .await
            .unwrap_err();
        assert!(
            matches!(err, FactoryClientError::Transport(_)),
            "expected Transport, got {err:?}"
        );
    }

    #[tokio::test]
    async fn get_factory_run_logs_maps_404_to_not_found() {
        // The logs endpoint returns 404 when the run does not exist, was
        // never dispatched (no task), or the coordinator itself 404s. All three
        // mean "no logs available", so get_factory_run_logs classifies the 404 as
        // NotFound and lets the verb render a cause-agnostic message.
        let server = MockServer::start_async().await;
        let mock = server.mock(|when, then| {
            when.method("GET").path("/api/v1/factory/runs/7/logs");
            then.status(404)
                .json_body(json!({ "detail": "Run not found" }));
        });

        let config = FloxhubClientConfig {
            base_url: server.base_url(),
            ..client_config(&server.base_url())
        };
        let client = crate::FloxhubClient::new(config).unwrap();
        // `ByteStream` is not `Debug`, so destructure rather than `unwrap_err`.
        let Err(err) = client.get_factory_run_logs(FactoryRunId(7)).await else {
            panic!("expected an error, got an Ok stream");
        };

        mock.assert();
        assert!(
            matches!(err, FactoryClientError::NotFound),
            "expected NotFound, got {err:?}"
        );
    }

    #[tokio::test]
    async fn list_factory_runs_404_is_not_collapsed_to_not_found() {
        // A 404 on the listing endpoint is a route or configuration error, not
        // a missing resource, so it is left as the underlying API error rather
        // than reported as NotFound.
        let server = MockServer::start_async().await;
        let _mock = server.mock(|when, then| {
            when.method("GET").path("/api/v1/factory/runs");
            then.status(404).json_body(json!({ "detail": "Not Found" }));
        });

        let config = FloxhubClientConfig {
            base_url: server.base_url(),
            ..client_config(&server.base_url())
        };
        let client = crate::FloxhubClient::new(config).unwrap();
        let err = client
            .list_factory_runs(&FactoryRunFilters::default())
            .await
            .unwrap_err();

        assert!(
            matches!(err, FactoryClientError::APIError(_)),
            "expected APIError, got {err:?}"
        );
    }

    #[tokio::test]
    async fn map_api_error_other() {
        let msg = "something bad".to_string();
        let result: Result<(), APIError<ErrorResponse>> =
            Err(APIError::InvalidRequest(msg.clone()));

        let err = result.map_api_error().await.unwrap_err();
        assert_eq!(err.to_string(), "Invalid Request: something bad");
    }

    /// Verify that a `list_factory_runs` call routes through the shared MockGuard
    /// in Replay mode — proving that the factory inner client respects
    /// `FloxhubMockMode::Replay` without extra wiring.
    #[tokio::test]
    async fn list_factory_runs_routes_through_mock_guard_in_replay_mode() {
        // Use a temporary directory to write and replay a recording.
        let tmp = tempfile::tempdir().unwrap();
        let recording_path = tmp.path().join("factory_mock.json");

        // Record phase: start a real mock server, configure FloxhubClient
        // in Record mode, call list_factory_runs, and let the guard write the file.
        {
            let server = MockServer::start_async().await;
            let _mock = server.mock(|when, then| {
                when.method("GET").path("/api/v1/factory/runs");
                then.status(200).json_body(json!({
                    "runs": [],
                    "page": 1,
                    "page_size": 20,
                    "total": 0
                }));
            });

            let config = FloxhubClientConfig {
                base_url: server.base_url(),
                mock_mode: FloxhubMockMode::Record(recording_path.clone()),
                ..client_config(&server.base_url())
            };
            let client = crate::FloxhubClient::new(config).unwrap();
            let result = client
                .list_factory_runs(&FactoryRunFilters::default())
                .await
                .unwrap();
            assert_eq!(result, ResultsPage {
                results: vec![],
                count: Some(0),
            });
            // Drop client to flush the recording.
        }

        // The recording file must exist before we replay.
        assert!(
            recording_path.exists(),
            "recording file not written: {:?}",
            recording_path
        );

        // Replay phase: FloxhubClient in Replay mode, no real server needed.
        {
            let config = FloxhubClientConfig {
                // Any URL; the mock guard intercepts the request.
                base_url: "http://localhost:0".to_string(),
                mock_mode: FloxhubMockMode::Replay(recording_path),
                ..client_config("http://localhost:0")
            };
            let client = crate::FloxhubClient::new(config).unwrap();
            let result = client
                .list_factory_runs(&FactoryRunFilters::default())
                .await
                .unwrap();
            assert_eq!(result, ResultsPage {
                results: vec![],
                count: Some(0),
            });
        }
    }
}
