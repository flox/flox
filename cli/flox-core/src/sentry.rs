//! Shared Sentry initialization for flox binaries.

use std::borrow::Cow;
use std::sync::Arc;

use anyhow::anyhow;
use sentry::{ClientInitGuard, ClientOptions, Integration, IntoDsn};
use tracing::{debug, warn};
use uuid::Uuid;

use crate::vars::{FLOX_SENTRY_ENV, FLOX_VERSION_STRING};

/// Initialize Sentry with the given release name and metrics UUID.
///
/// - `release_name`: The name of the binary (e.g., "flox-cli", "flox-activations::executive")
/// - `metrics_uuid`: The user ID for trace correlation
///
/// Returns None if FLOX_SENTRY_DSN is not set or invalid.
pub fn init_sentry(release_name: &str, metrics_uuid: Uuid) -> Option<ClientInitGuard> {
    let Ok(sentry_dsn) = std::env::var("FLOX_SENTRY_DSN") else {
        debug!("No Sentry DSN set, skipping Sentry initialization");
        return None;
    };
    let sentry_dsn = match sentry_dsn.into_dsn() {
        Ok(Some(dsn)) => {
            debug!("Initializing Sentry with DSN: {dsn}");
            dsn
        },
        Ok(None) => {
            warn!("Sentry DSN is empty, skipping Sentry initialization");
            return None;
        },
        Err(err) => {
            warn!("Invalid Sentry DSN: {}", anyhow!(err));
            return None;
        },
    };

    let sentry_env = (*FLOX_SENTRY_ENV)
        .clone()
        .unwrap_or_else(|| "development".to_string());

    let sentry = sentry::init(ClientOptions {
        dsn: Some(sentry_dsn),
        // Don't set `integrations` here: it would drop `NoServerName`.
        ..client_options(release_name, sentry_env)
    });

    // Configure user for trace correlation
    // https://docs.sentry.io/platforms/rust/enriching-events/identify-user/
    debug!("Configuring Sentry user with metrics UUID");
    sentry::configure_scope(|scope| {
        scope.set_user(Some(sentry::User {
            id: Some(metrics_uuid.to_string()),
            ..Default::default()
        }));
    });

    Some(sentry)
}

/// Stop reporting events and transactions to Sentry for the rest of the process.
///
/// Call it before the span or event that must not be reported starts,
/// because a transaction keeps the client it started with.
/// It affects the calling thread's hub, which on the main thread is the
/// process hub that [init_sentry] bound the client to.
pub fn stop_sentry_reporting() {
    sentry::Hub::current().bind_client(None);
}

/// Workspace crates whose spans are worth sending to Sentry, with `-` written as `_`
/// as it appears in a tracing target.
///
/// Must match `members` in the root `Cargo.toml`;
/// `first_party_crates_match_workspace_members` fails when it drifts.
const FIRST_PARTY_CRATES: &[&str] = &[
    "flox",
    "flox_core",
    "flox_rust_sdk",
    "flox_activations",
    "flox_manifest",
    "flox_events",
    "flox_config",
    "floxhub_client",
    "catalog_api_v1",
    "factory_api_v1",
    "nef_lock_catalog",
    "shell_gen",
    "systemd",
    "mk_data",
    "flox_test_utils",
    "xtask",
];

/// Whether a span should become a Sentry transaction or span.
///
/// Spans from dependencies such as `zbus` are dropped. Only spans from
/// [FIRST_PARTY_CRATES] at the levels sentry's default filter accepts are kept.
/// Events are unaffected: they go through the layer's event filter.
pub fn sentry_span_filter(metadata: &tracing::Metadata<'_>) -> bool {
    sentry::integrations::tracing::default_span_filter(metadata)
        && is_first_party(metadata.target())
}

/// A target is first party when it is a listed crate or a module inside one.
/// A prefix match on `flox` would also accept third-party crates like `flox_foo`.
fn is_first_party(target: &str) -> bool {
    FIRST_PARTY_CRATES.iter().any(|krate| {
        target
            .strip_prefix(krate)
            .is_some_and(|rest| rest.is_empty() || rest.starts_with("::"))
    })
}

