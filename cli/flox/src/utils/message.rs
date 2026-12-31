use std::collections::BTreeMap;
use std::fmt::Display;
use std::io::Write;
use std::path::{Path, PathBuf};

use crossterm::style::Stylize;
use flox_core::data::System;
use flox_core::util::message::{format_error, format_updated};
pub use flox_core::util::message::{stderr_supports_color, stdout_supports_color};
use flox_manifest::Manifest;
use flox_manifest::compose::{COMPOSER_MANIFEST_ID, Warning};
use flox_manifest::interfaces::AsLatestSchema;
use flox_manifest::lockfile::{LockedPackage, Lockfile, PackageOutputs, default_systems_change};
use flox_manifest::parsed::Inner;
use flox_manifest::parsed::common::DEFAULT_GROUP_NAME;
use flox_manifest::parsed::latest::{PkgGroups, SelectedOutputs};
use flox_manifest::raw::{DEFAULT_SYSTEMS_STR, PackageToInstall, RETIRED_SYSTEM};
use flox_rust_sdk::flox::Flox;
use flox_rust_sdk::models::environment::managed_environment::ManagedEnvironment;
use flox_rust_sdk::models::environment::{
    ConcreteEnvironment,
    Environment,
    SingleSystemUpgradeDiff,
};
use indoc::formatdoc;
use minus::{ExitStrategy, Pager, page_all};
use tracing::{debug, info};

use crate::utils::upgrade_output::render_diff_flagging_older_revisions;

/// The terminal's current width in columns, or 80 if it can't be
/// determined (not connected to a terminal). `textwrap`'s `terminal_size`
/// feature already provides this fallback; wrapped here so callers go
/// through `message::` rather than reaching for `textwrap` directly.
pub(crate) fn terminal_width() -> usize {
    // Measured on stderr, not stdout: everything sized by this renders
    // there -- `message::` goes through `tracing`, whose subscriber writes
    // to stderr, and glow is handed a dup of that same fd. `termwidth()`
    // reads stdout, so `flox activate >out` on a tty would wrap the
    // description at the 80-column fallback instead of the real width.
    terminal_size::terminal_size_of(std::io::stderr())
        .map(|(terminal_size::Width(columns), _)| columns as usize)
        .unwrap_or(80)
}

/// Write a message to stderr.
///
/// This is printed via the message_layer tracing subscriber
fn print_message(v: impl Display) {
    info!("{v}");
}

fn print_message_to_buffer(out: &mut impl Write, v: impl Display) {
    writeln!(out, "{v}").unwrap();
}

/// alias for [print_message]
pub(crate) fn plain(v: impl Display) {
    print_message(v);
}

/// Write a message through tracing regardless of verbosity or `RUST_LOG`.
pub(crate) fn unconditional(v: impl Display) {
    info!(target: "flox::utils::message::unconditional", "{v}");
}

pub(crate) fn error(v: impl Display) {
    print_message(format_error(v));
}
pub(crate) fn created(v: impl Display) {
    let icon = if stderr_supports_color() {
        "⚡︎".yellow().to_string()
    } else {
        "⚡︎".to_string()
    };
    print_message(std::format_args!("{icon} {v}"));
}
/// double width character, add an additional space for alignment
pub(crate) fn deleted(v: impl Display) {
    let icon = if stderr_supports_color() {
        "━".red().to_string()
    } else {
        "━".to_string()
    };
    print_message(std::format_args!("{icon} {v}"));
}
pub(crate) fn updated(v: impl Display) {
    print_message(format_updated(v));
}
/// Shown only at `-v` verbosity (`flox::utils::message=debug` filter).
pub(crate) fn verbose(v: impl Display) {
    debug!("{v}");
}
/// double width character, add an additional space for alignment
pub(crate) fn info(v: impl Display) {
    let icon = if stderr_supports_color() {
        "ℹ".blue().to_string()
    } else {
        "ℹ".to_string()
    };
    print_message(std::format_args!("{icon} {v}"));
}
/// double width character, add an additional space for alignment
pub(crate) fn warning(v: impl Display) {
    let icon = if stderr_supports_color() {
        "!".yellow().to_string()
    } else {
        "!".to_string()
    };
    print_message(std::format_args!("{icon} {v}"));
}

/// double width character, add an additional space for alignment
pub(crate) fn warning_to_buffer(out: &mut impl Write, v: impl Display) {
    let icon = if stderr_supports_color() {
        "!".yellow().to_string()
    } else {
        "!".to_string()
    };
    print_message_to_buffer(out, std::format_args!("{icon} {v}"));
}

