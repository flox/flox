//! The catalog's default systems, which a manifest without `options.systems`
//! is locked for. The last answer is cached per catalog URL for when the
//! catalog can't be reached.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::str::FromStr;

use chrono::{DateTime, Utc};
use flox_core::write_atomically;
use flox_manifest::raw::RETIRED_SYSTEM;
use floxhub_client::{ApiError, DefaultSystemsAnswer, FloxhubClientError, PackageSystem};
use serde::{Deserialize, Serialize};
use thiserror::Error;
use tracing::debug;

use crate::flox::Flox;
use crate::utils::logging::discouraged_sdk_message;

const CACHE_FILE_NAME: &str = "default-systems.json";

const SET_OPTIONS_SYSTEMS: &str =
    "Set 'options.systems' in manifest.toml to lock without the default.";

#[derive(Debug, Error)]
pub enum DefaultSystemsError {
    /// Nothing is cached for this catalog URL.
    #[error(
        "Couldn't get the default systems from the catalog at {catalog_url}: {cause}\n{SET_OPTIONS_SYSTEMS}"
    )]
    Unavailable {
        catalog_url: String,
        cause: UnavailableCause,
    },
    /// A 404 can't tell an old server from a URL that isn't a catalog.
    #[error(
        "The catalog at {catalog_url} has no systems endpoint.\n\
         Its server may be older than this Flox, or the URL may not be a Flox catalog.\n\
         {SET_OPTIONS_SYSTEMS}"
    )]
    NotFound { catalog_url: String },
    #[error("The catalog at {catalog_url} has no default systems.\n{SET_OPTIONS_SYSTEMS}")]
    NoDefaultSystems { catalog_url: String },
}

/// Why the default couldn't be fetched.
#[derive(Debug, Error)]
pub enum UnavailableCause {
    #[error("{0}")]
    Connection(Box<FloxhubClientError>),
    #[error("the server answered HTTP {0}")]
    Status(u16),
    #[error("the server's answer wasn't a list of systems")]
    BadBody,
    #[error("the server's list of systems couldn't be read")]
    UnreadableSystems,
}

/// A default system Flox doesn't lock for.
#[derive(Debug, Clone, PartialEq, Error)]
enum DroppedSystem {
    #[error(
        "The catalog's default system '{0}' is unknown to this Flox. Upgrade Flox to lock for it."
    )]
    Unknown(String),
    #[error("The catalog's default system '{0}' is no longer supported by Flox.")]
    Retired(String),
}

#[derive(Debug, Serialize, Deserialize)]
struct CacheEntry {
    systems: Vec<String>,
    fetched_at: DateTime<Utc>,
}

type Cache = BTreeMap<String, CacheEntry>;

impl Flox {
    /// The systems to lock a manifest without `options.systems` for, fetched
    /// at most once per process.
    ///
    /// A 404 is an error whatever is cached.
    /// Other failures use the cached default, and fail only without one.
    pub async fn default_systems(&self) -> Result<&[String], DefaultSystemsError> {
        if let Some(systems) = self.default_systems_memo.get() {
            return Ok(systems);
        }
        let systems = self.fetch_default_systems().await?;
        // A concurrent first call may have set it; the first answer stands.
        Ok(self.default_systems_memo.get_or_init(|| systems))
    }

    async fn fetch_default_systems(&self) -> Result<Vec<String>, DefaultSystemsError> {
        let catalog_url = cache_key(self.floxhub_client.base_url());
        let systems = match self.floxhub_client.get_default_systems().await {
            Ok(DefaultSystemsAnswer::Names(names)) => self.keep_and_cache(&catalog_url, names),
            // A current server answers this way for a realm whose flags nobody
            // changed, so an older server locks as a newer one would. It can't
            // mark x86_64-darwin deprecated, so that name is dropped silently.
            Ok(DefaultSystemsAnswer::RegisteredOnly(names)) => {
                notify(format!(
                    "The catalog at {catalog_url} is older than this Flox and doesn't report default systems.\n\
                     Using every system it supports."
                ));
                let names = names.into_iter().filter(|name| name != RETIRED_SYSTEM);
                self.keep_and_cache(&catalog_url, names.collect())
            },
            Ok(DefaultSystemsAnswer::UnreadableSystems) => {
                self.cached_default(catalog_url.clone(), UnavailableCause::UnreadableSystems)?
            },
            Err(err) => match classify(err) {
                Failure::NotFound => return Err(DefaultSystemsError::NotFound { catalog_url }),
                Failure::Unavailable(cause) => self.cached_default(catalog_url.clone(), cause)?,
            },
        };
        if systems.is_empty() {
            return Err(DefaultSystemsError::NoDefaultSystems { catalog_url });
        }
        Ok(systems)
    }

