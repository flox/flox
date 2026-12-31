use std::env::consts::OS;
use std::fs;
use std::io::{self, Write};
use std::path::Path;

use anyhow::{Result, bail};
use bpaf::Bpaf;
use flox_core::data::environment_ref::ActivateEnvironmentRef;
use flox_events::{CliEnvironmentPayload, EventKind, EventsHub};
use flox_manifest::interfaces::AsLatestSchema;
use flox_manifest::parsed::Inner;
use flox_manifest::parsed::latest::ServiceDescriptor;
use flox_rust_sdk::flox::Flox;
use flox_rust_sdk::providers::services::systemd::render_systemd_unit_file;
use indoc::formatdoc;
use tempfile::NamedTempFile;
use tracing::{debug, instrument};
use xdg::BaseDirectories;

use crate::commands::services::{ServicesEnvironment, guard_service_commands_available};
use crate::commands::{EnvironmentSelect, environment_select};
use crate::environment_subcommand_metric;
use crate::utils::events::env_detail_from_concrete;
use crate::utils::message;

// TODO: Allow output directory to be configurable? But consider whether it
//       would work the same for another backend like launchd
#[derive(Bpaf, Debug, Clone)]
pub struct Persist {
    #[bpaf(external(environment_select), fallback(Default::default()))]
    environment: EnvironmentSelect,

    /// Names of the services to persist
    #[bpaf(positional("name"))]
    names: Vec<String>,
}

impl Persist {
    #[instrument(name = "persist", skip_all)]
    pub async fn handle(self, mut flox: Flox) -> Result<()> {
        let env =
            ServicesEnvironment::from_environment_selection(&mut flox, &self.environment).await?;
        environment_subcommand_metric!("services::persist", env.environment);
        if let Err(err) =
            EventsHub::global().record_event(EventKind::CliEnvironmentServicesPersist(
                CliEnvironmentPayload::new(env_detail_from_concrete(&flox, &env.environment)),
            ))
        {
            debug!(error = %err, "Failed to record v2 event");
        }
        guard_service_commands_available(&env, &flox.system)?;

        let manifest_services = &env.manifest.as_latest_schema().services;
        let services_for_system = manifest_services.copy_for_system(&flox.system);
        let services_to_persist: Vec<_> = if self.names.is_empty() {
            services_for_system.inner().iter().collect()
        } else {
            self.names
                .iter()
                .map(|name| {
                    let descriptor = services_for_system.inner().get(name);
                    let exists_for_other_systems = manifest_services.inner().contains_key(name);
                    match (descriptor, exists_for_other_systems) {
                        (Some(descriptor), _) => Ok((name, descriptor)),
                        (None, true) => Err(super::service_not_available_on_system_error(
                            name,
                            &flox.system,
                        )
                        .into()),
                        (None, false) => Err(super::service_does_not_exist_error(name).into()),
                    }
                })
                .collect::<Result<Vec<_>>>()?
        };

        if services_to_persist.is_empty() {
            message::warning("No services to persist for this system");
            return Ok(());
        }

        let env_ref = ActivateEnvironmentRef::try_from(&env.environment)?;

        // TODO: Detect working systemd install rather than OS?
        match OS {
            "linux" => persist_systemd(env_ref, services_to_persist),
            _ => bail!("This command is currently only supported on Linux systems."),
        }
    }
}

/// A manifest field the generated systemd unit does not carry, with the
/// sentence telling the reader what to do about it.
///
/// `remedy` is `None` where the unit types Flox renders have no counterpart at
/// all, so that the message can say so rather than send the reader looking for
/// a key that does not exist.
struct NotCarried {
    field: &'static str,
    remedy: Option<String>,
}

