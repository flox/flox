use anyhow::{Result, bail};
use bpaf::Bpaf;
use flox_events::{CliEnvironmentPayload, EventKind, EventsHub};
use flox_manifest::interfaces::AsLatestSchema;
use flox_rust_sdk::flox::Flox;
use flox_rust_sdk::providers::services::process_compose::{ProcessStates, stop_services};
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
        let named_processes = super::processes_by_name_or_default_to_all(
            &processes,
            &env.manifest.as_latest_schema().services,
            &flox.system,
            &self.names,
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

            if let Err(err) = stop_services(socket, &[&process.name]) {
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