    fn keep_and_cache(&self, catalog_url: &str, names: Vec<String>) -> Vec<String> {
        let (kept, dropped) = keep_lockable(names);
        for name in dropped {
            notify(name);
        }
        // Rewritten on every answer so the date is that of the last fetch.
        write_cache_entry(&self.cache_dir, catalog_url, CacheEntry {
            systems: kept.clone(),
            fetched_at: Utc::now(),
        });
        kept
    }

    /// The default cached for `catalog_url`, or the failure if there is none.
    fn cached_default(
        &self,
        catalog_url: String,
        cause: UnavailableCause,
    ) -> Result<Vec<String>, DefaultSystemsError> {
        let Some(entry) = read_cache(&self.cache_dir).remove(&catalog_url) else {
            return Err(DefaultSystemsError::Unavailable { catalog_url, cause });
        };
        notify(format!(
            "Couldn't get the default systems from the catalog at {catalog_url}: {cause}\n\
             Using the default systems fetched from it on {}.",
            entry.fetched_at.format("%Y-%m-%d")
        ));
        Ok(entry.systems)
    }
}

/// The SDK can't hand these notices back: they come from deep in locking, and
/// the lock still succeeds.
fn notify(message: impl std::fmt::Display) {
    discouraged_sdk_message(format!("! {message}"));
}

enum Failure {
    NotFound,
    Unavailable(UnavailableCause),
}

fn classify(err: FloxhubClientError) -> Failure {
    let FloxhubClientError::APIError(api_error) = &err else {
        return Failure::Unavailable(UnavailableCause::Connection(Box::new(err)));
    };
    // A 200 whose body isn't a systems answer carries no status.
    if matches!(api_error, ApiError::InvalidResponsePayload(..)) {
        return Failure::Unavailable(UnavailableCause::BadBody);
    }
    match api_error.status().map(|status| status.as_u16()) {
        Some(404) => Failure::NotFound,
        Some(status) => Failure::Unavailable(UnavailableCause::Status(status)),
        None => Failure::Unavailable(UnavailableCause::Connection(Box::new(err))),
    }
}

fn keep_lockable(names: Vec<String>) -> (Vec<String>, Vec<DroppedSystem>) {
    let mut kept = vec![];
    let mut dropped = vec![];
    for name in names {
        match PackageSystem::from_str(&name) {
            Ok(PackageSystem::Invalid) | Err(_) => dropped.push(DroppedSystem::Unknown(name)),
            Ok(_) if name == RETIRED_SYSTEM => dropped.push(DroppedSystem::Retired(name)),
            Ok(_) => kept.push(name),
        }
    }
    (kept, dropped)
}

/// Spells `https://x` and `https://x/` the same.
fn cache_key(base_url: &str) -> String {
    base_url.trim_end_matches('/').to_string()
}

fn cache_path(cache_dir: &Path) -> PathBuf {
    cache_dir.join(CACHE_FILE_NAME)
}

/// An unreadable file reads as an empty cache.
fn read_cache(cache_dir: &Path) -> Cache {
    let path = cache_path(cache_dir);
    let contents = match fs::read_to_string(&path) {
        Ok(contents) => contents,
        Err(err) => {
            debug!(path = %path.display(), %err, "no default-systems cache");
            return Cache::new();
        },
    };
    serde_json::from_str(&contents).unwrap_or_else(|err| {
        debug!(path = %path.display(), %err, "ignoring unparsable default-systems cache");
        Cache::new()
    })
}

