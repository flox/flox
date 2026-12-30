use anyhow::Result;
use bpaf::Bpaf;
use crossterm::style::Stylize;
use flox_events::{CliEnvironmentPayload, CliPackageUpgradePayload, EventKind, EventsHub, Outcome};
use flox_manifest::interfaces::{AsLatestSchema, PackageLookup};
use flox_manifest::lockfile::LockedPackage;
use flox_manifest::parsed::latest::ManifestPackageDescriptor;
use flox_rust_sdk::flox::Flox;
use flox_rust_sdk::models::environment::Environment;
// Used in test helpers
#[cfg(test)]
use flox_rust_sdk::models::environment::SingleSystemUpgradeDiff;
use indoc::formatdoc;
use tracing::{debug, info_span, instrument};

use super::services::warn_manifest_changes_for_services;
use super::{EnvironmentSelect, environment_select};
use crate::commands::{ensure_auth, environment_description};
use crate::utils::events::env_detail_from_concrete;
use crate::utils::message::{self, stderr_supports_color};
use crate::utils::upgrade_output::{
    count_upgrade_categories,
    format_upgrade_summary,
    render_diff,
    render_held_back_groups,
};
use crate::{environment_subcommand_metric, subcommand_metric};

/// Printed after the list of changes, since `flox show` lists the latest version's builds
/// and links to the package's FloxHub page.
const SHOW_BUILDS_TIP: &str = "Use 'flox show <PKG_PATH>' to see a package's builds.";

// Upgrade packages in an environment
#[derive(Bpaf, Clone)]
pub struct Upgrade {
    #[bpaf(external(environment_select), fallback(Default::default()))]
    environment: EnvironmentSelect,

    /// Show available upgrades but do not apply them
    #[bpaf(long)]
    dry_run: bool,

