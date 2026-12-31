use std::cmp::max;
use std::fmt::{self, Display};
use std::io::{self, Write};

use anyhow::{Result, anyhow};
use bpaf::Bpaf;
use flox_events::{CliEnvironmentPayload, EventKind, EventsHub};
use flox_manifest::interfaces::AsLatestSchema;
use flox_manifest::parsed::Inner;
use flox_rust_sdk::flox::Flox;
use flox_rust_sdk::providers::services::process_compose::{
    LoggedError,
    ProcessState,
    ProcessStates,
    ServiceError,
};
use itertools::Itertools;
use serde::Serialize;
use tracing::{debug, instrument};

use crate::commands::services::{ServicesEnvironment, guard_service_commands_available};
use crate::commands::{EnvironmentSelect, environment_select};
use crate::environment_subcommand_metric;
use crate::utils::events::env_detail_from_concrete;
use crate::utils::table::{table_string, table_writer};

#[derive(Bpaf, Debug, Clone)]
pub struct Status {
    #[bpaf(external(environment_select), fallback(Default::default()))]
    environment: EnvironmentSelect,

    /// Display output as JSON
    #[bpaf(long)]
    json: bool,

    /// Names of the services to query
    #[bpaf(positional("name"))]
    names: Vec<String>,
}

impl Status {
    #[instrument(name = "status", skip_all)]
    pub async fn handle(self, mut flox: Flox) -> Result<()> {
        let env =
            ServicesEnvironment::from_environment_selection(&mut flox, &self.environment).await?;
        environment_subcommand_metric!("services::status", env.environment);
        if let Err(err) = EventsHub::global().record_event(EventKind::CliEnvironmentServicesStatus(
            CliEnvironmentPayload::new(env_detail_from_concrete(&flox, &env.environment)),
        )) {
            debug!(error = %err, "Failed to record v2 event");
        }
        guard_service_commands_available(&env, &flox.system)?;

        let processes = ProcessStates::read(env.socket());
        let manifest_services = &env.manifest.as_latest_schema().services;

        let process_states_display = match processes {
            // When services haven't been started, there's no socket yet. Rather than
            // print an error for `flox services status` we should display the process
            // statuses as not yet started.
            Err(ServiceError::LoggedError(LoggedError::ServiceManagerNotRunning)) => {
                let mut states = vec![];
                let service_names = if self.names.is_empty() {
                    manifest_services
                        .inner()
                        .keys()
                        .cloned()
                        .collect::<Vec<_>>()
                } else {
                    self.names.clone()
                };
                for service in service_names.into_iter() {
                    let state = ProcessStateDisplay {
                        name: service,
                        status: "Stopped".to_string(),
                        pid: None,
                        exit_code: None,
                        is_running: false,
                    };
                    states.push(state);
                }
                Ok(ProcessStatesDisplay(states))
            },
            // Successful retrieval of process statuses get passed through.
            Ok(processes) => {
                let named_processes = super::processes_by_name_or_default_to_all(
                    &processes,
                    manifest_services,
                    &flox.system,
                    &self.names,
                )?;

                Ok(named_processes
                    .into_iter()
                    .cloned()
                    .collect::<ProcessStatesDisplay>())
            },
            // All other errors will be returned and handled.
            // The unwrapping and re-wrapping here is just to make the types
            // work out for the Ok(_) variant, which doesn't exist at this point.
            Err(err) => Err(anyhow!(err)),
        }?;

        write_status_output(&process_states_display, self.json, io::stdout().lock())?;

        Ok(())
    }
}

/// Write formatted service status output to `writer`, propagating I/O errors
/// instead of panicking like `println!` on stdout failures (e.g. `EIO`).
fn write_status_output(
    process_states_display: &ProcessStatesDisplay,
    json: bool,
    mut writer: impl Write,
) -> Result<()> {
    if json {
        let json_array = serde_json::to_string_pretty(process_states_display)?;
        writeln!(writer, "{json_array}")?;
    } else {
        writeln!(writer, "{process_states_display}")?;
    }
    writer.flush()?;
    Ok(())
}

/// Simplified version of ProcessState for display in the CLI.
#[derive(Clone, Debug, Serialize)]
struct ProcessStateDisplay {
    name: String,
    status: String,
    pid: Option<u64>,
    exit_code: Option<i32>,
    #[serde(skip_serializing)]
    is_running: bool,
}

impl From<ProcessState> for ProcessStateDisplay {
    fn from(proc: ProcessState) -> Self {
        ProcessStateDisplay {
            name: proc.name,
            status: proc.status,
            pid: Some(proc.pid),
            // process-compose uses -1 to indicate
            // that the process was stopped _by process-compose_.
            // for running services, process-compose will set the exit code to 0,
            // so exit code alone cannot be used to determine if the process is running.
            // Neither case was a valid exit code, so we put `None` here.
            exit_code: if proc.is_running || proc.exit_code == -1 {
                None
            } else {
                Some(proc.exit_code)
            },
            is_running: proc.is_running,
        }
    }
}