/// Concurrent writers race to the last, which is harmless: each wrote a fresh
/// default. A failed write only loses the fallback.
fn write_cache_entry(cache_dir: &Path, key: &str, entry: CacheEntry) {
    let mut cache = read_cache(cache_dir);
    cache.insert(key.to_string(), entry);
    let path = cache_path(cache_dir);
    let result = serde_json::to_string_pretty(&cache)
        .map_err(|err| err.to_string())
        .and_then(|contents| write_atomically(&path, contents).map_err(|err| err.to_string()));
    if let Err(err) = result {
        debug!(path = %path.display(), %err, "couldn't write the default-systems cache");
    }
}

#[cfg(test)]
mod tests {
    use std::sync::OnceLock;

    use httpmock::MockServer;
    use serde_json::json;

    use super::*;
    use crate::flox::test_helpers::flox_instance;
    use crate::utils::logging::test_helpers::test_subscriber;

    const PUBLIC: [&str; 3] = ["aarch64-darwin", "aarch64-linux", "x86_64-linux"];

    fn strings(names: &[&str]) -> Vec<String> {
        names.iter().map(|name| name.to_string()).collect()
    }

    fn flox_for(server: &MockServer) -> (Flox, tempfile::TempDir) {
        let (mut flox, tempdir) = flox_instance();
        flox.floxhub_client = floxhub_client::FloxhubClient::new(
            floxhub_client::client::test_helpers::client_config(&server.base_url()),
        )
        .unwrap();
        flox.default_systems_memo = OnceLock::new();
        (flox, tempdir)
    }

    fn answer(server: &MockServer, status: u16, body: serde_json::Value) {
        server.mock(|when, then| {
            when.method("GET").path("/api/v1/catalog/info/systems");
            then.status(status).json_body(body);
        });
    }

    fn systems_body(default: &[&str], others: &[&str]) -> serde_json::Value {
        let rows = |names: &[&str], flag: bool| -> Vec<serde_json::Value> {
            names
                .iter()
                .map(|name| json!({ "name": name, "default": flag, "deprecated": false }))
                .collect()
        };
        let systems = [rows(default, true), rows(others, false)].concat();
        json!({
            "registered_systems": systems.iter().map(|row| row["name"].clone()).collect::<Vec<_>>(),
            "systems": systems,
        })
    }

    fn seed_cache(flox: &Flox, systems: &[&str]) {
        let key = cache_key(flox.floxhub_client.base_url());
        write_cache_entry(&flox.cache_dir, &key, CacheEntry {
            systems: strings(systems),
            fetched_at: "2026-11-02T10:30:00Z".parse().unwrap(),
        });
    }

    fn cached(flox: &Flox) -> Option<CacheEntry> {
        let key = cache_key(flox.floxhub_client.base_url());
        read_cache(&flox.cache_dir).remove(&key)
    }

    #[tokio::test]
    async fn public_realm_default_has_three_systems() {
        let server = MockServer::start_async().await;
        answer(&server, 200, systems_body(&PUBLIC, &[]));
        let (flox, _tempdir) = flox_for(&server);

        assert_eq!(flox.default_systems().await.unwrap(), strings(&PUBLIC));
    }

    #[tokio::test]
    async fn linux_only_realm_default_has_two_systems() {
        let server = MockServer::start_async().await;
        answer(
            &server,
            200,
            systems_body(&["aarch64-linux", "x86_64-linux"], &["aarch64-darwin"]),
        );
        let (flox, _tempdir) = flox_for(&server);

        assert_eq!(
            flox.default_systems().await.unwrap(),
            strings(&["aarch64-linux", "x86_64-linux"])
        );
    }

    #[tokio::test]
    async fn catalog_is_asked_once_per_process() {
        let server = MockServer::start_async().await;
        let mock = server.mock(|when, then| {
            when.method("GET").path("/api/v1/catalog/info/systems");
            then.status(200).json_body(systems_body(&PUBLIC, &[]));
        });
        let (flox, _tempdir) = flox_for(&server);

        flox.default_systems().await.unwrap();
        flox.default_systems().await.unwrap();

        mock.assert_calls(1);
    }