    /// ID of a package or pkg-group name to upgrade
    #[bpaf(positional("package or pkg-group"))]
    groups_or_iids: Vec<String>,
}
impl Upgrade {
    #[instrument(name = "upgrade", skip_all)]
    pub async fn handle(self, mut flox: Flox) -> Result<()> {
        // Record subcommand metric prior to environment_subcommand_metric below
        // in case we error before then
        subcommand_metric!("upgrade");

        tracing::debug!(
            to_upgrade = self.groups_or_iids.join(","),
            "upgrading groups and install ids"
        );

        // Ensure the user is logged in for the following remote operations
        if let EnvironmentSelect::Remote(_) = self.environment {
            ensure_auth(&mut flox).await?;
        };

        let mut concrete_environment = self
            .environment
            .detect_concrete_environment(&mut flox, "Upgrade")
            .await?;
        environment_subcommand_metric!("upgrade", concrete_environment);
        if let Err(err) = EventsHub::global().record_event(EventKind::CliEnvironmentUpgrade(
            CliEnvironmentPayload::new(env_detail_from_concrete(&flox, &concrete_environment)),
        )) {
            debug!(error = %err, "Failed to record v2 event");
        }

        let description = environment_description(&concrete_environment)?;

        let progress_message = {
            let num_upgrades = if self.groups_or_iids.is_empty() {
                "all".to_string()
            } else {
                format!("{}", self.groups_or_iids.len())
            };

            let dry_prefix = if self.dry_run { "Dry run: " } else { "" };

            format!("{dry_prefix}Upgrading {num_upgrades} package(s) or group(s)")
        };

        let span = info_span!(
            "upgrade",
            concrete_environment = %description,
            progress = %progress_message
        );
        let former_default_systems_notice =
            message::FormerDefaultSystemsNotice::new(&concrete_environment, &flox);
        let result = span.in_scope(|| {
            let groups_or_iids = &self
                .groups_or_iids
                .iter()
                .map(String::as_str)
                .collect::<Vec<_>>();

            if self.dry_run {
                concrete_environment.dry_upgrade(&flox, groups_or_iids)
            } else {
                concrete_environment.upgrade(&flox, groups_or_iids)
            }
        })?;
        // The progress message of the upgrade ends here, so that only the one
        // for the second request shows while it runs.
        drop(span);

        let diff = result.diff();

        if diff.is_empty() {
            if self.groups_or_iids.is_empty() {
                message::plain(format!(
                    "No upgrades available for packages in {description}."
                ));
            } else {
                message::plain(format!(
                    "No upgrades available for the specified packages in {description}."
                ));
            }
            let held_back_groups = info_span!(
                "find_held_back_groups",
                progress = "Looking for packages holding groups back"
            )
            .in_scope(|| {
                let groups_or_iids = self
                    .groups_or_iids
                    .iter()
                    .map(String::as_str)
                    .collect::<Vec<_>>();
                result.find_held_back_groups(&flox, &groups_or_iids)
            });
            if let Some(notice) =
                render_held_back_groups(&held_back_groups, &result.new_lockfile, &flox.system)
            {
                message::plain(format!("\n{notice}"));
            }
            return Ok(());
        }

        let diff_for_system = result.diff_for_system(&flox.system);

        let rendered_diff = render_diff(&diff_for_system);

        if self.dry_run {
            if diff_for_system.is_empty() {
                message::plain(formatdoc! {"
                    Upgrades are not available for {description} on this system, but upgrades are
                    available for other systems supported by this environment."});
                if self.groups_or_iids.is_empty() {
                } else {
                    message::plain(format!(
                        "No upgrades available for the specified packages in {description}."
                    ));
                }
                return Ok(());
            }
            let (version_changes, rebuilds) = count_upgrade_categories(&diff_for_system);
            let summary = format_upgrade_summary(version_changes, rebuilds);
            message::plain(formatdoc! {"
                Dry run: {summary} in {description}:
                {rendered_diff}

                To apply these changes, run upgrade without the '--dry-run' flag.
                {SHOW_BUILDS_TIP}
            "});

            return Ok(());
        }

        let icon = if stderr_supports_color() {
            "✔".green().to_string()
        } else {
            "✔".to_string()
        };
        if diff_for_system.is_empty() {
            message::plain(formatdoc! {"
            {icon} Upgraded {description}.
            Upgrades were not available for this system, but upgrades were applied for other
            systems supported by this environment."});
        } else {
            let (version_changes, rebuilds) = count_upgrade_categories(&diff_for_system);
            let summary = format_upgrade_summary(version_changes, rebuilds);
            message::plain(formatdoc! {"
            {icon} Upgraded {summary} in {description}:
            {rendered_diff}

            {SHOW_BUILDS_TIP}
            "});
        }

        // `store_path` is only set when the upgrade wrote a new lockfile.
        if result.store_path.is_some() {
            message::print_default_systems_changed(
                result.old_lockfile.as_ref(),
                &result.new_lockfile,
            );
        }
        drop(former_default_systems_notice);

        warn_manifest_changes_for_services(&flox, &concrete_environment);

        let hub = EventsHub::global();
        hub.when_client_set(|| {
            let manifest = result.new_lockfile.migrated_manifest().ok();
            let manifest = manifest.as_ref().map(AsLatestSchema::as_latest_schema);
            for (install_id, (before, after)) in diff_for_system.iter() {
                let descriptor =
                    manifest.and_then(|manifest| manifest.pkg_descriptor_with_id(install_id));
                let payload = upgrade_payload(descriptor.as_ref(), install_id, before, after);
                if let Err(err) = hub.record_event(EventKind::CliPackageUpgrade(payload)) {
                    debug!(error = %err, "Failed to record v2 event");
                }
            }
        });

        Ok(())
    }
}

/// Build the per-package payload for a `cli.package.upgrade` event.
///
/// The package key is the manifest descriptor's coordinate — stable across
/// upgrades and shared with the install events — falling back to the
/// install id when the descriptor cannot be found. Empty version strings
/// collapse to absent.
fn upgrade_payload(
    descriptor: Option<&ManifestPackageDescriptor>,
    install_id: &str,
    before: &LockedPackage,
    after: &LockedPackage,
) -> CliPackageUpgradePayload {
    let package = descriptor
        .map(|descriptor| descriptor.package_identifier().to_string())
        .unwrap_or_else(|| install_id.to_string());
    let mut payload =
        CliPackageUpgradePayload::new(package, Outcome::Success).with_install_id(install_id);
    if let Some(version) = before.version().filter(|version| !version.is_empty()) {
        payload = payload.with_previous_version(version);
    }
    if let Some(version) = after.version().filter(|version| !version.is_empty()) {
        payload = payload.with_version(version);
    }
    payload
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use flox_events::test_helpers::MockEventsConnection;
    use flox_events::{CredentialType, Event, EventsClient, SharedMetadataTemplate};
    use flox_manifest::lockfile::test_helpers::fake_catalog_package_lock;
    use flox_manifest::parsed::latest::PackageDescriptorCatalog;
    use flox_manifest::raw::PackageToInstall;
    use flox_manifest::test_helpers::with_latest_schema;
    use flox_rust_sdk::flox::test_helpers::flox_instance;
    use flox_rust_sdk::models::environment::Environment;
    use flox_rust_sdk::models::environment::path_environment::test_helpers::{
        new_named_path_environment,
        new_named_path_environment_from_env_files,
        new_named_path_environment_in,
    };
    use flox_rust_sdk::providers::catalog::test_helpers::{
        catalog_replay_client,
        recorded_resolve_responses,
    };
    use flox_rust_sdk::utils::logging::test_helpers::test_subscriber_message_only;
    use flox_test_utils::GENERATED_DATA;
    use flox_test_utils::manifests::{FORMER_DEFAULT_SYSTEMS, HELLO};
    use floxhub_client::FloxhubClient;
    use floxhub_client::client::test_helpers::client_config;
    use httpmock::MockServer;
    use indoc::indoc;
    use pretty_assertions::{assert_eq, assert_str_eq};
    use serde_json::json;
    use serial_test::serial;
    use tempfile::TempDir;
    use tracing::instrument::WithSubscriber;
    use uuid::Uuid;

    use super::*;
    use crate::commands::EnvironmentSelect;

    /// A mock-backed events client on the global hub, restored on drop so a
    /// panicking assertion cannot leak it into the next test. Holders must
    /// be `#[serial(global_events_client)]`.
    struct MockHub {
        previous: Option<EventsClient>,
        sent_batches: Arc<Mutex<Vec<Vec<Event>>>>,
        _buffer_dir: TempDir,
    }

    impl MockHub {
        fn install() -> Self {
            let buffer_dir = tempfile::tempdir().expect("tempdir");
            let connection = MockEventsConnection::default();
            let sent_batches = connection.sent_batches();
            let client = EventsClient::new_with_connection(
                Uuid::new_v4(),
                buffer_dir.path(),
                Uuid::new_v4(),
                None,
                SharedMetadataTemplate {
                    credential_type: CredentialType::None,
                    flox_version: "0.0.0-test".to_string(),
                    os_family: Some("Linux".to_string()),
                    os_family_release: None,
                    os: None,
                    os_version: None,
                    os_platform_version: None,
                    shell: None,
                    architecture: None,
                    empty_flags: vec![],
                    invocation_sources: vec!["shell".to_string()],
                },
                connection,
            );
            Self {
                previous: EventsHub::global().set_client(client),
                sent_batches,
                _buffer_dir: buffer_dir,
            }
        }

        /// Flushes, then returns the package-upgrade payloads that were sent.
        fn package_upgrade_payloads(&self) -> Vec<CliPackageUpgradePayload> {
            EventsHub::global().flush(true).expect("flush");
            self.sent_batches
                .lock()
                .unwrap()
                .iter()
                .flatten()
                .filter_map(|event| match &event.kind {
                    EventKind::CliPackageUpgrade(payload) => Some(payload.clone()),
                    _ => None,
                })
                .collect()
        }
    }

    impl Drop for MockHub {
        fn drop(&mut self) {
            EventsHub::global().clear_client();
            if let Some(previous) = self.previous.take() {
                EventsHub::global().set_client(previous);
            }
        }
    }

    #[cfg_attr(
        all(target_os = "macos", target_arch = "x86_64"),
        ignore = "catalog recordings don't cover x86_64-darwin"
    )]
    #[tokio::test(flavor = "multi_thread")]
    #[serial(global_events_client)]
    async fn upgrade_records_previous_version_on_package_events() {
        let (mut flox, _tempdir) = flox_instance();
        let mut environment = new_named_path_environment(&flox, "version = 1", "name");

        let response_path = if cfg!(target_os = "macos") {
            "resolve/old_darwin_hello.yaml"
        } else {
            "resolve/old_linux_hello.yaml"
        };
        flox.floxhub_client = catalog_replay_client(GENERATED_DATA.join(response_path)).await;
        // The replay fixtures were recorded with install id == pkg path, so
        // the two coincide here; the coordinate-vs-id distinction is pinned
        // by the upgrade_payload unit tests.
        environment
            .install(
                &[PackageToInstall::parse(&flox.system, "hello").unwrap()],
                &flox,
            )
            .unwrap();

        flox.floxhub_client =
            catalog_replay_client(GENERATED_DATA.join("resolve/hello.yaml")).await;

        let hub = MockHub::install();
        Upgrade {
            environment: EnvironmentSelect::Dir(environment.parent_path().unwrap()),
            dry_run: false,
            groups_or_iids: Vec::new(),
        }
        .handle(flox)
        .await
        .unwrap();

        assert_eq!(hub.package_upgrade_payloads(), vec![
            CliPackageUpgradePayload::new("hello".to_string(), Outcome::Success)
                .with_install_id("hello")
                .with_previous_version("2.10.1")
                .with_version("2.12.3")
        ]);
    }

    #[test]
    fn upgrade_payload_collapses_unknown_versions_and_falls_back_to_install_id() {
        // The catalog fake locks version "" — the empty string must read as
        // unknown on the wire, and a missing descriptor falls back to the
        // install id as the package key.
        let (install_id, _, locked) = fake_catalog_package_lock("hello", None);
        let before = LockedPackage::Catalog(locked.clone());
        let after = LockedPackage::Catalog(locked);
        assert_eq!(
            upgrade_payload(None, &install_id, &before, &after),
            CliPackageUpgradePayload::new(install_id.clone(), Outcome::Success)
                .with_install_id(&install_id)
        );
    }

    #[test]
    fn upgrade_payload_carries_descriptor_coordinate_and_both_versions() {
        let (_, _, mut locked_before) = fake_catalog_package_lock("hello", None);
        let mut locked_after = locked_before.clone();
        locked_before.version = "2.10.1".to_string();
        locked_after.version = "2.12.3".to_string();
        let descriptor = ManifestPackageDescriptor::Catalog(PackageDescriptorCatalog {
            pkg_path: "hello".to_string(),
            pkg_group: None,
            priority: None,
            version: None,
            systems: None,
            outputs: None,
        });
        assert_eq!(
            upgrade_payload(
                Some(&descriptor),
                "greeting",
                &LockedPackage::Catalog(locked_before),
                &LockedPackage::Catalog(locked_after),
            ),
            CliPackageUpgradePayload::new("hello".to_string(), Outcome::Success)
                .with_install_id("greeting")
                .with_previous_version("2.10.1")
                .with_version("2.12.3")
        );
    }

    /// Check message printed when there are no upgrades available
    #[cfg_attr(
        all(target_os = "macos", target_arch = "x86_64"),
        ignore = "catalog recordings don't cover x86_64-darwin"
    )]
    #[tokio::test(flavor = "multi_thread")]
    #[serial(global_events_client)]
    async fn confirmation_when_up_to_date() {
        let (mut flox, _tempdir) = flox_instance();
        let (subscriber, writer) = test_subscriber_message_only();

        let mut environment = new_named_path_environment(&flox, HELLO, "name");

        flox.floxhub_client =
            catalog_replay_client(GENERATED_DATA.join("resolve/hello.yaml")).await;
        environment.lockfile(&flox).unwrap();

        Upgrade {
            environment: EnvironmentSelect::Dir(environment.parent_path().unwrap()),
            dry_run: true,
            groups_or_iids: Vec::new(),
        }
        .handle(flox)
        .with_subscriber(subscriber)
        .await
        .unwrap();

        let printed = writer.to_string();

        assert_eq!(printed, "No upgrades available for packages in 'name'.\n");
    }

    /// With nothing to upgrade, a dry run resolves a second time, asking for
    /// the newest revision, and names the package holding the group back and
    /// what to do about it.
    ///
    /// Serves the two responses recorded for fd 8.3.1 keeping hello on the
    /// 2022-01-25 revision. The recording keeps both requests without their
    /// query strings, so the second response is only served to the request that
    /// asks for candidate pages.
    #[cfg_attr(
        all(target_os = "macos", target_arch = "x86_64"),
        ignore = "catalog recordings don't cover x86_64-darwin"
    )]
    #[tokio::test(flavor = "multi_thread")]
    #[serial(global_events_client)]
    async fn dry_run_names_package_holding_group_back() {
        let (mut flox, _tempdir) = flox_instance();
        let (subscriber, writer) = test_subscriber_message_only();
        let mut responses = recorded_resolve_responses(
            GENERATED_DATA.join("resolve/upgrade_dry_run_fd_8_3_1_hello.yaml"),
        );
        let upgraded = responses.remove(1);
        let locked = responses.remove(0);
        let server = MockServer::start_async().await;
        let with_candidate_page = server.mock(|when, then| {
            when.method("POST")
                .path("/api/v1/catalog/resolve")
                .query_param("candidate_pages", "1");
            then.status(200).json_body(upgraded);
        });
        let without_candidate_page = server.mock(|when, then| {
            when.method("POST").path("/api/v1/catalog/resolve");
            then.status(200).json_body(locked);
        });
        flox.floxhub_client = FloxhubClient::new(client_config(&server.base_url())).unwrap();
        let environment = new_named_path_environment_from_env_files(
            &flox,
            GENERATED_DATA.join("envs/fd_8_3_1_hello_before_upgrade"),
            "name",
        );
        let dot_flox = environment.parent_path().unwrap().join(".flox");

        Upgrade {
            environment: EnvironmentSelect::Dir(environment.parent_path().unwrap()),
            dry_run: true,
            groups_or_iids: Vec::new(),
        }
        .handle(flox)
        .with_subscriber(subscriber)
        .await
        .unwrap();

        without_candidate_page.assert_calls(1);
        with_candidate_page.assert_calls(1);
        assert_eq!(writer.to_string(), indoc! {r#"
            No upgrades available for packages in 'name'.

            'fd' is holding the package group 'toplevel' back and prevents other packages
            from upgrading.

            Without 'fd', these packages have upgrades:
            - hello: 2.10 -> 2.12.3

            To allow other packages to upgrade, isolate 'fd' into its own package group.
            Run 'flox edit' and set 'install.fd.pkg-group' to "fd".
            Then run 'flox upgrade'.
        "#});
        // A dry run neither writes the lockfile nor builds the environment.
        assert_eq!(
            std::fs::read_to_string(dot_flox.join("env/manifest.lock")).unwrap(),
            std::fs::read_to_string(
                GENERATED_DATA.join("envs/fd_8_3_1_hello_before_upgrade/manifest.lock")
            )
            .unwrap()
        );
        assert_eq!(std::fs::read_dir(dot_flox.join("run")).unwrap().count(), 0);
    }

    /// An upgrade that isn't a dry run finds nothing to upgrade in the same
    /// way and explains in the same way, without writing the lockfile or
    /// building the environment.
    ///
    /// Serves the same two recorded responses as the dry run above.
    #[cfg_attr(
        all(target_os = "macos", target_arch = "x86_64"),
        ignore = "catalog recordings don't cover x86_64-darwin"
    )]
    #[tokio::test(flavor = "multi_thread")]
    #[serial(global_events_client)]
    async fn upgrade_names_package_holding_group_back() {
        let (mut flox, _tempdir) = flox_instance();
        let (subscriber, writer) = test_subscriber_message_only();
        let mut responses = recorded_resolve_responses(
            GENERATED_DATA.join("resolve/upgrade_dry_run_fd_8_3_1_hello.yaml"),
        );
        let upgraded = responses.remove(1);
        let locked = responses.remove(0);
        let server = MockServer::start_async().await;
        let with_candidate_page = server.mock(|when, then| {
            when.method("POST")
                .path("/api/v1/catalog/resolve")
                .query_param("candidate_pages", "1");
            then.status(200).json_body(upgraded);
        });
        let without_candidate_page = server.mock(|when, then| {
            when.method("POST").path("/api/v1/catalog/resolve");
            then.status(200).json_body(locked);
        });
        flox.floxhub_client = FloxhubClient::new(client_config(&server.base_url())).unwrap();
        let environment = new_named_path_environment_from_env_files(
            &flox,
            GENERATED_DATA.join("envs/fd_8_3_1_hello_before_upgrade"),
            "name",
        );
        let dot_flox = environment.parent_path().unwrap().join(".flox");

        Upgrade {
            environment: EnvironmentSelect::Dir(environment.parent_path().unwrap()),
            dry_run: false,
            groups_or_iids: Vec::new(),
        }
        .handle(flox)
        .with_subscriber(subscriber)
        .await
        .unwrap();

        without_candidate_page.assert_calls(1);
        with_candidate_page.assert_calls(1);
        assert_eq!(writer.to_string(), indoc! {r#"
            No upgrades available for packages in 'name'.

            'fd' is holding the package group 'toplevel' back and prevents other packages
            from upgrading.

            Without 'fd', these packages have upgrades:
            - hello: 2.10 -> 2.12.3

            To allow other packages to upgrade, isolate 'fd' into its own package group.
            Run 'flox edit' and set 'install.fd.pkg-group' to "fd".
            Then run 'flox upgrade'.
        "#});
        assert_eq!(
            std::fs::read_to_string(dot_flox.join("env/manifest.lock")).unwrap(),
            std::fs::read_to_string(
                GENERATED_DATA.join("envs/fd_8_3_1_hello_before_upgrade/manifest.lock")
            )
            .unwrap()
        );
        assert_eq!(std::fs::read_dir(dot_flox.join("run")).unwrap().count(), 0);
    }

    /// Naming the package group that holds hello back is enough to get the
    /// notice, which follows the line that says nothing upgraded.
    ///
    /// The recorded environment has the one package group, so this does not
    /// show that a group that wasn't named goes unasked about.
    #[cfg_attr(
        all(target_os = "macos", target_arch = "x86_64"),
        ignore = "catalog recordings don't cover x86_64-darwin"
    )]
    #[tokio::test(flavor = "multi_thread")]
    #[serial(global_events_client)]
    async fn upgrade_of_named_group_names_package_holding_it_back() {
        let (mut flox, _tempdir) = flox_instance();
        let (subscriber, writer) = test_subscriber_message_only();
        let mut responses = recorded_resolve_responses(
            GENERATED_DATA.join("resolve/upgrade_dry_run_fd_8_3_1_hello.yaml"),
        );
        let upgraded = responses.remove(1);
        let locked = responses.remove(0);
        let server = MockServer::start_async().await;
        let with_candidate_page = server.mock(|when, then| {
            when.method("POST")
                .path("/api/v1/catalog/resolve")
                .query_param("candidate_pages", "1");
            then.status(200).json_body(upgraded);
        });
        let without_candidate_page = server.mock(|when, then| {
            when.method("POST").path("/api/v1/catalog/resolve");
            then.status(200).json_body(locked);
        });
        flox.floxhub_client = FloxhubClient::new(client_config(&server.base_url())).unwrap();
        let environment = new_named_path_environment_from_env_files(
            &flox,
            GENERATED_DATA.join("envs/fd_8_3_1_hello_before_upgrade"),
            "name",
        );
        let dot_flox = environment.parent_path().unwrap().join(".flox");

        Upgrade {
            environment: EnvironmentSelect::Dir(environment.parent_path().unwrap()),
            dry_run: true,
            groups_or_iids: vec!["toplevel".to_string()],
        }
        .handle(flox)
        .with_subscriber(subscriber)
        .await
        .unwrap();

        without_candidate_page.assert_calls(1);
        with_candidate_page.assert_calls(1);
        assert_eq!(writer.to_string(), indoc! {r#"
            No upgrades available for the specified packages in 'name'.

            'fd' is holding the package group 'toplevel' back and prevents other packages
            from upgrading.

            Without 'fd', these packages have upgrades:
            - hello: 2.10 -> 2.12.3

            To allow other packages to upgrade, isolate 'fd' into its own package group.
            Run 'flox edit' and set 'install.fd.pkg-group' to "fd".
            Then run 'flox upgrade'.
        "#});
        assert_eq!(
            std::fs::read_to_string(dot_flox.join("env/manifest.lock")).unwrap(),
            std::fs::read_to_string(
                GENERATED_DATA.join("envs/fd_8_3_1_hello_before_upgrade/manifest.lock")
            )
            .unwrap()
        );
        assert_eq!(std::fs::read_dir(dot_flox.join("run")).unwrap().count(), 0);
    }

    /// When the second resolve fails the upgrade still finds nothing to
    /// upgrade, and says only that.
    #[cfg_attr(
        all(target_os = "macos", target_arch = "x86_64"),
        ignore = "catalog recordings don't cover x86_64-darwin"
    )]
    #[tokio::test(flavor = "multi_thread")]
    #[serial(global_events_client)]
    async fn says_only_that_nothing_upgrades_when_second_resolve_fails() {
        let (mut flox, _tempdir) = flox_instance();
        let (subscriber, writer) = test_subscriber_message_only();
        let server = MockServer::start_async().await;
        let with_candidate_page = server.mock(|when, then| {
            when.method("POST")
                .path("/api/v1/catalog/resolve")
                .query_param("candidate_pages", "1");
            then.status(500);
        });
        server.mock(|when, then| {
            when.method("POST").path("/api/v1/catalog/resolve");
            then.status(200).json_body(
                recorded_resolve_responses(GENERATED_DATA.join("resolve/curl_hello.yaml"))
                    .remove(0),
            );
        });
        flox.floxhub_client = FloxhubClient::new(client_config(&server.base_url())).unwrap();
        let mut environment = new_named_path_environment(
            &flox,
            &with_latest_schema(indoc! {r#"
                [install]
                curl.pkg-path = "curl"
                hello.pkg-path = "hello"
            "#}),
            "name",
        );
        environment.lockfile(&flox).unwrap();

        Upgrade {
            environment: EnvironmentSelect::Dir(environment.parent_path().unwrap()),
            dry_run: true,
            groups_or_iids: Vec::new(),
        }
        .handle(flox)
        .with_subscriber(subscriber)
        .await
        .unwrap();

        with_candidate_page.assert_calls(1);
        assert_eq!(
            writer.to_string(),
            "No upgrades available for packages in 'name'.\n"
        );
    }

    /// A package that an included environment declares is declared in this
    /// manifest and isolated into a group of its own there, which lets hello
    /// upgrade, because the descriptor in this manifest replaces the included
    /// one.
    #[cfg_attr(
        all(target_os = "macos", target_arch = "x86_64"),
        ignore = "catalog recordings don't cover x86_64-darwin"
    )]
    #[tokio::test(flavor = "multi_thread")]
    #[serial(global_events_client)]
    async fn following_notice_for_package_from_included_environment_upgrades_group() {
        let (mut flox, tempdir) = flox_instance();
        let (subscriber, writer) = test_subscriber_message_only();
        let mut responses = recorded_resolve_responses(
            GENERATED_DATA.join("resolve/upgrade_dry_run_fd_8_3_1_hello.yaml"),
        );
        let upgraded = responses.remove(1);
        let locked = responses.remove(0);
        // Once fd is isolated into a group of its own, fd stays on the resolved
        // page and hello resolves to the newest page.
        let mut fd_group = locked["items"][0].clone();
        fd_group["name"] = json!("fd");
        fd_group["page"]["packages"]
            .as_array_mut()
            .unwrap()
            .retain(|package| package["install_id"] == "fd");
        let mut hello_group = locked["items"][0].clone();
        hello_group["page"] = upgraded["items"][0]["candidate_pages"][0].clone();
        hello_group["candidate_pages"] = json!([]);
        let regrouped = json!({ "items": [fd_group, hello_group] });
        let server = MockServer::start_async().await;
        server.mock(|when, then| {
            when.method("POST")
                .path("/api/v1/catalog/resolve")
                .query_param("candidate_pages", "1");
            then.status(200).json_body(upgraded);
        });
        server.mock(|when, then| {
            when.method("POST").path("/api/v1/catalog/resolve");
            then.status(200).json_body(locked);
        });
        flox.floxhub_client = FloxhubClient::new(client_config(&server.base_url())).unwrap();
        let base_dir = tempdir.path().join("base");
        std::fs::create_dir(&base_dir).unwrap();
        let mut base = new_named_path_environment_in(
            &flox,
            &with_latest_schema(indoc! {r#"
                [install]
                fd.pkg-path = "fd"
                fd.version = "8.3.1"
            "#}),
            &base_dir,
            "base",
        );
        base.lockfile(&flox).unwrap();
        let mut environment = new_named_path_environment(
            &flox,
            &with_latest_schema(formatdoc! {r#"
                [install]
                hello.pkg-path = "hello"

                [include]
                environments = [{{ dir = "{}" }}]
            "#, base_dir.display()}),
            "name",
        );
        environment.lockfile(&flox).unwrap();

        Upgrade {
            environment: EnvironmentSelect::Dir(environment.parent_path().unwrap()),
            dry_run: true,
            groups_or_iids: Vec::new(),
        }
        .handle(flox)
        .with_subscriber(subscriber)
        .await
        .unwrap();

        assert_eq!(writer.to_string(), indoc! {r#"
            No upgrades available for packages in 'name'.

            'fd' is holding the package group 'toplevel' back and prevents other packages
            from upgrading.

            Without 'fd', these packages have upgrades:
            - hello: 2.10 -> 2.12.3

            To allow other packages to upgrade, isolate 'fd' into its own package group.
            'fd' comes from an included environment, so first declare it in this manifest,
            with the options it has there.
            Run 'flox edit' and set 'install.fd.pkg-group' to "fd".
            Then run 'flox upgrade'.
        "#});

        // Following the notice: declare fd here with the options it has in the
        // included environment, then isolate it into its own group.
        std::fs::write(
            environment
                .parent_path()
                .unwrap()
                .join(".flox/env/manifest.toml"),
            with_latest_schema(formatdoc! {r#"
                [install]
                hello.pkg-path = "hello"
                fd.pkg-path = "fd"
                fd.version = "8.3.1"
                fd.pkg-group = "fd"

                [include]
                environments = [{{ dir = "{}" }}]
            "#, base_dir.display()}),
        )
        .unwrap();
        let server = MockServer::start_async().await;
        let both_groups = server.mock(|when, then| {
            when.method("POST")
                .path("/api/v1/catalog/resolve")
                .body_includes(r#""name":"fd""#)
                .body_includes(r#""name":"toplevel""#);
            then.status(200).json_body(regrouped.clone());
        });
        // Locking the edited manifest first resolves only the new group.
        server.mock(|when, then| {
            when.method("POST").path("/api/v1/catalog/resolve");
            then.status(200).json_body(regrouped);
        });
        let (mut flox, _tempdir) = flox_instance();
        flox.floxhub_client = FloxhubClient::new(client_config(&server.base_url())).unwrap();
        let (subscriber, writer) = test_subscriber_message_only();

        Upgrade {
            environment: EnvironmentSelect::Dir(environment.parent_path().unwrap()),
            dry_run: true,
            groups_or_iids: Vec::new(),
        }
        .handle(flox)
        .with_subscriber(subscriber)
        .await
        .unwrap();

        both_groups.assert_calls(1);
        assert_eq!(writer.to_string(), indoc! {r#"
            Dry run: 1 version change in 'name':
            - hello: 2.10 (build 348581) -> 2.12.3 (build 1142255)

            To apply these changes, run upgrade without the '--dry-run' flag.
            Use 'flox show <PKG_PATH>' to see a package's builds.

        "#});
    }

    /// The same change lets hello upgrade when the package comes from an
    /// environment that the included environment includes, which declares no
    /// package itself.
    #[cfg_attr(
        all(target_os = "macos", target_arch = "x86_64"),
        ignore = "catalog recordings don't cover x86_64-darwin"
    )]
    #[tokio::test(flavor = "multi_thread")]
    #[serial(global_events_client)]
    async fn following_notice_for_package_from_nested_include_upgrades_group() {
        let (mut flox, tempdir) = flox_instance();
        let (subscriber, writer) = test_subscriber_message_only();
        let mut responses = recorded_resolve_responses(
            GENERATED_DATA.join("resolve/upgrade_dry_run_fd_8_3_1_hello.yaml"),
        );
        let upgraded = responses.remove(1);
        let locked = responses.remove(0);
        // Once fd is isolated into a group of its own, fd stays on the resolved
        // page and hello resolves to the newest page.
        let mut fd_group = locked["items"][0].clone();
        fd_group["name"] = json!("fd");
        fd_group["page"]["packages"]
            .as_array_mut()
            .unwrap()
            .retain(|package| package["install_id"] == "fd");
        let mut hello_group = locked["items"][0].clone();
        hello_group["page"] = upgraded["items"][0]["candidate_pages"][0].clone();
        hello_group["candidate_pages"] = json!([]);
        let regrouped = json!({ "items": [fd_group, hello_group] });
        let server = MockServer::start_async().await;
        server.mock(|when, then| {
            when.method("POST")
                .path("/api/v1/catalog/resolve")
                .query_param("candidate_pages", "1");
            then.status(200).json_body(upgraded);
        });
        server.mock(|when, then| {
            when.method("POST").path("/api/v1/catalog/resolve");
            then.status(200).json_body(locked);
        });
        flox.floxhub_client = FloxhubClient::new(client_config(&server.base_url())).unwrap();
        let base_dir = tempdir.path().join("base");
        std::fs::create_dir(&base_dir).unwrap();
        let mut base = new_named_path_environment_in(
            &flox,
            &with_latest_schema(indoc! {r#"
                [install]
                fd.pkg-path = "fd"
                fd.version = "8.3.1"
            "#}),
            &base_dir,
            "base",
        );
        base.lockfile(&flox).unwrap();
        let mid_dir = tempdir.path().join("mid");
        std::fs::create_dir(&mid_dir).unwrap();
        let mut mid = new_named_path_environment_in(
            &flox,
            &with_latest_schema(formatdoc! {r#"
                [include]
                environments = [{{ dir = "{}" }}]
            "#, base_dir.display()}),
            &mid_dir,
            "mid",
        );
        mid.lockfile(&flox).unwrap();
        let mut environment = new_named_path_environment(
            &flox,
            &with_latest_schema(formatdoc! {r#"
                [install]
                hello.pkg-path = "hello"

                [include]
                environments = [{{ dir = "{}" }}]
            "#, mid_dir.display()}),
            "name",
        );
        environment.lockfile(&flox).unwrap();

        Upgrade {
            environment: EnvironmentSelect::Dir(environment.parent_path().unwrap()),
            dry_run: true,
            groups_or_iids: Vec::new(),
        }
        .handle(flox)
        .with_subscriber(subscriber)
        .await
        .unwrap();

        assert_eq!(writer.to_string(), indoc! {r#"
            No upgrades available for packages in 'name'.

            'fd' is holding the package group 'toplevel' back and prevents other packages
            from upgrading.

            Without 'fd', these packages have upgrades:
            - hello: 2.10 -> 2.12.3

            To allow other packages to upgrade, isolate 'fd' into its own package group.
            'fd' comes from an included environment, so first declare it in this manifest,
            with the options it has there.
            Run 'flox edit' and set 'install.fd.pkg-group' to "fd".
            Then run 'flox upgrade'.
        "#});

        // Following the notice: declare fd here with the options it has in the
        // included environment, then isolate it into its own group.
        std::fs::write(
            environment
                .parent_path()
                .unwrap()
                .join(".flox/env/manifest.toml"),
            with_latest_schema(formatdoc! {r#"
                [install]
                hello.pkg-path = "hello"
                fd.pkg-path = "fd"
                fd.version = "8.3.1"
                fd.pkg-group = "fd"

                [include]
                environments = [{{ dir = "{}" }}]
            "#, mid_dir.display()}),
        )
        .unwrap();
        let server = MockServer::start_async().await;
        let both_groups = server.mock(|when, then| {
            when.method("POST")
                .path("/api/v1/catalog/resolve")
                .body_includes(r#""name":"fd""#)
                .body_includes(r#""name":"toplevel""#);
            then.status(200).json_body(regrouped.clone());
        });
        // Locking the edited manifest first resolves only the new group.
        server.mock(|when, then| {
            when.method("POST").path("/api/v1/catalog/resolve");
            then.status(200).json_body(regrouped);
        });
        let (mut flox, _tempdir) = flox_instance();
        flox.floxhub_client = FloxhubClient::new(client_config(&server.base_url())).unwrap();
        let (subscriber, writer) = test_subscriber_message_only();

        Upgrade {
            environment: EnvironmentSelect::Dir(environment.parent_path().unwrap()),
            dry_run: true,
            groups_or_iids: Vec::new(),
        }
        .handle(flox)
        .with_subscriber(subscriber)
        .await
        .unwrap();

        both_groups.assert_calls(1);
        assert_eq!(writer.to_string(), indoc! {r#"
            Dry run: 1 version change in 'name':
            - hello: 2.10 (build 348581) -> 2.12.3 (build 1142255)

            To apply these changes, run upgrade without the '--dry-run' flag.
            Use 'flox show <PKG_PATH>' to see a package's builds.

        "#});
    }

    /// A package named on its own that shares its group with a package of an
    /// included environment has a locked package in its group, which the group
    /// resolves around, so there is nothing to compare pages for and the
    /// catalog is asked once.
    #[cfg_attr(
        all(target_os = "macos", target_arch = "x86_64"),
        ignore = "catalog recordings don't cover x86_64-darwin"
    )]
    #[tokio::test(flavor = "multi_thread")]
    #[serial(global_events_client)]
    async fn package_named_alone_in_group_shared_through_include_sends_one_resolve() {
        let (mut flox, tempdir) = flox_instance();
        let (subscriber, writer) = test_subscriber_message_only();
        let server = MockServer::start_async().await;
        let with_candidate_page = server.mock(|when, then| {
            when.method("POST")
                .path("/api/v1/catalog/resolve")
                .query_param_exists("candidate_pages");
            then.status(500);
        });
        server.mock(|when, then| {
            when.method("POST").path("/api/v1/catalog/resolve");
            then.status(200).json_body(
                recorded_resolve_responses(GENERATED_DATA.join("resolve/curl_hello.yaml"))
                    .remove(0),
            );
        });
        flox.floxhub_client = FloxhubClient::new(client_config(&server.base_url())).unwrap();
        let base_dir = tempdir.path().join("base");
        std::fs::create_dir(&base_dir).unwrap();
        let mut base = new_named_path_environment_in(
            &flox,
            &with_latest_schema(indoc! {r#"
                [install]
                curl.pkg-path = "curl"
            "#}),
            &base_dir,
            "base",
        );
        base.lockfile(&flox).unwrap();
        let mut environment = new_named_path_environment(
            &flox,
            &with_latest_schema(formatdoc! {r#"
                [install]
                hello.pkg-path = "hello"

                [include]
                environments = [{{ dir = "{}" }}]
            "#, base_dir.display()}),
            "name",
        );
        environment.lockfile(&flox).unwrap();

        Upgrade {
            environment: EnvironmentSelect::Dir(environment.parent_path().unwrap()),
            dry_run: true,
            groups_or_iids: vec!["hello".to_string()],
        }
        .handle(flox)
        .with_subscriber(subscriber)
        .await
        .unwrap();

        with_candidate_page.assert_calls(0);
        assert_eq!(
            writer.to_string(),
            "No upgrades available for the specified packages in 'name'.\n"
        );
    }

    /// With something to upgrade in a group of several packages, the upgrade
    /// sends one resolve, without candidate pages.
    #[cfg_attr(
        all(target_os = "macos", target_arch = "x86_64"),
        ignore = "catalog recordings don't cover x86_64-darwin"
    )]
    #[tokio::test(flavor = "multi_thread")]
    #[serial(global_events_client)]
    async fn sends_one_resolve_without_candidate_pages_when_something_upgrades() {
        let (mut flox, _tempdir) = flox_instance();
        let (subscriber, writer) = test_subscriber_message_only();
        let mut environment = new_named_path_environment(
            &flox,
            &with_latest_schema(indoc! {r#"
                [install]
                curl.pkg-path = "curl"
                hello.pkg-path = "hello"
            "#}),
            "name",
        );
        flox.floxhub_client =
            catalog_replay_client(GENERATED_DATA.join("resolve/curl_hello.yaml")).await;
        environment.lockfile(&flox).unwrap();
        let server = MockServer::start_async().await;
        let with_candidate_pages = server.mock(|when, then| {
            when.method("POST")
                .path("/api/v1/catalog/resolve")
                .query_param_exists("candidate_pages");
            then.status(500);
        });
        let without_candidate_pages = server.mock(|when, then| {
            when.method("POST").path("/api/v1/catalog/resolve");
            then.status(200).json_body(
                recorded_resolve_responses(
                    GENERATED_DATA.join("resolve/curl_three_systems_after_hello.yaml"),
                )
                .remove(0),
            );
        });
        flox.floxhub_client = FloxhubClient::new(client_config(&server.base_url())).unwrap();

        Upgrade {
            environment: EnvironmentSelect::Dir(environment.parent_path().unwrap()),
            dry_run: true,
            groups_or_iids: Vec::new(),
        }
        .handle(flox)
        .with_subscriber(subscriber)
        .await
        .unwrap();

        with_candidate_pages.assert_calls(0);
        without_candidate_pages.assert_calls(1);
        assert_eq!(writer.to_string(), indoc! {"
            Dry run: 1 version change and 1 rebuild in 'name':
            - curl: 8.23.0 (build 1142255) -> 8.20.0 (build 1027867) ! older build, 2026-12-13 -> 2026-07-05
            - hello: 2.12.3 (build 1142255 -> 1027867)

            To apply these changes, run upgrade without the '--dry-run' flag.
            Use 'flox show <PKG_PATH>' to see a package's builds.

        "});
    }

    /// Upgrading locks a manifest that has no up to date lockfile before it
    /// finds there is nothing to upgrade, so it warns that the lock removed
    /// the former default systems.
    #[tokio::test(flavor = "multi_thread")]
    #[serial(global_events_client)]
    async fn warns_when_locking_removes_former_default_systems_without_upgrades() {
        let (flox, _tempdir) = flox_instance();
        let (subscriber, writer) = test_subscriber_message_only();
        let environment = new_named_path_environment(&flox, FORMER_DEFAULT_SYSTEMS, "name");

        Upgrade {
            environment: EnvironmentSelect::Dir(environment.parent_path().unwrap()),
            dry_run: false,
            groups_or_iids: Vec::new(),
        }
        .handle(flox)
        .with_subscriber(subscriber)
        .await
        .unwrap();

        assert_eq!(writer.to_string(), indoc! {"
            No upgrades available for packages in 'name'.
            ! Removed 'options.systems' from manifest.toml since Flox no longer supports 'x86_64-darwin'.
            It listed the systems 'flox init' used to add to every manifest, so the environment now uses the default systems (aarch64-darwin, aarch64-linux, x86_64-linux).
            "});
    }

    /// Run an upgrade of an environment that only has upgrades on other systems
    async fn run_upgrade_with_upgrades_on_other_system(dry_run: bool) -> String {
        let (mut flox, _tempdir) = flox_instance();
        let (subscriber, writer) = test_subscriber_message_only();

        let mut environment = new_named_path_environment(&flox, "version = 1", "name");

        let response_path = if cfg!(target_os = "macos") {
            "resolve/old_linux_hello.yaml"
        } else {
            "resolve/old_darwin_hello.yaml"
        };
        flox.floxhub_client = catalog_replay_client(GENERATED_DATA.join(response_path)).await;

        environment
            .install(
                &[PackageToInstall::parse(&flox.system, "hello").unwrap()],
                &flox,
            )
            .unwrap();

        flox.floxhub_client =
            catalog_replay_client(GENERATED_DATA.join("resolve/hello.yaml")).await;
        Upgrade {
            environment: EnvironmentSelect::Dir(environment.parent_path().unwrap()),
            dry_run,
            groups_or_iids: Vec::new(),
        }
        .handle(flox)
        .with_subscriber(subscriber)
        .await
        .unwrap();

        writer.to_string()
    }

    #[cfg_attr(
        all(target_os = "macos", target_arch = "x86_64"),
        ignore = "catalog recordings don't cover x86_64-darwin"
    )]
    #[tokio::test(flavor = "multi_thread")]
    #[serial(global_events_client)]
    async fn upgrade_on_other_system() {
        assert_eq!(
            run_upgrade_with_upgrades_on_other_system(false).await,
            indoc! {"
            ✔ Upgraded 'name'.
            Upgrades were not available for this system, but upgrades were applied for other
            systems supported by this environment.
            "}
        );
    }

    #[cfg_attr(
        all(target_os = "macos", target_arch = "x86_64"),
        ignore = "catalog recordings don't cover x86_64-darwin"
    )]
    #[tokio::test(flavor = "multi_thread")]
    #[serial(global_events_client)]
    async fn upgrade_dry_run_on_other_system() {
        assert_eq!(
            run_upgrade_with_upgrades_on_other_system(true).await,
            indoc! {"
            Upgrades are not available for 'name' on this system, but upgrades are
            available for other systems supported by this environment.
            "}
        );
    }

    mod render_diff_tests {
        use std::collections::BTreeMap;

        use chrono::TimeZone;
        use flox_manifest::lockfile::{LockedPackage, LockedPackageCatalog};
        use indoc::indoc;

        use super::super::*;

        fn make_catalog_package(
            install_id: &str,
            version: &str,
            derivation: &str,
            rev: &str,
            rev_date: chrono::DateTime<chrono::Utc>,
        ) -> LockedPackage {
            LockedPackage::Catalog(LockedPackageCatalog {
                attr_path: format!("legacyPackages.x86_64-linux.{install_id}"),
                broken: None,
                derivation: derivation.to_string(),
                description: None,
                install_id: install_id.to_string(),
                license: None,
                locked_url: "https://github.com/NixOS/nixpkgs".to_string(),
                name: install_id.to_string(),
                pname: install_id.to_string(),
                rev: rev.to_string(),
                rev_count: 1,
                rev_date,
                scrape_date: chrono::Utc::now(),
                stabilities: None,
                unfree: None,
                version: version.to_string(),
                outputs_to_install: None,
                outputs: BTreeMap::new(),
                build_coordinate: None,
                source_is_base_catalog: None,
                system: "x86_64-linux".to_string(),
                group: "toplevel".to_string(),
                priority: 5,
            })
        }

        #[test]
        fn upgrade_with_different_versions() {
            let before = make_catalog_package(
                "curl",
                "8.9.0",
                "/nix/store/old",
                "aaa1111",
                chrono::Utc.with_ymd_and_hms(2025, 1, 15, 0, 0, 0).unwrap(),
            );
            let after = make_catalog_package(
                "curl",
                "8.10.1",
                "/nix/store/new",
                "bbb2222",
                chrono::Utc.with_ymd_and_hms(2025, 2, 10, 0, 0, 0).unwrap(),
            );
            let mut diff = SingleSystemUpgradeDiff::new();
            diff.insert("curl".to_string(), (before, after));
            assert_eq!(render_diff(&diff), "- curl: 8.9.0 -> 8.10.1");
        }

        #[test]
        fn rebuild_with_different_rev_dates() {
            let before = make_catalog_package(
                "terraform-docs",
                "0.21.0",
                "/nix/store/old",
                "aaa1111",
                chrono::Utc.with_ymd_and_hms(2025, 1, 15, 0, 0, 0).unwrap(),
            );
            let after = make_catalog_package(
                "terraform-docs",
                "0.21.0",
                "/nix/store/new",
                "bbb2222",
                chrono::Utc.with_ymd_and_hms(2025, 2, 10, 0, 0, 0).unwrap(),
            );
            let mut diff = SingleSystemUpgradeDiff::new();
            diff.insert("terraform-docs".to_string(), (before, after));
            assert_eq!(
                render_diff(&diff),
                "- terraform-docs: 0.21.0 (rebuild, rev 2025-01-15 -> 2025-02-10)"
            );
        }

        #[test]
        fn rebuild_same_date_different_rev() {
            let date = chrono::Utc.with_ymd_and_hms(2025, 1, 15, 0, 0, 0).unwrap();
            let before =
                make_catalog_package("jq", "1.7.1", "/nix/store/old", "abc1234def567", date);
            let after =
                make_catalog_package("jq", "1.7.1", "/nix/store/new", "fff9999aaa000", date);
            let mut diff = SingleSystemUpgradeDiff::new();
            diff.insert("jq".to_string(), (before, after));
            assert_eq!(
                render_diff(&diff),
                "- jq: 1.7.1 (rebuild, rev abc1234 -> fff9999)"
            );
        }

        /// Rebuilds whose locks both name their build show the build change,
        /// without the date and without "rebuild".
        #[test]
        fn rebuild_with_builds_shows_the_build_change() {
            fn with_build(
                package: LockedPackage,
                (src, index, base): (i64, i64, i64),
                source_is_base_catalog: bool,
            ) -> LockedPackage {
                let LockedPackage::Catalog(mut package) = package else {
                    unreachable!("make_catalog_package returns a catalog package")
                };
                package.build_coordinate =
                    Some(flox_core::data::BuildCoordinate::new(src, index, base));
                package.source_is_base_catalog = Some(source_is_base_catalog);
                LockedPackage::Catalog(package)
            }

            let old_date = chrono::Utc.with_ymd_and_hms(2026, 10, 2, 0, 0, 0).unwrap();
            let new_date = chrono::Utc.with_ymd_and_hms(2026, 11, 9, 0, 0, 0).unwrap();
            let mut diff = SingleSystemUpgradeDiff::new();
            diff.insert(
                "jq".to_string(),
                (
                    with_build(
                        make_catalog_package("jq", "1.7.1", "/nix/store/old", "aaa", old_date),
                        (1072351, 0, 1072351),
                        true,
                    ),
                    with_build(
                        make_catalog_package("jq", "1.7.1", "/nix/store/new", "bbb", new_date),
                        (1078696, 0, 1078696),
                        true,
                    ),
                ),
            );
            diff.insert(
                "libfoo".to_string(),
                (
                    with_build(
                        make_catalog_package("libfoo", "2.4.0", "/nix/store/old", "ccc", old_date),
                        (42, 2, 1078696),
                        false,
                    ),
                    with_build(
                        make_catalog_package("libfoo", "2.4.0", "/nix/store/new", "ccc", old_date),
                        (42, 3, 1078696),
                        false,
                    ),
                ),
            );

            assert_eq!(render_diff(&diff), indoc! {"
                - jq: 1.7.1 (build 1072351 -> 1078696)
                - libfoo: 2.4.0 (build 42.2.1078696 -> 42.3.1078696)"});
        }

        #[test]
        fn rebuild_same_date_same_rev_shows_bare() {
            let date = chrono::Utc.with_ymd_and_hms(2025, 1, 15, 0, 0, 0).unwrap();
            let before = make_catalog_package("hello", "2.12.1", "/nix/store/old", "abc1234", date);
            let after = make_catalog_package("hello", "2.12.1", "/nix/store/new", "abc1234", date);
            let mut diff = SingleSystemUpgradeDiff::new();
            diff.insert("hello".to_string(), (before, after));
            assert_eq!(render_diff(&diff), "- hello: 2.12.1 (rebuild)");
        }

        #[test]
        fn dry_run_summary_with_rebuild() {
            let date = chrono::Utc.with_ymd_and_hms(2025, 1, 15, 0, 0, 0).unwrap();
            let before = make_catalog_package("hello", "2.12.1", "/nix/store/old", "abc1234", date);
            let after = make_catalog_package("hello", "2.12.1", "/nix/store/new", "abc1234", date);
            let mut diff = SingleSystemUpgradeDiff::new();
            diff.insert("hello".to_string(), (before, after));
            let (vc, rb) = count_upgrade_categories(&diff);
            assert_eq!(format_upgrade_summary(vc, rb), "1 rebuild");
            assert_eq!(render_diff(&diff), "- hello: 2.12.1 (rebuild)");
        }

        #[test]
        fn dry_run_summary_with_version_change_and_rebuild() {
            let date = chrono::Utc.with_ymd_and_hms(2025, 1, 15, 0, 0, 0).unwrap();
            let before_curl = make_catalog_package("curl", "8.9.0", "/nix/store/old", "aaa", date);
            let after_curl = make_catalog_package("curl", "8.10.1", "/nix/store/new", "bbb", date);
            let before_hello =
                make_catalog_package("hello", "2.12.1", "/nix/store/old", "abc1234", date);
            let after_hello =
                make_catalog_package("hello", "2.12.1", "/nix/store/new", "abc1234", date);
            let mut diff = SingleSystemUpgradeDiff::new();
            diff.insert("curl".to_string(), (before_curl, after_curl));
            diff.insert("hello".to_string(), (before_hello, after_hello));
            let (vc, rb) = count_upgrade_categories(&diff);
            assert_eq!(
                format_upgrade_summary(vc, rb),
                "1 version change and 1 rebuild"
            );
            assert_eq!(
                render_diff(&diff),
                "- curl: 8.9.0 -> 8.10.1\n- hello: 2.12.1 (rebuild)"
            );
        }

        #[test]
        fn count_categories_mixed() {
            let before_curl =
                make_catalog_package("curl", "8.9.0", "/nix/store/old", "aaa", chrono::Utc::now());
            let after_curl = make_catalog_package(
                "curl",
                "8.10.1",
                "/nix/store/new",
                "bbb",
                chrono::Utc::now(),
            );
            let before_tf = make_catalog_package(
                "terraform-docs",
                "0.21.0",
                "/nix/store/old",
                "ccc",
                chrono::Utc::now(),
            );
            let after_tf = make_catalog_package(
                "terraform-docs",
                "0.21.0",
                "/nix/store/new",
                "ddd",
                chrono::Utc::now(),
            );
            let mut diff = SingleSystemUpgradeDiff::new();
            diff.insert("curl".to_string(), (before_curl, after_curl));
            diff.insert("terraform-docs".to_string(), (before_tf, after_tf));
            assert_eq!(count_upgrade_categories(&diff), (1, 1));
        }
    }

    /// Run an upgrade, or a dry run, of an environment that has a version change on this system
    async fn run_upgrade_with_version_change(dry_run: bool) -> String {
        let (mut flox, _tempdir) = flox_instance();
        let (subscriber, writer) = test_subscriber_message_only();

        let mut environment = new_named_path_environment(&flox, "version = 1", "name");

        // Use the fixture that has an older version for THIS system
        let response_path = if cfg!(target_os = "macos") {
            "resolve/old_darwin_hello.yaml"
        } else {
            "resolve/old_linux_hello.yaml"
        };
        flox.floxhub_client = catalog_replay_client(GENERATED_DATA.join(response_path)).await;

        environment
            .install(
                &[PackageToInstall::parse(&flox.system, "hello").unwrap()],
                &flox,
            )
            .unwrap();

        flox.floxhub_client =
            catalog_replay_client(GENERATED_DATA.join("resolve/hello.yaml")).await;
        Upgrade {
            environment: EnvironmentSelect::Dir(environment.parent_path().unwrap()),
            dry_run,
            groups_or_iids: Vec::new(),
        }
        .handle(flox)
        .with_subscriber(subscriber)
        .await
        .unwrap();

        writer.to_string()
    }

    #[cfg_attr(
        all(target_os = "macos", target_arch = "x86_64"),
        ignore = "catalog recordings don't cover x86_64-darwin"
    )]
    #[tokio::test(flavor = "multi_thread")]
    #[serial(global_events_client)]
    async fn upgrade_shows_changes_and_the_show_tip() {
        assert_str_eq!(run_upgrade_with_version_change(false).await, indoc! {"
            ✔ Upgraded 1 version change in 'name':
            - hello: 2.10.1 (build 1142255) -> 2.12.3 (build 1142255)

            Use 'flox show <PKG_PATH>' to see a package's builds.

            "});
    }

    #[cfg_attr(
        all(target_os = "macos", target_arch = "x86_64"),
        ignore = "catalog recordings don't cover x86_64-darwin"
    )]
    #[tokio::test(flavor = "multi_thread")]
    #[serial(global_events_client)]
    async fn dry_run_shows_version_change_summary() {
        assert_str_eq!(run_upgrade_with_version_change(true).await, indoc! {"
            Dry run: 1 version change in 'name':
            - hello: 2.10.1 (build 1142255) -> 2.12.3 (build 1142255)

            To apply these changes, run upgrade without the '--dry-run' flag.
            Use 'flox show <PKG_PATH>' to see a package's builds.

            "});
    }
}
