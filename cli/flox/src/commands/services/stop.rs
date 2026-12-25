use anyhow::{Result, bail};
use bpaf::Bpaf;
use flox_core::data::System;
use flox_events::{CliEnvironmentPayload, EventKind, EventsHub};
use flox_manifest::interfaces::AsLatestSchema;
use flox_manifest::parsed::latest::Services;
use flox_rust_sdk::flox::Flox;
use flox_rust_sdk::providers::services::process_compose::{
    ProcessStates,
    ServiceError,
    stop_services,
};
use tracing::{debug, instrument};

use crate::commands::services::{ServicesEnvironment, guard_service_commands_available};
use crate::commands::{EnvironmentSelect, environment_select};
use crate::environment_subcommand_metric;
use crate::utils::events::env_detail_from_concrete;
use crate::utils::message;

#[derive(Bpaf, Debug, Clone)]
pub struct Stop {
    #[bpaf(external(environment_select), fallback(Default::default()))]
    environment: EnvironmentSelect,

    /// Names of the services to stop
    #[bpaf(positional("name"))]
    names: Vec<String>,
}

impl Stop {
    #[instrument(name = "stop", skip_all)]
    pub async fn handle(self, mut flox: Flox) -> Result<()> {
        let env =
            ServicesEnvironment::from_environment_selection(&mut flox, &self.environment).await?;
        environment_subcommand_metric!("services::stop", env.environment);
        if let Err(err) = EventsHub::global().record_event(EventKind::CliEnvironmentServicesStop(
            CliEnvironmentPayload::new(env_detail_from_concrete(&flox, &env.environment)),
        )) {
            debug!(error = %err, "Failed to record v2 event");
        }
        guard_service_commands_available(&env, &flox.system)?;

        let socket = env.socket();

        let processes = ProcessStates::read(socket)?;
        Self::stop_processes(
            &processes,
            &env.manifest.as_latest_schema().services,
            &flox.system,
            &self.names,
            |name| stop_services(socket, &[name]),
        )
    }

    fn stop_processes(
        processes: &ProcessStates,
        manifest_services: &Services,
        system: impl Into<System>,
        names: &[String],
        mut stop_service: impl FnMut(&str) -> Result<(), ServiceError>,
    ) -> Result<()> {
        let named_processes = super::processes_by_name_or_default_to_all(
            processes,
            manifest_services,
            system,
            names,
        )?;

        let mut failed_count = 0;
        for process in named_processes {
            if process.is_terminating() {
                message::warning(format!(
                    "Service '{}' is already terminating.",
                    process.name
                ));
                continue;
            }

            if !process.is_running {
                message::warning(format!("Service '{}' is not running", process.name));
                continue;
            }

            if let Err(err) = stop_service(&process.name) {
                message::error(format!(
                    "Failed to stop service '{}': {}",
                    process.name, err
                ));
                failed_count += 1;
                continue;
            }

            message::updated(format!("Service '{}' stopped", process.name));
        }

        if failed_count > 0 {
            bail!("Failed to stop {failed_count} services.");
        }

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use flox_rust_sdk::providers::services::process_compose::test_helpers::generate_process_state;
    use flox_rust_sdk::utils::logging::test_helpers::test_subscriber_message_only;
    use indoc::indoc;
    use pretty_assertions::assert_eq;

    use super::*;

    #[test]
    fn stop_processes_returns_error_count_and_continues_after_failure() {
        let processes = [
            generate_process_state("one", "Running", 101, true),
            generate_process_state("two", "Running", 102, true),
            generate_process_state("three", "Running", 103, true),
        ]
        .into();
        let (subscriber, writer) = test_subscriber_message_only();
        let mut attempted = Vec::new();

        let result = tracing::subscriber::with_default(subscriber, || {
            Stop::stop_processes(&processes, &Services::default(), "system", &[], |name| {
                attempted.push(name.to_string());
                if name == "two" {
                    Ok(())
                } else {
                    Err(ServiceError::Passthrough(format!("boom-{name}")))
                }
            })
        });

        assert_eq!(attempted, vec!["one", "two", "three"]);
        assert_eq!(
            result.unwrap_err().to_string(),
            "Failed to stop 2 services."
        );
        assert_eq!(writer.to_string(), indoc! {"
            ✘ ERROR: Failed to stop service 'one': boom-one
            ✔ Service 'two' stopped
            ✘ ERROR: Failed to stop service 'three': boom-three
        "});
    }

    #[test]
    fn stop_processes_ignores_already_stopped_services_in_failure_count() {
        let processes = [
            generate_process_state("terminating", "Terminating", 100, true),
            generate_process_state("stopped", "Completed", 101, false),
            generate_process_state("running", "Running", 102, true),
        ]
        .into();
        let (subscriber, writer) = test_subscriber_message_only();
        let mut attempted = Vec::new();

        let result = tracing::subscriber::with_default(subscriber, || {
            Stop::stop_processes(&processes, &Services::default(), "system", &[], |name| {
                attempted.push(name.to_string());
                Ok(())
            })
        });

        assert!(result.is_ok(), "{result:?}");
        assert_eq!(attempted, vec!["running"]);
        assert_eq!(writer.to_string(), indoc! {"
            ! Service 'terminating' is already terminating.
            ! Service 'stopped' is not running
            ✔ Service 'running' stopped
        "});
    }
}