/// Names the fields of `descriptor` that the generated systemd unit does not
/// carry.
///
/// A unit file is rendered from `command`, `vars`, `is-daemon` and
/// `shutdown.command`. The service orchestration fields are honored by
/// process-compose, which backs `flox activate` and `flox services`, and Flox
/// derives no systemd counterpart for them: `depends-on` would have to name
/// units that may not have been persisted, and ordering and the stop timeout
/// are reached through the `systemd` passthrough instead.
fn fields_not_carried_into_unit(
    service_name: &str,
    descriptor: &ServiceDescriptor,
) -> Vec<NotCarried> {
    // Destructuring here forces a field added to the descriptor to be
    // classified rather than silently joining the carried set. `systems` is
    // applied before this point, and `systemd` is the passthrough the remedies
    // point at.
    let ServiceDescriptor {
        command: _,
        vars: _,
        is_daemon: _,
        shutdown,
        depends_on,
        systemd: _,
        systems: _,
    } = descriptor;
    let passthrough = format!("[services.{service_name}.systemd]");

    let mut fields = Vec::new();
    if depends_on.is_some() {
        fields.push(NotCarried {
            field: "depends-on",
            remedy: Some(format!(
                "Set 'unit.after' or 'unit.requires' under '{passthrough}' to order the unit."
            )),
        });
    }
    let Some(shutdown) = shutdown.as_ref() else {
        return fields;
    };
    if shutdown.timeout_seconds.is_some() {
        fields.push(NotCarried {
            field: "shutdown.timeout-seconds",
            remedy: Some(format!(
                "Set 'service.timeout_stop_sec' under '{passthrough}' to bound the stop."
            )),
        });
    }
    if shutdown.signal.is_some() {
        // `systemd::unit::Service` has no kill-signal field and denies unknown
        // keys, so pointing at the passthrough here would send the reader into
        // a parse error.
        fields.push(NotCarried {
            field: "shutdown.signal",
            remedy: None,
        });
    }
    fields
}

/// Maximum length in bytes of a service name used as `<name>.service`
/// (255-byte `NAME_MAX` minus the 8-byte `.service` suffix; `.path` is shorter).
const MAX_SERVICE_NAME_LEN: usize = 255 - ".service".len();

struct RenderedUnit<'a> {
    service_name: &'a str,
    service_descriptor: &'a ServiceDescriptor,
    unit_filename: String,
    contents: Vec<u8>,
}

fn prepare_systemd_units<'a, E, F>(
    env_ref: &ActivateEnvironmentRef,
    services_to_persist: &[(&'a String, &'a ServiceDescriptor)],
    mut render: F,
) -> Result<Vec<RenderedUnit<'a>>>
where
    E: Into<anyhow::Error>,
    F: FnMut(&ActivateEnvironmentRef, &ServiceDescriptor, &mut Vec<u8>) -> Result<(), E>,
{
    // Validate every name and render every unit into memory before opening or
    // creating anything on disk so a bad name or directive error cannot leave
    // empty, partial, or half-persisted files behind.
    let mut rendered = Vec::with_capacity(services_to_persist.len());
    for &(service_name, service_descriptor) in services_to_persist {
        ensure_safe_unit_name(service_name)?;
        let mut contents = Vec::new();
        render(env_ref, service_descriptor, &mut contents).map_err(Into::into)?;
        rendered.push(RenderedUnit {
            service_name,
            service_descriptor,
            unit_filename: format!("{service_name}.service"),
            contents,
        });
    }
    Ok(rendered)
}