    #[tokio::test]
    async fn answer_replaces_the_cache_entry_and_stamps_the_fetch_time() {
        let server = MockServer::start_async().await;
        answer(&server, 200, systems_body(&PUBLIC, &[]));
        let (flox, _tempdir) = flox_for(&server);
        seed_cache(&flox, &["x86_64-linux"]);

        flox.default_systems().await.unwrap();

        let entry = cached(&flox).unwrap();
        assert_eq!(entry.systems, strings(&PUBLIC));
        assert!(
            entry.fetched_at > "2026-11-02T10:30:00Z".parse::<DateTime<Utc>>().unwrap(),
            "fetched_at should be the time of this fetch, got {}",
            entry.fetched_at
        );
    }

    #[tokio::test]
    async fn trailing_slash_shares_a_cache_entry() {
        let server = MockServer::start_async().await;
        answer(&server, 200, systems_body(&PUBLIC, &[]));
        let (flox, _tempdir) = flox_for(&server);

        flox.default_systems().await.unwrap();

        let cache = read_cache(&flox.cache_dir);
        assert_eq!(cache.keys().collect::<Vec<_>>(), vec![&cache_key(
            &format!("{}/", server.base_url())
        )]);
    }

    #[tokio::test]
    async fn not_found_is_an_error_even_with_a_cache() {
        let server = MockServer::start_async().await;
        answer(&server, 404, json!({ "detail": "Not Found" }));
        let (flox, _tempdir) = flox_for(&server);
        seed_cache(&flox, &PUBLIC);

        let err = flox.default_systems().await.unwrap_err();

        assert!(
            matches!(err, DefaultSystemsError::NotFound { .. }),
            "{err:?}"
        );
        let message = err.to_string();
        assert!(message.contains("older than this Flox"), "{message}");
        assert!(message.contains("may not be a Flox catalog"), "{message}");
        assert!(message.contains("options.systems"), "{message}");
    }

    fn failures() -> Vec<(&'static str, u16, serde_json::Value)> {
        vec![
            ("503", 503, json!({ "detail": "down" })),
            ("500", 500, json!({ "detail": "oops" })),
            ("401", 401, json!({ "detail": "no" })),
            ("403", 403, json!({ "detail": "no" })),
            ("407", 407, json!({ "detail": "proxy" })),
            ("429", 429, json!({ "detail": "slow down" })),
            ("unparsable 200", 200, json!("<html>login</html>")),
        ]
    }

    #[tokio::test]
    async fn other_failures_use_the_cached_default() {
        for (label, status, body) in failures() {
            let server = MockServer::start_async().await;
            answer(&server, status, body);
            let (flox, _tempdir) = flox_for(&server);
            seed_cache(&flox, &["aarch64-linux"]);
            let (subscriber, output) = test_subscriber();
            let _guard = tracing::subscriber::set_default(subscriber);

            let systems = flox.default_systems().await;

            assert_eq!(
                systems.unwrap_or_else(|err| panic!("{label}: {err}")),
                strings(&["aarch64-linux"]),
                "{label}"
            );
            let notice = output.to_string();
            assert!(notice.contains(&server.base_url()), "{label}: {notice}");
            assert!(
                notice.contains("fetched from it on 2026-11-02"),
                "{label}: {notice}"
            );
            // The cache keeps the time of the last successful fetch.
            assert_eq!(
                cached(&flox).unwrap().fetched_at,
                "2026-11-02T10:30:00Z".parse::<DateTime<Utc>>().unwrap(),
                "{label}"
            );
        }
    }