impl ProcessStateDisplay {
    /// Formats the PID for display to indicate whether it's currently running.
    fn pid_display(&self) -> String {
        if let Some(pid) = self.pid {
            if self.is_running {
                pid.to_string()
            } else {
                format!("[{}]", pid)
            }
        } else {
            String::new()
        }
    }
}

/// Simplified version of ProcessStates for display in the CLI.
#[derive(Clone, Debug, Serialize)]
struct ProcessStatesDisplay(Vec<ProcessStateDisplay>);

impl From<ProcessStates> for ProcessStatesDisplay {
    fn from(procs: ProcessStates) -> Self {
        ProcessStatesDisplay::from_iter(procs)
    }
}
impl IntoIterator for ProcessStatesDisplay {
    type IntoIter = std::vec::IntoIter<ProcessStateDisplay>;
    type Item = ProcessStateDisplay;

    fn into_iter(self) -> Self::IntoIter {
        self.0.into_iter()
    }
}

impl FromIterator<ProcessState> for ProcessStatesDisplay {
    fn from_iter<T: IntoIterator<Item = ProcessState>>(iter: T) -> Self {
        ProcessStatesDisplay(
            iter.into_iter()
                .sorted_by_key(|proc| proc.name.clone())
                .map(ProcessStateDisplay::from)
                .collect(),
        )
    }
}

/// Formats `ProcessStates` as a table for display in the CLI.
impl Display for ProcessStatesDisplay {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fn display_status(proc: &ProcessStateDisplay) -> String {
            if let Some(exit_code) = proc.exit_code {
                format!("{} ({})", proc.status, exit_code)
            } else {
                proc.status.clone()
            }
        }

        // TabWriter can't right-align a single column.
        let pid_width = max(
            "PID".len(),
            self.0
                .iter()
                .map(|proc| proc.pid_display().len())
                .max()
                .unwrap_or(0),
        );

        let mut tw = table_writer(Vec::new());
        writeln!(tw, "NAME\tSTATUS\t{:>pid_width$}", "PID").map_err(|_| fmt::Error)?;
        for proc in &self.0 {
            writeln!(
                tw,
                "{}\t{}\t{:>pid_width$}",
                proc.name,
                display_status(proc),
                proc.pid_display(),
            )
            .map_err(|_| fmt::Error)?;
        }

        f.write_str(&table_string(tw))
    }
}

#[cfg(test)]
mod tests {
    use flox_rust_sdk::providers::services::process_compose::test_helpers::{
        generate_completed_process_state,
        generate_process_state,
        generate_stopped_process_state,
    };
    use indoc::indoc;
    use pretty_assertions::assert_eq;

    use super::*;