fn write_systemd_units_to_dir(
    unit_dir: &Path,
    rendered_units: Vec<RenderedUnit<'_>>,
) -> Result<()> {
    let planned_paths: Vec<_> = rendered_units
        .iter()
        .map(|unit| (unit, unit_dir.join(&unit.unit_filename)))
        .collect();

    // Refuse symlinks at any target path before persisting anything, and write
    // via a sibling temp file + rename so symlink targets can never be opened
    // or truncated even across concurrent races.
    for (unit, unit_path) in &planned_paths {
        match fs::symlink_metadata(unit_path) {
            Ok(meta) if meta.file_type().is_symlink() => {
                bail!(
                    "Cannot persist service '{}': unit path '{}' is a symbolic link.",
                    unit.service_name,
                    unit_path.display()
                );
            },
            Ok(_) => {},
            Err(err) if err.kind() == io::ErrorKind::NotFound => {},
            Err(err) => return Err(err.into()),
        }
    }

    for (unit, unit_path) in planned_paths {
        let mut tmp = NamedTempFile::new_in(unit_dir)?;
        tmp.write_all(&unit.contents)?;
        tmp.flush()?;
        tmp.persist(&unit_path).map_err(|err| err.error)?;

        // TODO: Differentiate between file creation and update?
        message::updated(format!(
            "Wrote {} to {}",
            unit.unit_filename,
            unit_path.display()
        ));

        // After the line naming the unit, so that the warning reads as being
        // about the unit just written rather than the one before it.
        let not_carried = fields_not_carried_into_unit(unit.service_name, unit.service_descriptor);
        if !not_carried.is_empty() {
            let names = not_carried
                .iter()
                .map(|entry| format!("'{}'", entry.field))
                .collect::<Vec<_>>()
                .join(", ");
            let remedies = not_carried
                .iter()
                .map(|entry| match &entry.remedy {
                    Some(remedy) => remedy.clone(),
                    None => format!(
                        "There is no systemd equivalent for '{}', so the unit stops with the default signal.",
                        entry.field
                    ),
                })
                .collect::<Vec<_>>()
                .join("\n");
            message::warning(formatdoc! {"
                Service '{}' sets options that '{}' does not carry: {names}.
                {remedies}
            ", unit.service_name, unit.unit_filename});
        }
    }

    message::info("To apply the changes, run: 'systemctl --user daemon-reload'");

    Ok(())
}

fn persist_systemd(
    env_ref: ActivateEnvironmentRef,
    services_to_persist: Vec<(&String, &ServiceDescriptor)>,
) -> Result<()> {
    let rendered_units =
        prepare_systemd_units(&env_ref, &services_to_persist, render_systemd_unit_file)?;
    let systemd_dirs = BaseDirectories::with_prefix("systemd/user");
    let unit_dir = systemd_dirs.create_config_directory("")?;
    write_systemd_units_to_dir(&unit_dir, rendered_units)
}

/// Reject service names that are not usable as a single, safe unit filename
/// component.
///
/// `persist_systemd` derives the unit filename from the service name
/// (`<name>.service`). Service names are manifest map keys and are not
/// otherwise constrained, so unsafe characters or names could traverse out of
/// `~/.config/systemd/user/`, create systemd template units (`@`), hide units as
/// dotfiles (`.`, which systemd ignores), exceed `NAME_MAX`, or inject control
/// sequences into terminal output.
fn ensure_safe_unit_name(service_name: &str) -> Result<()> {
    let is_unsafe = service_name.is_empty()
        || service_name.starts_with('.')
        || service_name.len() > MAX_SERVICE_NAME_LEN
        || service_name.contains('@')
        || service_name.chars().any(|c| {
            std::path::is_separator(c) || c == '\\' || c.is_control() || c.is_whitespace()
        });
    if is_unsafe {
        bail!(
            "Cannot persist service {service_name:?}: a service name used as a unit filename must be 1..={MAX_SERVICE_NAME_LEN} bytes, must not start with '.', and must not contain path separators, '@', whitespace, or control characters."
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::symlink;

    use flox_manifest::parsed::latest::ServiceDescriptor;
    use tempfile::tempdir;

    use super::*;

    fn test_env_ref() -> ActivateEnvironmentRef {
        ActivateEnvironmentRef::Local(Path::new("/test/env").to_path_buf())
    }

    fn test_descriptor() -> ServiceDescriptor {
        ServiceDescriptor {
            command: "echo hello".to_string(),
            vars: None,
            is_daemon: None,
            shutdown: None,
            depends_on: None,
            systemd: None,
            systems: None,
        }
    }

    #[test]
    fn ordinary_service_names_are_accepted() {
        let max_len_name = "a".repeat(MAX_SERVICE_NAME_LEN);
        for name in ["web", "my-service", "db_1", "a.b", max_len_name.as_str()] {
            assert!(
                ensure_safe_unit_name(name).is_ok(),
                "expected service name {name:?} to be accepted"
            );
        }
    }

    #[test]
    fn unsafe_service_names_are_rejected() {
        let too_long_name = "a".repeat(MAX_SERVICE_NAME_LEN + 1);
        for name in [
            "",
            ".",
            "..",
            ".hidden",
            ".service",
            "/abs",
            "a/b",
            "../../tmp/evil",
            "a/../b",
            r"a\b",
            "foo\0bar",
            "foo\nbar",
            "foo\rbar",
            "foo\tbar",
            "foo\x1b[31mbar",
            "foo@bar",
            "foo@",
            "foo bar",
            "foo\u{00a0}bar",
            too_long_name.as_str(),
        ] {
            let err = ensure_safe_unit_name(name).unwrap_err();
            assert!(
                !err.to_string().contains('\x1b') && !err.to_string().contains('\n'),
                "error message for {name:?} must not contain raw control chars: {err}"
            );
        }
    }

    #[test]
    fn render_failure_does_not_create_or_truncate_unit_files() {
        let dir = tempdir().unwrap();
        let unit_dir = dir.path();
        let existing_path = unit_dir.join("web.service");
        fs::write(&existing_path, "existing unit contents\n").unwrap();

        let env_ref = test_env_ref();
        let good_name = "web".to_string();
        let bad_name = "failing".to_string();
        let desc = test_descriptor();
        let services = vec![(&good_name, &desc), (&bad_name, &desc)];

        let mut calls = 0usize;
        let err = prepare_systemd_units(&env_ref, &services, |env_ref, d, buf| {
            calls += 1;
            if calls == 2 {
                anyhow::bail!("simulated directive validation failure");
            }
            render_systemd_unit_file(env_ref, d, buf).map_err(anyhow::Error::from)
        })
        .err()
        .expect("second service render failure should abort");
        assert!(
            err.to_string()
                .contains("simulated directive validation failure")
        );
        assert_eq!(
            fs::read_to_string(&existing_path).unwrap(),
            "existing unit contents\n",
            "existing unit file must remain untouched when render fails"
        );
    }

    #[test]
    fn symlink_unit_file_is_rejected_without_overwriting_target() {
        let dir = tempdir().unwrap();
        let target_path = dir.path().join("outside-target.txt");
        fs::write(&target_path, "untouched secret").unwrap();

        let unit_dir = dir.path().join("systemd-user");
        fs::create_dir_all(&unit_dir).unwrap();
        let regular_path = unit_dir.join("other.service");
        fs::write(&regular_path, "original other unit").unwrap();
        let link_path = unit_dir.join("web.service");
        symlink(&target_path, &link_path).unwrap();

        let env_ref = test_env_ref();
        let other_name = "other".to_string();
        let web_name = "web".to_string();
        let desc = test_descriptor();
        let services = vec![(&other_name, &desc), (&web_name, &desc)];

        let rendered =
            prepare_systemd_units(&env_ref, &services, render_systemd_unit_file).unwrap();
        let err = write_systemd_units_to_dir(&unit_dir, rendered).unwrap_err();
        assert!(err.to_string().contains("symbolic link"));
        assert_eq!(
            fs::read_to_string(&target_path).unwrap(),
            "untouched secret"
        );
        assert!(
            fs::symlink_metadata(&link_path)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert_eq!(
            fs::read_to_string(&regular_path).unwrap(),
            "original other unit"
        );
    }

    #[test]
    fn persist_writes_atomically_and_updates_existing_regular_file() {
        let dir = tempdir().unwrap();
        let unit_dir = dir.path();
        let unit_path = unit_dir.join("web.service");
        fs::write(&unit_path, "stale unit").unwrap();

        let env_ref = test_env_ref();
        let web_name = "web".to_string();
        let desc = test_descriptor();
        let services = vec![(&web_name, &desc)];

        let rendered =
            prepare_systemd_units(&env_ref, &services, render_systemd_unit_file).unwrap();
        write_systemd_units_to_dir(unit_dir, rendered).unwrap();

        let written = fs::read_to_string(&unit_path).unwrap();
        assert!(written.contains("[Service]"));
        assert!(written.contains("ExecStart=flox activate -d /test/env -- exec bash -c"));

        let entries: Vec<_> = fs::read_dir(unit_dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        assert_eq!(entries, vec!["web.service".to_string()]);
    }
}