pub(crate) fn package_installed(pkg: &PackageToInstall, environment_description: &str) {
    updated(format!(
        "'{}' installed to environment {environment_description}",
        pkg.id()
    ));
}

/// Page large output to terminal stdout.
/// The output will be printed without a pager if it's not larger than the
/// terminal window or the terminal is not interactive.
pub(crate) fn page_output(s: impl Into<String>) -> anyhow::Result<()> {
    let pager = Pager::new();

    // Allow destructors to run.
    pager.set_exit_strategy(ExitStrategy::PagerQuit)?;
    // Don't use pager if output fits in terminal.
    pager.set_run_no_overflow(false)?;

    pager.set_text(s)?;
    page_all(pager)?;

    Ok(())
}

/// Display a message for packages that were successfully installed for all
/// requested systems.
pub(crate) fn packages_successfully_installed(
    pkgs: &[PackageToInstall],
    environment_description: &str,
) {
    if !pkgs.is_empty() {
        let pkg_list = pkgs
            .iter()
            .map(|p| format!("'{}'", p.id()))
            .collect::<Vec<_>>()
            .join(", ");
        updated(format!(
            "{pkg_list} installed to environment {environment_description}"
        ));
    }
}

/// Display messages for each package that could only be installed for some of
/// the requested systems.
pub(crate) fn packages_installed_with_system_subsets(pkgs: &[PackageToInstall]) {
    for pkg in pkgs.iter() {
        // Sort for deterministic output: `systems()` order follows the catalog
        // response, so without sorting the message order is unstable.
        // Only `None` for flakes, which can't reach this code path anyway.
        let mut systems = pkg.systems().unwrap_or_default();
        systems.sort();
        warning(format!(
            "'{}' installed only for the following systems: {}",
            pkg.id(),
            systems.join(", ")
        ))
    }
}

/// Display the packages that were already in the environment and changed as a
/// result of an install. The list is laid out as `flox upgrade` lays out its
/// own, with one addition: a package that moved to an older catalog revision
/// is marked `(older rev, <date> -> <date>)`.
///
/// Prints nothing when `changed` is empty.
pub(crate) fn packages_changed_by_install(
    changed: &SingleSystemUpgradeDiff,
    environment_description: &str,
) {
    if !changed.is_empty() {
        let rendered = render_diff_flagging_older_revisions(changed);
        info(format!(
            "Other packages in environment {environment_description} changed:\n{rendered}"
        ));
    }
}

/// Display a message for packages whose outputs were updated.
pub(crate) fn packages_outputs_updated(
    pkgs: &[(PackageToInstall, SelectedOutputs)],
    environment_description: &str,
) {
    for (pkg, outputs) in pkgs {
        updated(format!(
            "'{}' outputs updated to '{outputs}' in environment {environment_description}",
            pkg.id(),
        ));
    }
}

/// Display a message for packages that were requested but were already installed.
pub(crate) fn packages_already_installed(pkgs: &[PackageToInstall], environment_description: &str) {
    let already_installed_msg = match pkgs {
        [] => None,
        [pkg] => Some(format!(
            "Package with id '{}' already installed to environment {environment_description}",
            pkg.id()
        )),
        pkgs => {
            let joined = pkgs
                .iter()
                .map(|p| format!("'{}'", p.id()))
                .collect::<Vec<_>>();
            let joined = joined.join(", ");
            Some(format!(
                "Packages with ids {joined} already installed to environment {environment_description}"
            ))
        },
    };
    if let Some(msg) = already_installed_msg {
        warning(msg)
    }
}