    #[test]
    fn test_processstatesdisplay_name_sorted() {
        let states = ProcessStates::from(vec![
            generate_process_state("bbb", "Running", 123, true),
            generate_process_state("zzz", "Running", 123, true),
            generate_process_state("aaa", "Running", 123, true),
            generate_process_state("ccc", "Running", 123, true),
        ]);
        let states_display: ProcessStatesDisplay = states.into();
        assert_eq!(format!("{states_display}"), indoc! {"
            NAME  STATUS   PID
            aaa   Running  123
            bbb   Running  123
            ccc   Running  123
            zzz   Running  123
        "});
    }

    #[test]
    fn test_processstatesdisplay_name_padded() {
        let states = ProcessStates::from(vec![
            generate_process_state("short", "Running", 123, true),
            generate_process_state("longlonglonglonglong", "Running", 123, true),
        ]);
        let states_display: ProcessStatesDisplay = states.into();
        assert_eq!(format!("{states_display}"), indoc! {"
            NAME                  STATUS   PID
            longlonglonglonglong  Running  123
            short                 Running  123
        "});
    }

    #[test]
    fn test_processstatesdisplay_status_variants() {
        let states = ProcessStates::from(vec![
            generate_process_state("aaa", "Running", 123, true),
            generate_stopped_process_state("bbb", 456),
            generate_completed_process_state("ccc", 789, 0),
        ]);
        let states_display: ProcessStatesDisplay = states.into();
        assert_eq!(format!("{states_display}"), indoc! {"
            NAME  STATUS           PID
            aaa   Running          123
            bbb   Stopped        [456]
            ccc   Completed (0)  [789]
        "});
    }

    #[test]
    fn test_processstatesdisplay_pid_aligned() {
        let states = ProcessStates::from(vec![
            generate_process_state("aaa", "Running", 1, true),
            generate_process_state("bbb", "Running", 12, true),
            generate_process_state("ccc", "Running", 123, true),
            generate_process_state("ddd", "Running", 1234, true),
            generate_process_state("eee", "Running", 12345, true),
        ]);
        let states_display: ProcessStatesDisplay = states.into();
        assert_eq!(format!("{states_display}"), indoc! {"
            NAME  STATUS     PID
            aaa   Running      1
            bbb   Running     12
            ccc   Running    123
            ddd   Running   1234
            eee   Running  12345
        "});
    }

    #[test]
    fn processstatesdisplay_pid_column_fits_widest_pid() {
        let states = ProcessStates::from(vec![
            generate_process_state("aaa", "Running", 123, true),
            generate_stopped_process_state("bbb", 4194304),
        ]);
        let states_display: ProcessStatesDisplay = states.into();
        assert_eq!(format!("{states_display}"), indoc! {"
            NAME  STATUS         PID
            aaa   Running        123
            bbb   Stopped  [4194304]
        "});
    }

    #[test]
    fn processstatesdisplay_status_narrower_than_header() {
        let states = ProcessStates::from(vec![generate_process_state("aaa", "Error", 123, true)]);
        let states_display: ProcessStatesDisplay = states.into();
        assert_eq!(format!("{states_display}"), indoc! {"
            NAME  STATUS  PID
            aaa   Error   123
        "});
    }

    #[test]
    fn test_processstatesdisplay_json_array() {
        let states = ProcessStates::from(vec![
            generate_process_state("aaa", "Running", 123, true),
            generate_stopped_process_state("bbb", 456),
            generate_completed_process_state("ccc", 789, 0),
        ]);
        let states_display: ProcessStatesDisplay = states.into();
        let json_array = serde_json::to_string_pretty(&states_display).unwrap();
        assert_eq!(json_array, indoc! {r#"[
              {
                "name": "aaa",
                "status": "Running",
                "pid": 123,
                "exit_code": null
              },
              {
                "name": "bbb",
                "status": "Stopped",
                "pid": 456,
                "exit_code": null
              },
              {
                "name": "ccc",
                "status": "Completed",
                "pid": 789,
                "exit_code": 0
              }
            ]"#});
    }

    #[test]
    fn write_status_output_writes_table_and_json() {
        let states = ProcessStates::from(vec![generate_process_state("aaa", "Running", 123, true)]);
        let display: ProcessStatesDisplay = states.into();

        let mut text_out = Vec::new();
        write_status_output(&display, false, &mut text_out).unwrap();
        assert_eq!(String::from_utf8(text_out).unwrap(), indoc! {"
            NAME  STATUS   PID
            aaa   Running  123

        "});

        let mut json_out = Vec::new();
        write_status_output(&display, true, &mut json_out).unwrap();
        assert_eq!(
            String::from_utf8(json_out).unwrap(),
            indoc! {r#"[
              {
                "name": "aaa",
                "status": "Running",
                "pid": 123,
                "exit_code": null
              }
            ]
            "#}
        );
    }

    #[test]
    fn write_status_output_propagates_io_errors_without_panicking() {
        struct EioWriter {
            fail_on_write: bool,
            fail_on_flush: bool,
        }

        impl Write for EioWriter {
            fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
                if self.fail_on_write {
                    return Err(io::Error::from_raw_os_error(nix::libc::EIO));
                }
                Ok(buf.len())
            }

            fn flush(&mut self) -> io::Result<()> {
                if self.fail_on_flush {
                    return Err(io::Error::from_raw_os_error(nix::libc::EIO));
                }
                Ok(())
            }
        }

        let states = ProcessStates::from(vec![generate_process_state("aaa", "Running", 123, true)]);
        let display: ProcessStatesDisplay = states.into();

        for json in [false, true] {
            let err = write_status_output(&display, json, EioWriter {
                fail_on_write: true,
                fail_on_flush: false,
            })
            .unwrap_err();
            assert_eq!(
                err.downcast_ref::<io::Error>().unwrap().raw_os_error(),
                Some(nix::libc::EIO)
            );

            let err = write_status_output(&display, json, EioWriter {
                fail_on_write: false,
                fail_on_flush: true,
            })
            .unwrap_err();
            assert_eq!(
                err.downcast_ref::<io::Error>().unwrap().raw_os_error(),
                Some(nix::libc::EIO)
            );
        }

        let (read_end, write_end) = nix::unistd::pipe().unwrap();
        drop(read_end);
        let mut closed_pipe = std::fs::File::from(write_end);
        let err = write_status_output(&display, false, &mut closed_pipe).unwrap_err();
        assert_eq!(
            err.downcast_ref::<io::Error>().unwrap().kind(),
            io::ErrorKind::BrokenPipe
        );
    }
}