/// Client options for every flox binary that reports to Sentry, minus the DSN.
fn client_options(release_name: &str, sentry_env: String) -> ClientOptions {
    ClientOptions {
        // https://docs.sentry.io/platforms/rust/configuration/releases/
        release: Some(Cow::Owned(format!(
            "{}@{}",
            release_name, &*FLOX_VERSION_STRING
        ))),

        // https://docs.sentry.io/platforms/rust/configuration/environments/
        environment: Some(sentry_env.into()),

        // certain personally identifiable information (PII) are added
        // TODO: enable based on environment (e.g. nightly only)
        // https://docs.sentry.io/platforms/rust/configuration/options/#send-default-pii
        send_default_pii: false,

        // Enable debug mode when needed
        debug: false,

        // To set a uniform sample rate
        // https://docs.sentry.io/platforms/rust/performance/
        traces_sample_rate: 1.0,

        integrations: vec![Arc::new(NoServerName)],

        ..Default::default()
    }
}

/// Keeps the machine's hostname out of events and transactions.
///
/// The default `contexts` integration sets `server_name` to the hostname
/// during setup, and the client copies it onto every event and transaction.
/// Leaving the option unset doesn't help because that integration fills it
/// in, and `before_send` never sees transactions.
/// `sentry::init` runs default integrations before custom ones,
/// so clearing the option here undoes the default.
struct NoServerName;

impl Integration for NoServerName {
    fn name(&self) -> &'static str {
        "no-server-name"
    }

    fn setup(&self, options: &mut ClientOptions) {
        options.server_name = None;
    }
}

#[cfg(test)]
mod tests {
    use sentry::protocol::EnvelopeItem;
    use tracing_subscriber::layer::SubscriberExt;

    use super::*;

    /// Report one error event and one transaction with `options`, and return
    /// the `server_name` of every event and every transaction captured.
    fn reported_server_names(options: ClientOptions) -> (Vec<Option<String>>, Vec<Option<String>>) {
        let envelopes = sentry::test::with_captured_envelopes_options(
            || {
                sentry::capture_message("error", sentry::Level::Error);
                sentry::start_transaction(sentry::TransactionContext::new("transaction", "op"))
                    .finish();
            },
            // The test helper skips the default integrations that
            // `sentry::init` adds, including the one that sets the hostname.
            sentry::apply_defaults(options),
        );

        let mut events = Vec::new();
        let mut transactions = Vec::new();
        for item in envelopes.iter().flat_map(|envelope| envelope.items()) {
            match item {
                EnvelopeItem::Event(event) => {
                    events.push(event.server_name.as_deref().map(String::from))
                },
                EnvelopeItem::Transaction(transaction) => {
                    transactions.push(transaction.server_name.as_deref().map(String::from))
                },
                _ => {},
            }
        }
        (events, transactions)
    }

    #[test]
    fn stopped_reporting_sends_neither_events_nor_transactions() {
        let options = sentry::apply_defaults(client_options("flox-test", "test".to_string()));
        let sent_item_counts = [false, true].map(|stopped| {
            sentry::test::with_captured_envelopes_options(
                || {
                    if stopped {
                        stop_sentry_reporting();
                    }
                    sentry::capture_message("error", sentry::Level::Error);
                    sentry::start_transaction(sentry::TransactionContext::new("transaction", "op"))
                        .finish();
                },
                options.clone(),
            )
            .iter()
            .flat_map(|envelope| envelope.items())
            .count()
        });

        // The first count is the control: without stopping, both are sent.
        assert_eq!(sent_item_counts, [2, 0]);
    }

    #[test]
    fn events_and_transactions_omit_hostname() {
        let options = client_options("flox-test", "test".to_string());

        // Without NoServerName both reports carry the hostname,
        // so the assertion below can't pass vacuously.
        // If this fails after a `sentry` upgrade, check whether the SDK
        // still sets the hostname and whether NoServerName is still needed.
        let (events, transactions) = reported_server_names(ClientOptions {
            integrations: Vec::new(),
            ..options.clone()
        });
        assert!(
            matches!((&events[..], &transactions[..]), ([Some(_)], [Some(_)])),
            "expected one event and one transaction with a hostname, got {events:?} and {transactions:?}"
        );

        assert_eq!(reported_server_names(options), (vec![None], vec![None]));
    }

