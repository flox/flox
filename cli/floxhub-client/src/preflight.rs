//! FloxEM validation of a proposed environment before Git publication.
use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use reqwest::StatusCode;
use serde::Deserialize;
use thiserror::Error;
use uuid::Uuid;

use crate::{FloxhubClient, PackageSystem};

pub(crate) struct PreflightClient {
    pub http: reqwest::Client,
    pub authorize: Arc<dyn Fn(&mut reqwest::Request) + Send + Sync>,
}

#[derive(Debug, Error)]
pub enum PreflightError {
    #[error("Could not contact the FloxHub validator.")]
    Request(#[from] reqwest::Error),
    #[error("The FloxHub validator returned HTTP {0}.")]
    Status(StatusCode),
    #[error("FloxHub could not validate the environment on {system}.\n{error}")]
    Build { system: String, error: String },
    #[error("FloxHub rejected the proposed lockfile.\n{0}")]
    Rejected(String),
    #[error("FloxHub validation is unavailable.\n{0}")]
    Unavailable(String),
    #[error("The environment is busy. Try again when the other edit finishes.")]
    Busy,
    #[error("FloxHub did not confirm every requested system for this change.")]
    Incomplete,
    #[error("The proposed lockfile is invalid.")]
    Lockfile(#[from] serde_json::Error),
}

#[derive(Debug, Deserialize)]
struct Profiles {
    run: String,
    dev: String,
}

#[derive(Debug, Deserialize)]
struct BuildFailure {
    system: String,
    error: String,
}

#[derive(Debug, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
enum Response {
    Built {
        preflight_id: Uuid,
        systems: BTreeMap<String, Profiles>,
    },
    Failed {
        failed: BuildFailure,
    },
    Rejected {
        detail: String,
    },
    Unavailable {
        reason: String,
    },
}

impl FloxhubClient {
    /// Send the committed lockfile, including fields unknown to this client.
    /// Never validate against a catalog replay server.
    pub async fn preflight(
        &self,
        owner: &str,
        name: &str,
        id: Uuid,
        lockfile: &str,
        targets: &[PackageSystem],
    ) -> Result<(), PreflightError> {
        let lockfile: serde_json::Value = serde_json::from_str(lockfile)?;
        let mut url = url::Url::parse(self.base_url()).map_err(|_| PreflightError::Incomplete)?;
        url.path_segments_mut()
            .map_err(|_| PreflightError::Incomplete)?
            .pop_if_empty()
            .extend([
                "floxem",
                "api",
                "v1",
                "environment",
                owner,
                name,
                "preflight",
            ]);
        let mut request = self
            .preflight
            .http
            .post(url)
            .timeout(Duration::from_secs(600 * targets.len() as u64 + 60))
            .json(&serde_json::json!({"preflight_id":id, "lockfile":lockfile}))
            .build()?;
        (self.preflight.authorize)(&mut request);
        let response = self.preflight.http.execute(request).await?;
        let status = response.status();
        if matches!(status, StatusCode::CONFLICT | StatusCode::LOCKED) {
            return Err(PreflightError::Busy);
        }
        let body = response.json::<Response>().await;
        match (status, body) {
            (
                StatusCode::OK,
                Ok(Response::Built {
                    preflight_id,
                    systems,
                }),
            ) if id == preflight_id
                && !targets.is_empty()
                && targets.iter().all(|target| {
                    systems.get(&target.to_string()).is_some_and(|p| {
                        [&p.run, &p.dev]
                            .into_iter()
                            .all(|path| path.starts_with("/nix/store/") && path.len() > 11)
                    })
                }) =>
            {
                Ok(())
            },
            (StatusCode::UNPROCESSABLE_ENTITY, Ok(Response::Failed { failed })) => {
                Err(PreflightError::Build {
                    system: failed.system,
                    error: failed.error,
                })
            },
            (StatusCode::UNPROCESSABLE_ENTITY, Ok(Response::Rejected { detail })) => {
                Err(PreflightError::Rejected(detail))
            },
            (StatusCode::SERVICE_UNAVAILABLE, Ok(Response::Unavailable { reason })) => {
                Err(PreflightError::Unavailable(reason))
            },
            (StatusCode::OK, _) => Err(PreflightError::Incomplete),
            _ => Err(PreflightError::Status(status)),
        }
    }
}

#[cfg(test)]
mod tests {
    use httpmock::MockServer;
    use serde_json::json;

    use super::*;
    use crate::client::test_helpers::client_config;

    #[tokio::test]
    async fn preflight_requires_matching_id_and_both_profiles_on_every_target() {
        let id = Uuid::new_v4();
        let profiles = json!({"run":"/nix/store/abc-run","dev":"/nix/store/abc-dev"});
        let built = json!({"status":"built","preflight_id":id,"systems":{"x86_64-linux":profiles,"aarch64-linux":profiles}});
        let lock = json!({"version":1,"extra":{"preserve":true}});
        for (status, body, ok) in [
            (200, built.clone(), true),
            (503, built, false),
            (
                200,
                json!({"status":"built","preflight_id":id,"systems":{"x86_64-linux":profiles}}),
                false,
            ),
            (
                200,
                json!({"status":"built","preflight_id":Uuid::new_v4(),"systems":{"x86_64-linux":profiles,"aarch64-linux":profiles}}),
                false,
            ),
            (
                200,
                json!({"status":"built","preflight_id":id,"systems":{"x86_64-linux":profiles,"aarch64-linux":{"run":"/nix/store/run"}}}),
                false,
            ),
            (200, json!({}), false),
        ] {
            let server = MockServer::start();
            let mock = server.mock(|when, then| {
                when.method(httpmock::Method::POST)
                    .path("/site/floxem/api/v1/environment/owner/test/preflight")
                    .json_body(json!({"preflight_id":id,"lockfile":lock}));
                then.status(status).json_body(body);
            });
            let client = FloxhubClient::new(client_config(&server.url("/site/"))).unwrap();
            let result = client
                .preflight("owner", "test", id, &lock.to_string(), &[
                    "x86_64-linux".parse().unwrap(),
                    "aarch64-linux".parse().unwrap(),
                ])
                .await;
            mock.assert();
            assert_eq!(result.is_ok(), ok, "{result:?}");
        }
    }
}