    #[tokio::test]
    async fn other_failures_without_a_cache_name_the_cause() {
        for (label, status, body) in failures() {
            let server = MockServer::start_async().await;
            answer(&server, status, body);
            let (flox, _tempdir) = flox_for(&server);

            let err = flox.default_systems().await.unwrap_err();

            let DefaultSystemsError::Unavailable { cause, .. } = &err else {
                panic!("{label}: {err:?}");
            };
            match label {
                "unparsable 200" => assert!(matches!(cause, UnavailableCause::BadBody), "{label}"),
                _ => assert!(
                    matches!(cause, UnavailableCause::Status(s) if s.to_string() == label),
                    "{label}: {cause:?}"
                ),
            }
            assert!(err.to_string().contains(&server.base_url()), "{label}");
        }
    }

    #[tokio::test]
    async fn unreachable_catalog_uses_the_cache_or_names_the_connection_failure() {
        let (mut flox, _tempdir) = flox_instance();
        flox.floxhub_client = floxhub_client::FloxhubClient::new(
            floxhub_client::client::test_helpers::client_config("http://127.0.0.1:1"),
        )
        .unwrap();
        flox.default_systems_memo = OnceLock::new();

        let err = flox.default_systems().await.unwrap_err();
        assert!(
            matches!(err, DefaultSystemsError::Unavailable {
                cause: UnavailableCause::Connection(_),
                ..
            }),
            "{err:?}"
        );

        seed_cache(&flox, &["x86_64-linux"]);
        assert_eq!(
            flox.default_systems().await.unwrap(),
            strings(&["x86_64-linux"])
        );
    }

    #[tokio::test]
    async fn empty_default_is_an_error_suggesting_options_systems() {
        let server = MockServer::start_async().await;
        answer(&server, 200, systems_body(&[], &["x86_64-linux"]));
        let (flox, _tempdir) = flox_for(&server);

        let err = flox.default_systems().await.unwrap_err();

        assert!(
            matches!(err, DefaultSystemsError::NoDefaultSystems { .. }),
            "{err:?}"
        );
        assert!(err.to_string().contains("options.systems"));
        // What the realm says now is what a later outage reports.
        assert_eq!(cached(&flox).unwrap().systems, Vec::<String>::new());
    }

    #[test]
    fn unlockable_names_are_dropped_with_a_reason_each() {
        let (kept, dropped) = keep_lockable(strings(&[
            "aarch64-darwin",
            "riscv64-linux",
            "x86_64-darwin",
            "x86_64-linux",
            "invalid",
        ]));

        assert_eq!(kept, strings(&["aarch64-darwin", "x86_64-linux"]));
        assert_eq!(dropped, vec![
            DroppedSystem::Unknown("riscv64-linux".to_string()),
            DroppedSystem::Retired("x86_64-darwin".to_string()),
            DroppedSystem::Unknown("invalid".to_string()),
        ]);
    }

    #[tokio::test]
    async fn dropped_names_are_not_cached_or_returned() {
        let server = MockServer::start_async().await;
        answer(
            &server,
            200,
            systems_body(&["riscv64-linux", "x86_64-darwin", "x86_64-linux"], &[]),
        );
        let (flox, _tempdir) = flox_for(&server);
        let (subscriber, output) = test_subscriber();
        let _guard = tracing::subscriber::set_default(subscriber);

        assert_eq!(
            flox.default_systems().await.unwrap(),
            strings(&["x86_64-linux"])
        );
        assert_eq!(cached(&flox).unwrap().systems, strings(&["x86_64-linux"]));
        assert_eq!(
            output.to_string(),
            "! The catalog's default system 'riscv64-linux' is unknown to this Flox. Upgrade Flox to lock for it.\n\
             ! The catalog's default system 'x86_64-darwin' is no longer supported by Flox.\n"
        );
    }

    fn unreadable_systems_bodies() -> Vec<(&'static str, serde_json::Value)> {
        vec![
            (
                "not a list",
                json!({ "registered_systems": [], "systems": "x86_64-linux" }),
            ),
            (
                "entry without a name",
                json!({ "registered_systems": [], "systems": [{ "default": true }] }),
            ),
            (
                "entry without a default",
                json!({ "registered_systems": [], "systems": [{ "name": "x86_64-linux" }] }),
            ),
        ]
    }