    /// Run `emit` under a subscriber whose only layer is sentry's, using
    /// [sentry_span_filter], and return every item sent to Sentry.
    ///
    /// All span tests share this so that a test expecting nothing is sent
    /// is checked against the same setup as one expecting something.
    fn sent_items(emit: impl FnOnce()) -> Vec<EnvelopeItem> {
        let options = ClientOptions {
            traces_sample_rate: 1.0,
            ..client_options("flox-test", "test".to_string())
        };
        sentry::test::with_captured_envelopes_options(
            || {
                let subscriber = tracing_subscriber::registry()
                    .with(sentry::integrations::tracing::layer().span_filter(sentry_span_filter));
                tracing::subscriber::with_default(subscriber, emit);
            },
            sentry::apply_defaults(options),
        )
        .iter()
        .flat_map(|envelope| envelope.items().cloned().collect::<Vec<_>>())
        .collect()
    }

    fn transaction_count(items: &[EnvelopeItem]) -> usize {
        items
            .iter()
            .filter(|item| matches!(item, EnvelopeItem::Transaction(_)))
            .count()
    }

    #[test]
    fn span_filter_drops_third_party_span() {
        let items = sent_items(|| {
            tracing::info_span!(target: "zbus::handshake", "handshake").in_scope(|| {});
        });
        assert_eq!(transaction_count(&items), 0);
    }

    #[test]
    fn span_filter_keeps_first_party_info_span() {
        let items = sent_items(|| {
            tracing::info_span!(target: "flox_rust_sdk::x", "work").in_scope(|| {});
        });
        assert_eq!(transaction_count(&items), 1);
    }

    #[test]
    fn span_filter_drops_first_party_debug_span() {
        let items = sent_items(|| {
            tracing::debug_span!(target: "flox_rust_sdk::x", "work").in_scope(|| {});
        });
        assert_eq!(transaction_count(&items), 0);
    }

    #[test]
    fn span_filter_still_sends_error_event_from_dropped_span() {
        let items = sent_items(|| {
            tracing::info_span!(target: "zbus::handshake", "handshake").in_scope(|| {
                tracing::error!("boom");
            });
        });
        let events = items
            .iter()
            .filter(|item| matches!(item, EnvelopeItem::Event(_)))
            .count();
        assert_eq!((events, transaction_count(&items)), (1, 0));
    }

    #[test]
    fn first_party_matches_crate_and_modules_only() {
        let targets = [
            "flox",
            "flox::commands::install",
            "flox_rust_sdk::providers",
            "flox_foo",
            "floxy::x",
            "zbus::handshake",
            "",
        ];
        assert_eq!(targets.map(is_first_party), [
            true, true, true, false, false, false, false
        ]);
    }

    /// Return the quoted strings in the root `Cargo.toml` `members` array.
    fn workspace_members(root_manifest: &str) -> Vec<&str> {
        root_manifest
            .split_once("members = [")
            .and_then(|(_, rest)| rest.split_once(']'))
            .map(|(members, _)| members.split('"').skip(1).step_by(2).collect())
            .expect("root Cargo.toml has a `members = [...]` array")
    }

    /// Return `name` from the `[package]` table of a crate's `Cargo.toml`.
    fn package_name(manifest: &str) -> &str {
        manifest
            .lines()
            .skip_while(|line| line.trim() != "[package]")
            .skip(1)
            .take_while(|line| !line.starts_with('['))
            .find_map(|line| line.strip_prefix("name = \""))
            .and_then(|rest| rest.strip_suffix('"'))
            .expect("crate Cargo.toml has a [package] name")
    }

    #[test]
    fn first_party_crates_match_workspace_members() {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let root_manifest = std::fs::read_to_string(root.join("Cargo.toml")).unwrap();
        let mut members = workspace_members(&root_manifest)
            .into_iter()
            .map(|member| {
                let manifest =
                    std::fs::read_to_string(root.join(member).join("Cargo.toml")).unwrap();
                package_name(&manifest).replace('-', "_")
            })
            .collect::<Vec<_>>();
        members.sort();

        let mut listed = FIRST_PARTY_CRATES
            .iter()
            .map(|krate| krate.to_string())
            .collect::<Vec<_>>();
        listed.sort();
        assert_eq!(listed, members);
    }
}
