use std::io::{Write, stdout};

use anyhow::Result;
use bpaf::Bpaf;
use flox_events::{CliEnvironmentPayload, EventKind, EventsHub};
use flox_manifest::interfaces::{AsLatestSchema, AsTypedOnlyManifest};
use flox_manifest::lockfile::LockedInclude;
use flox_manifest::parsed::common::IncludeDescriptor;
use flox_rust_sdk::flox::Flox;
use flox_rust_sdk::models::environment::fetcher::IncludeFetcher;
use flox_rust_sdk::models::environment::{ConcreteEnvironment, DotFlox, Environment};
use indoc::indoc;
use serde::Serialize;
use tracing::{debug, info_span, instrument};

use super::EnvironmentSelect;
use crate::commands::{display_command_help, environment_description, environment_select};
use crate::environment_subcommand_metric;
use crate::utils::events::env_detail_from_concrete;
use crate::utils::message::{self, print_overridden_manifest_fields};
use crate::utils::table::{table_string, table_writer};

/// Include Commands.
#[derive(Debug, Clone, Bpaf)]
pub enum IncludeCommands {
    /// Prints help information
    #[bpaf(command, hide)]
    Help,
    /// List environments included in an environment
    #[bpaf(
        command,
        header(indoc! {"
            List the environments included in the composing environment.

            Shows each included environment's name, type, and source in merge
            priority order (from lowest to highest priority).
        "}),
        footer("Run 'man flox-include-list' for more details.")
    )]
    List(#[bpaf(external(list))] List),
    /// Upgrade an environment with latest changes to its included environments
    #[bpaf(command, long("update"), header(indoc! {"
        Get the latest contents of included environments and merge them with the
        composing environment.



        If the names of specific included environments are provided,
        only changes for those environments will be fetched.
        If no names are provided, changes will be fetched for all included
        environments.
    "}))]
    Upgrade(#[bpaf(external(upgrade))] Upgrade),
}

#[derive(Bpaf, Debug, Clone)]
pub struct List {
    #[bpaf(external(environment_select), fallback(Default::default()))]
    environment: EnvironmentSelect,

    /// Format output as JSON
    #[bpaf(long)]
    json: bool,
}

#[derive(Bpaf, Debug, Clone)]
pub struct Upgrade {
    #[bpaf(external(environment_select), fallback(Default::default()))]
    environment: EnvironmentSelect,

    /// Name of included environment to check for changes
    #[bpaf(positional("included environment"))]
    to_upgrade: Vec<String>,
}

impl IncludeCommands {
    #[instrument(name = "include", skip_all)]
    pub async fn handle(self, flox: Flox) -> Result<()> {
        match self {
            IncludeCommands::Help => {
                display_command_help(Some("include".to_string()));
            },
            IncludeCommands::List(args) => args.handle(flox).await?,
            IncludeCommands::Upgrade(args) => args.handle(flox).await?,
        }

        Ok(())
    }

    pub fn subcommand_name(&self) -> &'static str {
        match self {
            IncludeCommands::Help => "include::help",
            IncludeCommands::List(_) => "include::list",
            IncludeCommands::Upgrade(_) => "include::upgrade",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
enum IncludeKind {
    Local,
    Remote,
}

impl IncludeKind {
    fn as_str(self) -> &'static str {
        match self {
            Self::Local => "local",
            Self::Remote => "remote",
        }
    }
}

/// Summary of an included environment for `flox include list`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
struct IncludedEnvironment {
    name: Option<String>,
    #[serde(rename = "type")]
    kind: IncludeKind,
    source: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    generation: Option<usize>,
    locked: bool,
}

impl IncludedEnvironment {
    fn from_locked(locked: &LockedInclude) -> Self {
        Self::from_descriptor(&locked.descriptor, Some(locked.name.clone()), true)
    }

    fn from_descriptor(descriptor: &IncludeDescriptor, name: Option<String>, locked: bool) -> Self {
        match descriptor {
            IncludeDescriptor::Local { dir, .. } => Self {
                name,
                kind: IncludeKind::Local,
                source: dir.to_string_lossy().into_owned(),
                generation: None,
                locked,
            },
            IncludeDescriptor::Remote {
                remote, generation, ..
            } => Self {
                name,
                kind: IncludeKind::Remote,
                source: remote.to_string(),
                generation: *generation,
                locked,
            },
        }
    }
}

impl List {
    #[instrument(name = "list", skip_all)]
    pub async fn handle(self, mut flox: Flox) -> Result<()> {
        let environment = self
            .environment
            .detect_concrete_environment(&mut flox, "List included environments in")
            .await?;

        let includes = gather_included_environments(&environment, &flox)?;
        Self::print_includes(stdout().lock(), &includes, self.json)?;

        Ok(())
    }

    fn print_includes(
        mut out: impl Write,
        includes: &[IncludedEnvironment],
        json: bool,
    ) -> Result<()> {
        if json {
            let rendered = serde_json::to_string_pretty(includes)?;
            writeln!(&mut out, "{rendered}")?;
            return Ok(());
        }

        if includes.is_empty() {
            message::info("No environments are included.");
            return Ok(());
        }

        let table = format_includes_table(includes)?;
        write!(&mut out, "{table}")?;

        if includes.iter().any(|inc| !inc.locked) {
            message::info(indoc! {"
                One or more included environments are not locked.
                Run 'flox edit' or 'flox activate' to lock them."});
        }

        Ok(())
    }
}

/// Collect included environments in merge priority order without locking or
/// mutating the environment.
///
/// Uses `compose.include` from the existing lockfile when it is up to date with
/// `manifest.toml`. Otherwise reads the declared `[include]` entries from the
/// manifest, reusing matching locked entries where present and resolving
/// unlocked names locally when available.
fn gather_included_environments(
    environment: &ConcreteEnvironment,
    flox: &Flox,
) -> Result<Vec<IncludedEnvironment>> {
    let user_manifest = environment.manifest_without_migrating(flox)?;
    let existing_lockfile = environment.existing_lockfile(flox)?;

    if let Some(lockfile) = existing_lockfile
        .as_ref()
        .filter(|l| l.is_up_to_date_with_serialized_manifest(&user_manifest.as_typed_only()))
    {
        return Ok(lockfile
            .compose
            .as_ref()
            .map(|compose| {
                compose
                    .include
                    .iter()
                    .map(IncludedEnvironment::from_locked)
                    .collect()
            })
            .unwrap_or_default());
    }

    let migrated = user_manifest.migrate(existing_lockfile.as_ref())?;
    let declared = &migrated.as_latest_schema().include.environments;
    if declared.is_empty() {
        return Ok(Vec::new());
    }

    let locked_includes = existing_lockfile
        .as_ref()
        .and_then(|l| l.compose.as_ref())
        .map(|c| c.include.as_slice())
        .unwrap_or(&[]);

    // Remote environments cannot include local paths, so only local/managed
    // environments provide a base directory for resolving local paths.
    let base_directory = match environment {
        ConcreteEnvironment::Path(env) => env.parent_path().ok(),
        ConcreteEnvironment::Managed(env) => env.parent_path().ok(),
        ConcreteEnvironment::Remote(_) => None,
    };
    let include_fetcher = IncludeFetcher { base_directory };

    let includes = declared
        .iter()
        .map(|descriptor| {
            if let Some(locked) = locked_includes
                .iter()
                .find(|locked| &locked.descriptor == descriptor)
            {
                return IncludedEnvironment::from_locked(locked);
            }

            let name = resolve_unlocked_include_name(descriptor, &include_fetcher);
            IncludedEnvironment::from_descriptor(descriptor, name, false)
        })
        .collect();

    Ok(includes)
}

/// Best-effort local name resolution for an include not yet recorded in the
/// lockfile, without locking or contacting FloxHub.
fn resolve_unlocked_include_name(
    descriptor: &IncludeDescriptor,
    include_fetcher: &IncludeFetcher,
) -> Option<String> {
    match descriptor {
        IncludeDescriptor::Local { dir, name } => name.clone().or_else(|| {
            let expanded = include_fetcher.expand_include_dir(dir).ok()?;
            let dot_flox = DotFlox::open_in(expanded).ok()?;
            Some(dot_flox.pointer.name().to_string())
        }),
        IncludeDescriptor::Remote { remote, name, .. } => {
            name.clone().or_else(|| Some(remote.name().to_string()))
        },
    }
}

/// Render non-empty `includes` as an aligned table.
///
/// `GENERATION` is shown only when at least one entry pins a generation, and
/// `STATUS` is shown only when at least one entry is unlocked.
fn format_includes_table(includes: &[IncludedEnvironment]) -> Result<String> {
    let show_generation = includes.iter().any(|inc| inc.generation.is_some());
    let show_status = includes.iter().any(|inc| !inc.locked);

    let mut tw = table_writer(Vec::new());
    write!(tw, "NAME\tTYPE\tSOURCE")?;
    if show_generation {
        write!(tw, "\tGENERATION")?;
    }
    if show_status {
        write!(tw, "\tSTATUS")?;
    }
    writeln!(tw)?;

    for inc in includes {
        let name = inc.name.as_deref().unwrap_or("-");
        write!(tw, "{}\t{}\t{}", name, inc.kind.as_str(), inc.source)?;
        if show_generation {
            let gen_str = inc
                .generation
                .map_or_else(|| "-".to_string(), |g| g.to_string());
            write!(tw, "\t{gen_str}")?;
        }
        if show_status {
            let status = if inc.locked { "locked" } else { "unlocked" };
            write!(tw, "\t{status}")?;
        }
        writeln!(tw)?;
    }

    Ok(table_string(tw))
}

impl Upgrade {
    #[instrument(name = "upgrade", skip_all)]
    pub async fn handle(self, mut flox: Flox) -> Result<()> {
        let mut environment = self
            .environment
            .detect_concrete_environment(
                &mut flox,
                "Get latest changes to included environments in",
            )
            .await?;

        environment_subcommand_metric!("include::upgrade", environment);
        if let Err(err) = EventsHub::global().record_event(EventKind::CliEnvironmentIncludeUpgrade(
            CliEnvironmentPayload::new(env_detail_from_concrete(&flox, &environment)),
        )) {
            debug!(error = %err, "Failed to record v2 event");
        }

        let description = environment_description(&environment)?;

        let span = info_span!(
            "include upgrade",
            progress = format!(
                "Getting latest changes to environments included in environment {description}..."
            )
        );
        let _former_default_systems_notice =
            message::FormerDefaultSystemsNotice::new(&environment, &flox);
        let result =
            span.in_scope(|| environment.include_upgrade(&flox, self.to_upgrade.clone()))?;

        let include_diff = result.include_diff();
        if include_diff.is_empty() {
            if self.to_upgrade.is_empty() {
                message::info("No included environments have changes.");
            } else {
                for name in self.to_upgrade {
                    message::info(format!("Included environment '{name}' has no changes."))
                }
            }
        } else {
            let mut message = format!("Upgraded {description} with latest changes to:");
            for upgraded in &include_diff {
                message.push_str(&format!("\n- '{upgraded}'"));
            }
            message::updated(message);
            print_overridden_manifest_fields(&result.new_lockfile);

            // `store_path` is only set when the upgrade wrote a new lockfile.
            if result.store_path.is_some() {
                message::print_default_systems_changed(
                    result.old_lockfile.as_ref(),
                    &result.new_lockfile,
                );
            }

            for name in self.to_upgrade {
                if !include_diff.contains(&name) {
                    message::info(format!("Included environment '{name}' has no changes."));
                }
            }
        }

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::PathBuf;

    use bpaf::Parser;
    use flox_core::Version;
    use flox_core::data::environment_ref::RemoteEnvironmentRef;
    use flox_manifest::interfaces::AsTypedOnlyManifest;
    use flox_manifest::lockfile::{Compose, Lockfile};
    use flox_manifest::test_helpers::with_latest_schema;
    use flox_rust_sdk::flox::test_helpers::flox_instance;
    use flox_rust_sdk::models::environment::path_environment::test_helpers::new_path_environment_in;
    use flox_rust_sdk::utils::logging::test_helpers::test_subscriber_message_only;
    use indoc::{formatdoc, indoc};
    use pretty_assertions::assert_eq;
    use tracing::instrument::WithSubscriber;

    use super::*;

    #[test]
    fn include_list_subcommand_name() {
        let parsed = include_commands()
            .to_options()
            .run_inner(&["list"])
            .unwrap();
        assert_eq!(parsed.subcommand_name(), "include::list");
    }

    #[test]
    fn gather_included_environments_empty_locked_and_unlocked() {
        let (flox, tempdir) = flox_instance();

        let unlocked_dir = tempdir.path().join("unlocked");
        fs::create_dir(&unlocked_dir).unwrap();
        let unlocked = ConcreteEnvironment::Path(new_path_environment_in(
            &flox,
            &with_latest_schema(""),
            &unlocked_dir,
        ));
        assert_eq!(
            gather_included_environments(&unlocked, &flox).unwrap(),
            vec![]
        );

        let locked_dir = tempdir.path().join("locked");
        fs::create_dir(&locked_dir).unwrap();
        let mut locked_env = new_path_environment_in(&flox, &with_latest_schema(""), &locked_dir);
        locked_env.lockfile(&flox).unwrap();
        let locked = ConcreteEnvironment::Path(locked_env);
        assert_eq!(
            gather_included_environments(&locked, &flox).unwrap(),
            vec![]
        );
    }

    #[test]
    fn gather_included_environments_locked_local_resolves_env_name_and_alias() {
        let (flox, tempdir) = flox_instance();

        // Directory is `dir_one`, while the environment name in env.json is `actual_one`.
        let dep1_dir = tempdir.path().join("dir_one");
        fs::create_dir(&dep1_dir).unwrap();
        let mut dep1 = new_path_environment_in(&flox, &with_latest_schema(""), &dep1_dir);
        dep1.rename("actual_one".parse().unwrap()).unwrap();
        dep1.lockfile(&flox).unwrap();

        let dep2_dir = tempdir.path().join("dir_two");
        fs::create_dir(&dep2_dir).unwrap();
        let mut dep2 = new_path_environment_in(&flox, &with_latest_schema(""), &dep2_dir);
        dep2.lockfile(&flox).unwrap();

        let composer_dir = tempdir.path().join("composer");
        fs::create_dir(&composer_dir).unwrap();
        let composer_manifest = with_latest_schema(indoc! {r#"
            [include]
            environments = [
                { dir = "../dir_one" },
                { dir = "../dir_two", name = "aliased_two" },
            ]
        "#});
        let mut composer = new_path_environment_in(&flox, &composer_manifest, &composer_dir);
        composer.lockfile(&flox).unwrap();

        let includes =
            gather_included_environments(&ConcreteEnvironment::Path(composer), &flox).unwrap();
        assert_eq!(includes, vec![
            IncludedEnvironment {
                name: Some("actual_one".to_string()),
                kind: IncludeKind::Local,
                source: "../dir_one".to_string(),
                generation: None,
                locked: true,
            },
            IncludedEnvironment {
                name: Some("aliased_two".to_string()),
                kind: IncludeKind::Local,
                source: "../dir_two".to_string(),
                generation: None,
                locked: true,
            },
        ]);
    }

    #[test]
    fn gather_included_environments_locked_remote_and_generation_from_lockfile() {
        let (flox, tempdir) = flox_instance();

        let composer_manifest = with_latest_schema(indoc! {r#"
            [include]
            environments = [
                { dir = "../base" },
                { remote = "acme/team-env", name = "team", generation = 3 },
                { remote = "acme/unpinned" },
            ]
        "#});
        let composer_dir = tempdir.path().join("composer");
        fs::create_dir(&composer_dir).unwrap();
        let composer = new_path_environment_in(&flox, &composer_manifest, &composer_dir);

        let user_manifest = composer.manifest_without_migrating(&flox).unwrap();
        let typed_user = user_manifest.as_typed_only();
        let empty_dep = flox_manifest::Manifest::parse_toml_typed(with_latest_schema(""))
            .unwrap()
            .as_typed_only();

        let lockfile = Lockfile {
            version: Version::<1>,
            manifest: typed_user.clone(),
            packages: vec![],
            compose: Some(Compose {
                composer: typed_user,
                include: vec![
                    LockedInclude {
                        manifest: empty_dep.clone(),
                        name: "base".to_string(),
                        descriptor: IncludeDescriptor::Local {
                            dir: PathBuf::from("../base"),
                            name: None,
                        },
                    },
                    LockedInclude {
                        manifest: empty_dep.clone(),
                        name: "team".to_string(),
                        descriptor: IncludeDescriptor::Remote {
                            remote: RemoteEnvironmentRef::new("acme", "team-env").unwrap(),
                            name: Some("team".to_string()),
                            generation: Some(3),
                        },
                    },
                    LockedInclude {
                        manifest: empty_dep,
                        name: "unpinned".to_string(),
                        descriptor: IncludeDescriptor::Remote {
                            remote: RemoteEnvironmentRef::new("acme", "unpinned").unwrap(),
                            name: None,
                            generation: None,
                        },
                    },
                ],
                warnings: vec![],
            }),
        };
        fs::write(
            composer.lockfile_path(&flox).unwrap(),
            serde_json::to_string_pretty(&lockfile).unwrap(),
        )
        .unwrap();

        let includes =
            gather_included_environments(&ConcreteEnvironment::Path(composer), &flox).unwrap();
        assert_eq!(includes, vec![
            IncludedEnvironment {
                name: Some("base".to_string()),
                kind: IncludeKind::Local,
                source: "../base".to_string(),
                generation: None,
                locked: true,
            },
            IncludedEnvironment {
                name: Some("team".to_string()),
                kind: IncludeKind::Remote,
                source: "acme/team-env".to_string(),
                generation: Some(3),
                locked: true,
            },
            IncludedEnvironment {
                name: Some("unpinned".to_string()),
                kind: IncludeKind::Remote,
                source: "acme/unpinned".to_string(),
                generation: None,
                locked: true,
            },
        ]);
    }

    #[test]
    fn gather_included_environments_unlocked_resolves_available_names() {
        let (flox, tempdir) = flox_instance();

        let existing_dir = tempdir.path().join("existing_dir");
        fs::create_dir(&existing_dir).unwrap();
        let mut existing = new_path_environment_in(&flox, &with_latest_schema(""), &existing_dir);
        existing.rename("resolved_name".parse().unwrap()).unwrap();

        let composer_dir = tempdir.path().join("composer");
        fs::create_dir(&composer_dir).unwrap();
        let composer_manifest = with_latest_schema(indoc! {r#"
            [include]
            environments = [
                { dir = "../existing_dir" },
                { dir = "../missing_dir", name = "explicit_name" },
                { dir = "../missing_unnamed" },
                { remote = "acme/remote-env", generation = 5 },
            ]
        "#});
        let composer = new_path_environment_in(&flox, &composer_manifest, &composer_dir);

        let includes =
            gather_included_environments(&ConcreteEnvironment::Path(composer), &flox).unwrap();
        assert_eq!(includes, vec![
            IncludedEnvironment {
                name: Some("resolved_name".to_string()),
                kind: IncludeKind::Local,
                source: "../existing_dir".to_string(),
                generation: None,
                locked: false,
            },
            IncludedEnvironment {
                name: Some("explicit_name".to_string()),
                kind: IncludeKind::Local,
                source: "../missing_dir".to_string(),
                generation: None,
                locked: false,
            },
            IncludedEnvironment {
                name: None,
                kind: IncludeKind::Local,
                source: "../missing_unnamed".to_string(),
                generation: None,
                locked: false,
            },
            IncludedEnvironment {
                name: Some("remote-env".to_string()),
                kind: IncludeKind::Remote,
                source: "acme/remote-env".to_string(),
                generation: Some(5),
                locked: false,
            },
        ]);
    }

    #[test]
    fn gather_included_environments_stale_lockfile_tracks_per_entry_and_removals() {
        let (flox, tempdir) = flox_instance();

        let dep1_dir = tempdir.path().join("dep1");
        fs::create_dir(&dep1_dir).unwrap();
        let mut dep1 = new_path_environment_in(&flox, &with_latest_schema(""), &dep1_dir);
        dep1.lockfile(&flox).unwrap();

        let dep2_dir = tempdir.path().join("dep2");
        fs::create_dir(&dep2_dir).unwrap();
        new_path_environment_in(&flox, &with_latest_schema(""), &dep2_dir);

        let composer_dir = tempdir.path().join("composer");
        fs::create_dir(&composer_dir).unwrap();
        let initial_manifest = with_latest_schema(indoc! {r#"
            [include]
            environments = [
                { dir = "../dep1" },
            ]
        "#});
        let mut composer = new_path_environment_in(&flox, &initial_manifest, &composer_dir);
        composer.lockfile(&flox).unwrap();

        // Manually edit manifest.toml to add dep2 without re-locking.
        let added_manifest = with_latest_schema(indoc! {r#"
            [include]
            environments = [
                { dir = "../dep1" },
                { dir = "../dep2" },
            ]
        "#});
        fs::write(composer.manifest_path(&flox).unwrap(), added_manifest).unwrap();

        let env = ConcreteEnvironment::Path(composer);
        assert_eq!(gather_included_environments(&env, &flox).unwrap(), vec![
            IncludedEnvironment {
                name: Some("dep1".to_string()),
                kind: IncludeKind::Local,
                source: "../dep1".to_string(),
                generation: None,
                locked: true,
            },
            IncludedEnvironment {
                name: Some("dep2".to_string()),
                kind: IncludeKind::Local,
                source: "../dep2".to_string(),
                generation: None,
                locked: false,
            },
        ]);

        // Manually remove [include] without re-locking: stale lockfile compose is ignored.
        fs::write(env.manifest_path(&flox).unwrap(), with_latest_schema("")).unwrap();
        assert_eq!(gather_included_environments(&env, &flox).unwrap(), vec![]);
    }

    #[test]
    fn resolve_unlocked_include_name_without_base_dir_skips_local_lookup() {
        let fetcher = IncludeFetcher {
            base_directory: None,
        };
        let local = IncludeDescriptor::Local {
            dir: PathBuf::from("../dep1"),
            name: None,
        };
        assert_eq!(resolve_unlocked_include_name(&local, &fetcher), None);

        let local_named = IncludeDescriptor::Local {
            dir: PathBuf::from("../dep1"),
            name: Some("custom".to_string()),
        };
        assert_eq!(
            resolve_unlocked_include_name(&local_named, &fetcher),
            Some("custom".to_string())
        );
    }

    #[tokio::test]
    async fn print_includes_empty_human_and_json() {
        let (subscriber, writer) = test_subscriber_message_only();
        let mut out = Vec::new();
        async {
            List::print_includes(&mut out, &[], false).unwrap();
        }
        .with_subscriber(subscriber)
        .await;
        assert_eq!(String::from_utf8(out).unwrap(), "");
        assert_eq!(writer.to_string(), "ℹ No environments are included.\n");

        let (subscriber, writer) = test_subscriber_message_only();
        let mut out = Vec::new();
        async {
            List::print_includes(&mut out, &[], true).unwrap();
        }
        .with_subscriber(subscriber)
        .await;
        assert_eq!(String::from_utf8(out).unwrap(), "[]\n");
        assert_eq!(writer.to_string(), "");
    }

    #[tokio::test]
    async fn print_includes_table_locked_without_generation() {
        let includes = vec![
            IncludedEnvironment {
                name: Some("base".to_string()),
                kind: IncludeKind::Local,
                source: "../base".to_string(),
                generation: None,
                locked: true,
            },
            IncludedEnvironment {
                name: Some("team-env".to_string()),
                kind: IncludeKind::Remote,
                source: "acme/team-env".to_string(),
                generation: None,
                locked: true,
            },
        ];

        let (subscriber, writer) = test_subscriber_message_only();
        let mut out = Vec::new();
        async {
            List::print_includes(&mut out, &includes, false).unwrap();
        }
        .with_subscriber(subscriber)
        .await;

        assert_eq!(String::from_utf8(out).unwrap(), indoc! {"
            NAME      TYPE    SOURCE
            base      local   ../base
            team-env  remote  acme/team-env
        "});
        assert_eq!(writer.to_string(), "");
    }

    #[tokio::test]
    async fn print_includes_table_with_generation_and_unlocked_status() {
        let includes = vec![
            IncludedEnvironment {
                name: Some("base".to_string()),
                kind: IncludeKind::Local,
                source: "../base".to_string(),
                generation: None,
                locked: true,
            },
            IncludedEnvironment {
                name: Some("team-env".to_string()),
                kind: IncludeKind::Remote,
                source: "acme/team-env".to_string(),
                generation: Some(3),
                locked: false,
            },
            IncludedEnvironment {
                name: None,
                kind: IncludeKind::Local,
                source: "../missing".to_string(),
                generation: None,
                locked: false,
            },
        ];

        let (subscriber, writer) = test_subscriber_message_only();
        let mut out = Vec::new();
        async {
            List::print_includes(&mut out, &includes, false).unwrap();
        }
        .with_subscriber(subscriber)
        .await;

        assert_eq!(String::from_utf8(out).unwrap(), indoc! {"
            NAME      TYPE    SOURCE         GENERATION  STATUS
            base      local   ../base        -           locked
            team-env  remote  acme/team-env  3           unlocked
            -         local   ../missing     -           unlocked
        "});
        assert_eq!(writer.to_string(), indoc! {"
            ℹ One or more included environments are not locked.
            Run 'flox edit' or 'flox activate' to lock them.
        "});
    }

    #[tokio::test]
    async fn print_includes_json_formats_all_fields() {
        let includes = vec![
            IncludedEnvironment {
                name: Some("base".to_string()),
                kind: IncludeKind::Local,
                source: "../base".to_string(),
                generation: None,
                locked: true,
            },
            IncludedEnvironment {
                name: Some("team-env".to_string()),
                kind: IncludeKind::Remote,
                source: "acme/team-env".to_string(),
                generation: Some(3),
                locked: true,
            },
            IncludedEnvironment {
                name: None,
                kind: IncludeKind::Local,
                source: "../missing".to_string(),
                generation: None,
                locked: false,
            },
        ];

        let (subscriber, writer) = test_subscriber_message_only();
        let mut out = Vec::new();
        async {
            List::print_includes(&mut out, &includes, true).unwrap();
        }
        .with_subscriber(subscriber)
        .await;

        assert_eq!(
            String::from_utf8(out).unwrap(),
            formatdoc! {r#"[
              {{
                "name": "base",
                "type": "local",
                "source": "../base",
                "locked": true
              }},
              {{
                "name": "team-env",
                "type": "remote",
                "source": "acme/team-env",
                "generation": 3,
                "locked": true
              }},
              {{
                "name": null,
                "type": "local",
                "source": "../missing",
                "locked": false
              }}
            ]
            "#}
        );
        assert_eq!(writer.to_string(), "");
    }

    #[tokio::test]
    async fn list_handle_succeeds_for_path_environment() {
        let (flox, tempdir) = flox_instance();

        let dep_dir = tempdir.path().join("dep");
        fs::create_dir(&dep_dir).unwrap();
        let mut dep = new_path_environment_in(&flox, &with_latest_schema(""), &dep_dir);
        dep.lockfile(&flox).unwrap();

        let composer_dir = tempdir.path().join("composer");
        fs::create_dir(&composer_dir).unwrap();
        let composer_manifest = with_latest_schema(indoc! {r#"
            [include]
            environments = [
                { dir = "../dep" },
            ]
        "#});
        let mut composer = new_path_environment_in(&flox, &composer_manifest, &composer_dir);
        composer.lockfile(&flox).unwrap();

        List {
            environment: EnvironmentSelect::Dir(composer_dir.clone()),
            json: false,
        }
        .handle(flox)
        .await
        .unwrap();

        let (flox_json, _tempdir_json) = flox_instance();
        List {
            environment: EnvironmentSelect::Dir(composer_dir),
            json: true,
        }
        .handle(flox_json)
        .await
        .unwrap();
    }
}