pub(crate) fn packages_with_additional_outputs(
    new_pkgs: &[PackageToInstall],
    lockfile: &Lockfile,
    current_system: &System,
) {
    let mut pkgs_with_additional_outputs = vec![];
    let locked_pkgs = lockfile.packages.as_slice();
    // Yes this is n^2, but n is small
    for pkg in new_pkgs.iter() {
        // When the user explicitly selected outputs (^.. or ^out,man) the hint
        // is redundant — they already know what they are and aren't selecting.
        if pkg.outputs().is_some() {
            continue;
        }
        let install_id = pkg.id();
        for locked in locked_pkgs.iter() {
            if (locked.install_id() == install_id) && (locked.system() == current_system) {
                match locked {
                    LockedPackage::Catalog(locked) => {
                        let maybe_matched = locked.outputs_match_outputs_to_install();
                        if maybe_matched.is_some_and(|matched| !matched) {
                            pkgs_with_additional_outputs.push(install_id);
                        }
                    },
                    LockedPackage::Flake(locked) => {
                        let maybe_matched = locked.outputs_match_outputs_to_install();
                        if maybe_matched.is_some_and(|matched| !matched) {
                            pkgs_with_additional_outputs.push(install_id);
                        }
                    },
                    _ => {},
                }
            }
        }
    }
    let maybe_msg = match pkgs_with_additional_outputs.as_slice() {
        [] => None,
        [pkg] => Some(format!(
            "'{pkg}' has additional outputs, use 'flox list -a' to see more"
        )),
        pkgs => {
            let joined = pkgs.iter().map(|p| format!("'{}'", p)).collect::<Vec<_>>();
            let joined = joined.join(", ");
            Some(format!(
                "{joined} have additional outputs, use 'flox list -a' to see more"
            ))
        },
    };
    if let Some(msg) = maybe_msg {
        info(msg)
    }
}

/// Display a message for packages that are newly overridden by the composing manifest
pub(crate) fn packages_newly_overridden_by_composer(pkgs: &[String]) {
    let already_installed_msg = match pkgs {
        [] => None,
        [pkg] => Some(format!(
            "This environment now overrides package with id '{}'",
            pkg
        )),
        pkgs => {
            let joined = pkgs.iter().map(|p| format!("'{}'", p)).collect::<Vec<_>>();
            let joined = joined.join(", ");
            Some(format!(
                "This environment now overrides packages with ids {joined}"
            ))
        },
    };
    if let Some(msg) = already_installed_msg {
        info(msg)
    }
}

/// Format a list of overridden fields for an environment.
fn format_overridden_fields(fields: &[String]) -> String {
    fields
        .iter()
        .map(|key| format!("  - {}", key))
        .collect::<Vec<_>>()
        .join("\n")
}

/// Print notices for any environments that have overridden fields during composition.
pub(crate) fn print_overridden_manifest_fields(lockfile: &Lockfile) {
    let Some(ref compose) = lockfile.compose else {
        return;
    };

    type Field = String;
    type Environment = String;

    // De-duplicate fields by the last "winning" environment.
    let winning_env_by_field: BTreeMap<Field, Environment> = compose
        .warnings
        .iter()
        .filter_map(|warning_context| match &warning_context.warning {
            Warning::Overriding(field) => Some((
                field.to_string(),
                warning_context.higher_priority_name.clone(),
            )),
            _ => None,
        })
        .collect();

    // Invert the de-duplicated map.
    let mut fields_by_env: BTreeMap<Environment, Vec<Field>> = BTreeMap::new();
    for (field, env) in winning_env_by_field {
        fields_by_env.entry(env).or_default().push(field);
    }

    // Sort the notices by the order that the environments were included and
    // then the current composer environment (if present) last.
    let mut messages_by_env: Vec<String> = Vec::new();
    let ordered_envs = compose.include.iter().map(|include| include.name.clone());
    for env in ordered_envs {
        if let Some(fields) = fields_by_env.get(&env) {
            messages_by_env.push(format!(
                "- Environment '{}' set:\n{}",
                env,
                format_overridden_fields(fields),
            ));
        }
    }
    if let Some(fields) = fields_by_env.get(COMPOSER_MANIFEST_ID) {
        messages_by_env.push(format!(
            "- This environment set:\n{}",
            format_overridden_fields(fields),
        ));
    }
    if !messages_by_env.is_empty() {
        let message = formatdoc! {"
                The following manifest fields were overridden during merging:
                {}", messages_by_env.join("\n")
        };
        info(message);
    }
}

/// Warn about `[pkg-groups.<NAME>]` tables in the environment's own manifest
/// that no package uses, which usually means the pkg-group name has a typo.
///
/// `toplevel` is skipped, since packages join it by default. Packages from
/// included environments count, since the settings apply to them too.
pub(crate) fn print_unused_pkg_groups(lockfile: &Lockfile) {
    let (user_manifest, merged_manifest) = match (
        lockfile.migrated_user_manifest(),
        lockfile.migrated_manifest(),
    ) {
        (Ok(user_manifest), Ok(merged_manifest)) => (user_manifest, merged_manifest),
        (Err(err), _) | (_, Err(err)) => {
            debug!(%err, "failed to read manifests for unused pkg-groups");
            return;
        },
    };
    let merged_manifest = merged_manifest.as_latest_schema();
    for group in user_manifest.as_latest_schema().pkg_groups.inner().keys() {
        if group == DEFAULT_GROUP_NAME || merged_manifest.group_has_packages(group) {
            continue;
        }
        warning(format!(
            "No package is in pkg-group '{group}', so '{settings}' has no effect.",
            settings = PkgGroups::key_path(group),
        ));
    }
}