    #[tokio::test]
    async fn registered_systems_are_the_default_of_a_server_without_systems() {
        let registered = json!({
            "registered_systems": ["aarch64-linux", "riscv64-linux", "x86_64-darwin", "x86_64-linux"],
        });
        for cache in [None, Some(["aarch64-darwin"])] {
            let server = MockServer::start_async().await;
            answer(&server, 200, registered.clone());
            let (flox, _tempdir) = flox_for(&server);
            if let Some(systems) = cache {
                seed_cache(&flox, &systems);
            }
            let (subscriber, output) = test_subscriber();
            let _guard = tracing::subscriber::set_default(subscriber);

            let systems = flox.default_systems().await.unwrap().to_vec();
            flox.default_systems().await.unwrap();

            let expected = strings(&["aarch64-linux", "x86_64-linux"]);
            assert_eq!(systems, expected, "{cache:?}");
            assert_eq!(cached(&flox).unwrap().systems, expected, "{cache:?}");
            let notice = format!(
                "! The catalog at {} is older than this Flox and doesn't report default systems.\n\
                 Using every system it supports.\n",
                server.base_url()
            );
            let output = output.to_string();
            assert_eq!(output.matches(&notice).count(), 1, "{cache:?}: {output}");
        }
    }

    #[tokio::test]
    async fn registered_x86_64_darwin_is_dropped_without_its_own_notice() {
        let server = MockServer::start_async().await;
        answer(
            &server,
            200,
            json!({ "registered_systems": ["x86_64-darwin", "x86_64-linux"] }),
        );
        let (flox, _tempdir) = flox_for(&server);
        let (subscriber, output) = test_subscriber();
        let _guard = tracing::subscriber::set_default(subscriber);

        let systems = flox.default_systems().await.unwrap().to_vec();

        assert_eq!(systems, strings(&["x86_64-linux"]));
        assert_eq!(
            output.to_string(),
            format!(
                "! The catalog at {} is older than this Flox and doesn't report default systems.\n\
                 Using every system it supports.\n",
                server.base_url()
            )
        );
    }

    #[tokio::test]
    async fn empty_registered_systems_are_an_error() {
        let server = MockServer::start_async().await;
        answer(
            &server,
            200,
            json!({ "registered_systems": ["x86_64-darwin"] }),
        );
        let (flox, _tempdir) = flox_for(&server);

        let err = flox.default_systems().await.unwrap_err();

        assert!(
            matches!(err, DefaultSystemsError::NoDefaultSystems { .. }),
            "{err:?}"
        );
    }

    #[tokio::test]
    async fn unreadable_systems_use_the_cached_default() {
        for (label, body) in unreadable_systems_bodies() {
            let server = MockServer::start_async().await;
            answer(&server, 200, body);
            let (flox, _tempdir) = flox_for(&server);
            seed_cache(&flox, &["aarch64-linux"]);

            let systems = flox.default_systems().await;

            assert_eq!(
                systems.unwrap_or_else(|err| panic!("{label}: {err}")),
                strings(&["aarch64-linux"]),
                "{label}"
            );
        }
    }

    #[tokio::test]
    async fn unreadable_systems_without_a_cache_is_not_too_old() {
        for (label, body) in unreadable_systems_bodies() {
            let server = MockServer::start_async().await;
            answer(&server, 200, body);
            let (flox, _tempdir) = flox_for(&server);

            let err = flox.default_systems().await.unwrap_err();

            assert!(
                matches!(err, DefaultSystemsError::Unavailable {
                    cause: UnavailableCause::UnreadableSystems,
                    ..
                }),
                "{label}: {err:?}"
            );
            assert!(!err.to_string().contains("older"), "{label}: {err}");
        }
    }

    #[tokio::test]
    async fn unreadable_cache_file_reads_as_no_cache() {
        let server = MockServer::start_async().await;
        answer(&server, 503, json!({ "detail": "down" }));
        let (flox, _tempdir) = flox_for(&server);
        std::fs::write(cache_path(&flox.cache_dir), "{ not json").unwrap();

        let err = flox.default_systems().await.unwrap_err();

        assert!(
            matches!(err, DefaultSystemsError::Unavailable { .. }),
            "{err:?}"
        );
    }
}