/// Report when re-locking changed the implicit default systems the environment
/// is locked for, e.g. because a newer Flox with a different default set
/// re-locked an environment without explicit `options.systems`.
pub(crate) fn print_default_systems_changed(
    old_lockfile: Option<&Lockfile>,
    new_lockfile: &Lockfile,
) {
    let Some(old_lockfile) = old_lockfile else {
        return;
    };

    let change = match default_systems_change(old_lockfile, new_lockfile) {
        Ok(Some(change)) => change,
        Ok(None) => return,
        // A warning must never fail the command that triggered the re-lock.
        Err(err) => {
            debug!(%err, "failed to detect default systems change");
            return;
        },
    };

    for system in change.removed {
        // Locking rejects the retired system in 'options.systems', so adding
        // it back is no way to reinstall.
        let next_step = if system == RETIRED_SYSTEM {
            format!("Flox no longer supports '{system}'")
        } else {
            format!("To reinstall, add '{system}' to 'options.systems' with 'flox edit'")
        };
        warning(formatdoc! {"
            packages have been removed from lockfile for '{system}'
            {next_step}"});
    }

    for system in change.added {
        info(format!("packages have been added for '{system}'"));
    }
}

pub(crate) fn local_change(env: &ConcreteEnvironment) {
    if let ConcreteEnvironment::Managed(env) = env {
        linked_directory_change(env);
    }
}

pub(crate) fn linked_directory_change(env: &ManagedEnvironment) {
    let Ok(dir) = env.parent_path() else { return };
    info(formatdoc! {"
        Changes to {name} are local to '{path}'.
        Run 'flox push' in that directory to send them to FloxHub.",
        name = env.env_ref(), path = dir.display()
    });
}

/// Warns, when dropped, if the environment's manifest.toml had the systems
/// `flox init` used to write into every manifest when this was created and no
/// longer has them.
///
/// Any lock or edit that writes manifest.toml may remove them, and many are
/// reached through calls that return no trace of it, so this compares the file
/// itself. Create one before a command first locks, and only one per command,
/// since each prints on its own. Dropping it on an error path still warns, so
/// a command that fails after rewriting the manifest says so.
///
/// Only for commands that can't change `options.systems` otherwise; an edit
/// that removes them is the user's choice, so `flox edit` reports
/// [EditResult::Changed]'s `former_default_systems_removed` instead.
///
/// [EditResult::Changed]: flox_rust_sdk::models::environment::EditResult::Changed
#[must_use = "it warns when dropped, so dropping it at once never warns"]
pub(crate) struct FormerDefaultSystemsNotice {
    /// The manifest, if it had the former default systems.
    manifest_path: Option<PathBuf>,
}

impl FormerDefaultSystemsNotice {
    pub(crate) fn new(environment: &impl Environment, flox: &Flox) -> Self {
        let manifest_path = environment
            .manifest_path(flox)
            .ok()
            .filter(|path| has_former_default_systems(path));
        Self { manifest_path }
    }
}

impl Drop for FormerDefaultSystemsNotice {
    fn drop(&mut self) {
        let Some(manifest_path) = self.manifest_path.take() else {
            return;
        };
        // A manifest that can no longer be read wasn't rewritten by a lock.
        if Manifest::read_typed(&manifest_path).is_ok_and(|m| !m.has_former_default_systems()) {
            print_former_default_systems_removed();
        }
    }
}

fn has_former_default_systems(manifest_path: &Path) -> bool {
    Manifest::read_typed(manifest_path).is_ok_and(|manifest| manifest.has_former_default_systems())
}

/// Report that `options.systems` were removed from manifest.toml because they
/// were the systems `flox init` used to write into every manifest.
pub(crate) fn print_former_default_systems_removed() {
    warning(formatdoc! {"
        Removed 'options.systems' from manifest.toml since Flox no longer supports '{RETIRED_SYSTEM}'.
        It listed the systems 'flox init' used to add to every manifest, so the environment now uses the default systems ({default_systems}).",
        default_systems = DEFAULT_SYSTEMS_STR.join(", "),
    });
}

#[cfg(test)]
mod tests {
    use std::fs;

    use flox_core::Version;
    use flox_manifest::interfaces::AsTypedOnlyManifest;
    use flox_manifest::lockfile::test_helpers::fake_catalog_package_lock;
    use flox_manifest::parsed::Inner;
    use flox_manifest::parsed::latest::{ManifestLatest, ManifestPackageDescriptor};
    use flox_manifest::raw::test_helpers::mk_test_manifest_from_contents;
    use flox_manifest::test_helpers::with_latest_schema;
    use flox_rust_sdk::flox::test_helpers::flox_instance;
    use flox_rust_sdk::models::environment::Environment;
    use flox_rust_sdk::models::environment::path_environment::test_helpers::{
        new_path_environment,
        new_path_environment_in,
    };
    use flox_rust_sdk::utils::logging::test_helpers::test_subscriber_message_only;
    use flox_test_utils::manifests::FORMER_DEFAULT_SYSTEMS;
    use indoc::indoc;
    use pretty_assertions::assert_eq;
    use tracing::instrument::WithSubscriber;

    use super::*;

    /// Build a lockfile with a single catalog package locked for
    /// `locked_systems`, optionally with explicit `options.systems` in the
    /// embedded manifest.
    fn lockfile_locked_for_systems(
        locked_systems: &[&str],
        options_systems: Option<&[&str]>,
    ) -> Lockfile {
        let (iid, mut descriptor, locked) = fake_catalog_package_lock("hello", None);
        if let ManifestPackageDescriptor::Catalog(ref mut descriptor) = descriptor {
            descriptor.systems = None;
        } else {
            panic!("Expected a catalog descriptor");
        }

        let mut manifest = ManifestLatest::default();
        manifest.options.systems =
            options_systems.map(|systems| systems.iter().map(|s| s.to_string()).collect());
        manifest.install.inner_mut().insert(iid, descriptor);

        let packages = locked_systems
            .iter()
            .map(|system| {
                let mut locked = locked.clone();
                locked.system = system.to_string();
                locked.into()
            })
            .collect();

        Lockfile {
            version: Version::<1>,
            manifest: manifest.as_typed_only(),
            packages,
            compose: None,
        }
    }

    /// Settings for a pkg-group that no package is in, e.g. because of a typo,
    /// are reported, unless they're for `toplevel`.
    #[tokio::test]
    async fn print_unused_pkg_groups_reports_groups_without_packages() {
        let manifest = mk_test_manifest_from_contents(with_latest_schema(indoc! {r#"
            [install]
            gh.pkg-path = "gh"
            gh.pkg-group = "legacy"

            [pkg-groups.legacy]
            stability = "lts"

            [pkg-groups.legcy]
            stability = "lts"

            [pkg-groups.toplevel]
            stability = "stable"
        "#}));
        let lockfile = Lockfile {
            manifest: manifest.as_latest_schema().as_typed_only(),
            ..Default::default()
        };

        let (subscriber, writer) = test_subscriber_message_only();
        async {
            print_unused_pkg_groups(&lockfile);
        }
        .with_subscriber(subscriber)
        .await;

        assert_eq!(writer.to_string(), indoc! {"
            ! No package is in pkg-group 'legcy', so 'pkg-groups.legcy' has no effect.
            "});
    }

    #[tokio::test]
    async fn print_default_systems_changed_reports_added_and_removed() {
        let old = lockfile_locked_for_systems(
            &[
                "aarch64-darwin",
                "aarch64-linux",
                "x86_64-darwin",
                "x86_64-linux",
            ],
            None,
        );
        let new = lockfile_locked_for_systems(
            &[
                "aarch64-darwin",
                "aarch64-linux",
                "riscv64-linux",
                "x86_64-linux",
            ],
            None,
        );

        let (subscriber, writer) = test_subscriber_message_only();
        async {
            print_default_systems_changed(Some(&old), &new);
        }
        .with_subscriber(subscriber)
        .await;

        assert_eq!(writer.to_string(), indoc! {"
            ! packages have been removed from lockfile for 'x86_64-darwin'
            Flox no longer supports 'x86_64-darwin'
            ℹ packages have been added for 'riscv64-linux'
            "});
    }

    #[tokio::test]
    async fn print_default_systems_changed_removal_only() {
        let old = lockfile_locked_for_systems(
            &[
                "aarch64-darwin",
                "aarch64-linux",
                "riscv64-linux",
                "x86_64-linux",
            ],
            None,
        );
        let new =
            lockfile_locked_for_systems(&["aarch64-darwin", "aarch64-linux", "x86_64-linux"], None);

        let (subscriber, writer) = test_subscriber_message_only();
        async {
            print_default_systems_changed(Some(&old), &new);
        }
        .with_subscriber(subscriber)
        .await;

        assert_eq!(writer.to_string(), indoc! {"
            ! packages have been removed from lockfile for 'riscv64-linux'
            To reinstall, add 'riscv64-linux' to 'options.systems' with 'flox edit'
            "});
    }

    /// The notice warns only if the manifest had the former default systems
    /// when it was created and has lost them by the time it is dropped.
    #[tokio::test]
    async fn former_default_systems_notice_warns_after_removal_only() {
        let (flox, tempdir) = flox_instance();
        let env = new_path_environment_in(&flox, FORMER_DEFAULT_SYSTEMS, tempdir.path());
        let manifest_path = env.manifest_path(&flox).unwrap();
        let without_systems = "version = 1\n";

        let (subscriber, writer) = test_subscriber_message_only();
        async {
            drop(FormerDefaultSystemsNotice::new(&env, &flox));

            let notice = FormerDefaultSystemsNotice::new(&env, &flox);
            fs::write(&manifest_path, without_systems).unwrap();
            drop(notice);

            drop(FormerDefaultSystemsNotice::new(&env, &flox));
        }
        .with_subscriber(subscriber)
        .await;

        assert_eq!(writer.to_string(), indoc! {"
            ! Removed 'options.systems' from manifest.toml since Flox no longer supports 'x86_64-darwin'.
            It listed the systems 'flox init' used to add to every manifest, so the environment now uses the default systems (aarch64-darwin, aarch64-linux, x86_64-linux).
            "});
    }

    #[tokio::test]
    async fn print_default_systems_changed_silent_when_explicit_or_first_lock() {
        let systems = ["aarch64-darwin", "aarch64-linux", "x86_64-linux"];
        let explicit = lockfile_locked_for_systems(&systems, Some(&systems));
        let implicit = lockfile_locked_for_systems(
            &[
                "aarch64-darwin",
                "aarch64-linux",
                "x86_64-darwin",
                "x86_64-linux",
            ],
            None,
        );

        let (subscriber, writer) = test_subscriber_message_only();
        async {
            print_default_systems_changed(Some(&explicit), &implicit);
            print_default_systems_changed(Some(&implicit), &explicit);
            print_default_systems_changed(None, &implicit);
        }
        .with_subscriber(subscriber)
        .await;

        assert_eq!(writer.to_string(), "");
    }

    #[tokio::test]
    async fn test_print_overridden_manifest_fields() {
        let (flox, _tempdir) = flox_instance();

        let mut dep1 = new_path_environment(&flox, indoc! {r#"
            version = 1

            [vars]
            overridden_by_all = "set by dep1"
            overridden_by_dep2 = "set by dep1"
            overridden_by_composer = "set by dep1"
        "#});
        dep1.lockfile(&flox).unwrap();

        let mut dep2 = new_path_environment(&flox, indoc! {r#"
            version = 1

            [vars]
            overridden_by_all = "updated by dep2"
            overridden_by_dep2 = "updated by dep2"
        "#});
        dep2.lockfile(&flox).unwrap();

        let composer_original_manifest = formatdoc! {r#"
            version = 1

            [vars]
            overridden_by_all = "updated by composer"
            overridden_by_composer = "updated by composer"

            [include]
            environments = [
                {{ dir = "{dep1_dir}", name = "dep_one" }},
                {{ dir = "{dep2_dir}", name = "dep_two" }},
            ]"#,
            dep1_dir = dep1.parent_path().unwrap().to_string_lossy(),
            dep2_dir = dep2.parent_path().unwrap().to_string_lossy(),
        };
        let mut composer = new_path_environment(&flox, &composer_original_manifest);
        let lockfile = composer.lockfile(&flox).unwrap().into();

        let (subscriber, writer) = test_subscriber_message_only();
        async {
            print_overridden_manifest_fields(&lockfile);
        }
        .with_subscriber(subscriber)
        .await;

        // - environments are listed by the order they were included
        // - composer environment is listed last
        // - environment `dep_one` doesn't appear because its fields are overridden later
        assert_eq!(writer.to_string(), indoc! {"
            ℹ The following manifest fields were overridden during merging:
            - Environment 'dep_two' set:
              - vars.overridden_by_dep2
            - This environment set:
              - vars.overridden_by_all
              - vars.overridden_by_composer
            "});
    }
}
