use std::io::{self, Write};

use anyhow::{Result, bail};
use bpaf::Bpaf;
use flox_events::{CliEnvironmentPayload, EventKind, EventsHub};
use flox_manifest::interfaces::AsLatestSchema;
use flox_rust_sdk::flox::Flox;
use flox_rust_sdk::providers::services::process_compose::{
    DEFAULT_TAIL,
    ProcessComposeLogLine,
    ProcessComposeLogStream,
    ProcessComposeLogTail,
    ProcessStates,
};
use tracing::{debug, instrument};

use crate::commands::services::{ServicesEnvironment, guard_service_commands_available};
use crate::commands::{EnvironmentSelect, Interrupted, environment_select};
use crate::environment_subcommand_metric;
use crate::utils::events::env_detail_from_concrete;

#[derive(Bpaf, Debug, Clone)]
pub struct Logs {
    #[bpaf(external(environment_select), fallback(Default::default()))]
    environment: EnvironmentSelect,

    /// Follow log output
    #[bpaf(short('f'), long)]
    follow: bool,

    /// Number of lines to show from the end of the logs
    #[bpaf(short('n'), long, argument("num"), fallback(DEFAULT_TAIL))]
    tail: usize,

    /// Which services' logs to view
    #[bpaf(positional("name"))]
    names: Vec<String>,
}

impl Logs {
    #[instrument(name = "logs", skip_all)]
    pub async fn handle(self, mut flox: Flox) -> Result<()> {
        let env =
            ServicesEnvironment::from_environment_selection(&mut flox, &self.environment).await?;
        environment_subcommand_metric!("services::logs", env.environment);
        if let Err(err) = EventsHub::global().record_event(EventKind::CliEnvironmentServicesLogs(
            CliEnvironmentPayload::new(env_detail_from_concrete(&flox, &env.environment)),
        )) {
            debug!(error = %err, "Failed to record v2 event");
        }
        guard_service_commands_available(&env, &flox.system)?;

        let socket = env.socket();
        let processes = ProcessStates::read(socket)?;
        let manifest_services = &env.manifest.as_latest_schema().services;

        if self.follow {
            let named_processes = super::processes_by_name_or_default_to_all(
                &processes,
                manifest_services,
                &flox.system,
                &self.names,
            )?;
            let names = named_processes.iter().map(|state| &state.name);
            let log_stream = ProcessComposeLogStream::new(socket, names.clone(), self.tail)?;

            let max_name_length = names.map(|name| name.len()).max().unwrap_or(0);
            follow_logs_with_shutdown(
                log_stream,
                max_name_length,
                async {
                    if let Err(err) = tokio::signal::ctrl_c().await {
                        debug!(error = %err, "failed to listen for Ctrl-C");
                        std::future::pending::<()>().await;
                    }
                },
                || io::stdout().lock(),
            )
            .await?;
            return Ok(());
        }

        let [name] = self.names.as_slice() else {
            bail!("A single service name is required when the --follow flag is not specified");
        };

        // Ensure the service exists
        // Avoids attaching to a log of a nonexistent service, in which case `process-compose`
        // will block indefinitely.
        if processes.process(name).is_none() {
            return Err(super::service_does_not_exist_error(name).into());
        }

        let tail = ProcessComposeLogTail::new(socket, name, self.tail)?;
        write_tail_logs(tail, io::stdout().lock())?;

        Ok(())
    }
}

/// Follow log lines asynchronously until the stream ends or `shutdown` resolves.
///
/// Acquires the writer per line rather than across `.await` points, and drops
/// `log_stream` immediately on shutdown so child log readers are killed and reaped.
async fn follow_logs_with_shutdown<W: Write>(
    mut log_stream: ProcessComposeLogStream,
    max_name_length: usize,
    shutdown: impl Future<Output = ()>,
    mut make_writer: impl FnMut() -> W,
) -> Result<()> {
    tokio::pin!(shutdown);
    loop {
        tokio::select! {
            biased;
            _ = &mut shutdown => {
                debug!("interrupted while following service logs, stopping readers");
                drop(log_stream);
                return Err(Interrupted.into());
            }
            maybe_log = log_stream.next_line() => {
                let Some(log) = maybe_log else {
                    return Ok(());
                };
                let ProcessComposeLogLine { process, message } = log?;
                let mut writer = make_writer();
                writeln!(writer, "{process:<max_name_length$}: {message}")?;
                writer.flush()?;
            }
        }
    }
}

/// Write tailed log lines for a single service without a service name prefix,
/// propagating stdout I/O errors instead of panicking like `println!`.
fn write_tail_logs(
    tail: impl IntoIterator<Item = ProcessComposeLogLine>,
    mut writer: impl Write,
) -> Result<()> {
    for log in tail {
        writeln!(writer, "{}", log.message)?;
    }
    writer.flush()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::process::Command;
    use std::sync::{Arc, Mutex};
    use std::time::{Duration, Instant};

    use flox_rust_sdk::providers::services::process_compose::{LoggedError, ServiceError};
    use flox_rust_sdk::providers::services::process_compose::test_helpers::{
        log_stream_from_commands,
        silent_follow_command,
    };
    use indoc::indoc;
    use pretty_assertions::assert_eq;
    use tokio::sync::{Notify, oneshot};

    use super::*;

    struct SharedBufferWriter {
        buf: Arc<Mutex<Vec<u8>>>,
        notify_on_write: Arc<Notify>,
    }

    impl Write for SharedBufferWriter {
        fn write(&mut self, data: &[u8]) -> io::Result<usize> {
            self.buf.lock().unwrap().extend_from_slice(data);
            Ok(data.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            self.notify_on_write.notify_one();
            Ok(())
        }
    }

    struct FailingWriter {
        fail_on_write: bool,
        fail_on_flush: bool,
    }

    impl FailingWriter {
        fn fail_write() -> Self {
            Self {
                fail_on_write: true,
                fail_on_flush: false,
            }
        }

        fn fail_flush() -> Self {
            Self {
                fail_on_write: false,
                fail_on_flush: true,
            }
        }
    }

    impl Write for FailingWriter {
        fn write(&mut self, data: &[u8]) -> io::Result<usize> {
            if self.fail_on_write {
                return Err(io::Error::from_raw_os_error(nix::libc::EIO));
            }
            Ok(data.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            if self.fail_on_flush {
                return Err(io::Error::from_raw_os_error(nix::libc::EIO));
            }
            Ok(())
        }
    }

    fn log_line(process: &str, message: &str) -> ProcessComposeLogLine {
        ProcessComposeLogLine {
            process: process.to_string(),
            message: message.to_string(),
        }
    }

    fn process_exists(pid: u32) -> bool {
        !matches!(
            nix::sys::signal::kill(nix::unistd::Pid::from_raw(pid as i32), None),
            Err(nix::errno::Errno::ESRCH)
        )
    }

    #[tokio::test(flavor = "current_thread")]
    async fn follow_logs_with_shutdown_cancels_immediately_and_kills_child() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let (stream, pids) =
                    log_stream_from_commands([("svc".to_string(), silent_follow_command("hello"))])
                        .unwrap();

                let buf = Arc::new(Mutex::new(Vec::new()));
                let notified = Arc::new(Notify::new());
                let (shutdown_tx, shutdown_rx) = oneshot::channel::<()>();

                let writer_buf = Arc::clone(&buf);
                let writer_notify = Arc::clone(&notified);
                let follow_task = tokio::task::spawn_local(follow_logs_with_shutdown(
                    stream,
                    3,
                    async move {
                        let _ = shutdown_rx.await;
                    },
                    move || SharedBufferWriter {
                        buf: Arc::clone(&writer_buf),
                        notify_on_write: Arc::clone(&writer_notify),
                    },
                ));

                notified.notified().await;
                assert_eq!(
                    String::from_utf8(buf.lock().unwrap().clone()).unwrap(),
                    "svc: hello\n"
                );

                let started = Instant::now();
                let _ = shutdown_tx.send(());
                let err = follow_task.await.unwrap().unwrap_err();
                assert!(
                    err.is::<Interrupted>(),
                    "expected Interrupted, got: {err:#}"
                );
                assert!(started.elapsed() < Duration::from_secs(2));
                for pid in pids {
                    assert!(
                        !process_exists(pid),
                        "child PID {pid} should be killed and reaped on cancellation"
                    );
                }
            })
            .await;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn follow_logs_with_shutdown_streams_padded_lines_until_eof() {
        let mut cmd = Command::new("/bin/sh");
        cmd.args(["-c", "printf 'line1\\nline2\\n'"]);
        let (stream, _pids) = log_stream_from_commands([("web".to_string(), cmd)]).unwrap();

        let buf = Arc::new(Mutex::new(Vec::new()));
        let writer_buf = Arc::clone(&buf);
        let notified = Arc::new(Notify::new());

        follow_logs_with_shutdown(
            stream,
            "worker".len(),
            std::future::pending::<()>(),
            move || SharedBufferWriter {
                buf: Arc::clone(&writer_buf),
                notify_on_write: Arc::clone(&notified),
            },
        )
        .await
        .unwrap();

        assert_eq!(
            String::from_utf8(buf.lock().unwrap().clone()).unwrap(),
            indoc! {"
                web   : line1
                web   : line2
            "}
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn follow_logs_with_shutdown_propagates_stream_error() {
        let mut cmd = Command::new("/bin/sh");
        cmd.args([
            "-c",
            "printf '%s\\n' 'FTL fail error=\"connect: connection refused\"' >&2; exit 1",
        ]);
        let (stream, _pids) = log_stream_from_commands([("web".to_string(), cmd)]).unwrap();

        let buf = Arc::new(Mutex::new(Vec::new()));
        let writer_buf = Arc::clone(&buf);
        let notified = Arc::new(Notify::new());
        let err = follow_logs_with_shutdown(stream, 3, std::future::pending::<()>(), move || {
            SharedBufferWriter {
                buf: Arc::clone(&writer_buf),
                notify_on_write: Arc::clone(&notified),
            }
        })
        .await
        .unwrap_err();

        assert!(matches!(
            err.downcast_ref::<ServiceError>(),
            Some(ServiceError::LoggedError(
                LoggedError::ServiceManagerNotRunning
            ))
        ));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn follow_logs_with_shutdown_propagates_io_errors_and_cleans_up_child() {
        let (stream, pids) =
            log_stream_from_commands([("svc".to_string(), silent_follow_command("hello"))])
                .unwrap();

        let started = Instant::now();
        let err = follow_logs_with_shutdown(stream, 3, std::future::pending::<()>(), || {
            io::LineWriter::new(FailingWriter::fail_write())
        })
        .await
        .unwrap_err();
        assert_eq!(
            err.downcast_ref::<io::Error>().unwrap().raw_os_error(),
            Some(nix::libc::EIO)
        );
        assert!(started.elapsed() < Duration::from_secs(2));
        for pid in pids {
            assert!(
                !process_exists(pid),
                "child PID {pid} should be killed and reaped on writer error"
            );
        }

        let (stream, pids) =
            log_stream_from_commands([("svc".to_string(), silent_follow_command("hello"))])
                .unwrap();
        let err = follow_logs_with_shutdown(
            stream,
            3,
            std::future::pending::<()>(),
            FailingWriter::fail_flush,
        )
        .await
        .unwrap_err();
        assert_eq!(
            err.downcast_ref::<io::Error>().unwrap().raw_os_error(),
            Some(nix::libc::EIO)
        );
        for pid in pids {
            assert!(
                !process_exists(pid),
                "child PID {pid} should be killed and reaped on flush error"
            );
        }

        let (read_end, write_end) = nix::unistd::pipe().unwrap();
        drop(read_end);
        let closed_pipe = std::fs::File::from(write_end);
        let (stream, pids) =
            log_stream_from_commands([("svc".to_string(), silent_follow_command("hello"))])
                .unwrap();
        let err =
            follow_logs_with_shutdown(stream, 3, std::future::pending::<()>(), || &closed_pipe)
                .await
                .unwrap_err();
        assert_eq!(
            err.downcast_ref::<io::Error>().unwrap().kind(),
            io::ErrorKind::BrokenPipe
        );
        for pid in pids {
            assert!(
                !process_exists(pid),
                "child PID {pid} should be killed and reaped on BrokenPipe"
            );
        }
    }

    #[test]
    fn write_tail_logs_writes_messages_without_prefix() {
        let lines = vec![
            log_line("web", "first line"),
            log_line("web", ""),
            log_line("web", "last line"),
        ];
        let mut out = Vec::new();
        write_tail_logs(lines, &mut out).unwrap();

        assert_eq!(String::from_utf8(out).unwrap(), indoc! {"
            first line

            last line
        "});

        let mut empty_out = Vec::new();
        write_tail_logs(Vec::new(), &mut empty_out).unwrap();
        assert_eq!(empty_out, Vec::<u8>::new());
    }

    #[test]
    fn write_tail_logs_propagates_io_errors_without_panicking() {
        let err = write_tail_logs(
            vec![log_line("web", "line 1")],
            io::LineWriter::new(FailingWriter::fail_write()),
        )
        .unwrap_err();
        assert_eq!(
            err.downcast_ref::<io::Error>().unwrap().raw_os_error(),
            Some(nix::libc::EIO)
        );

        let err = write_tail_logs(vec![log_line("web", "line 1")], FailingWriter::fail_flush())
            .unwrap_err();
        assert_eq!(
            err.downcast_ref::<io::Error>().unwrap().raw_os_error(),
            Some(nix::libc::EIO)
        );

        let (read_end, write_end) = nix::unistd::pipe().unwrap();
        drop(read_end);
        let mut closed_pipe = std::fs::File::from(write_end);
        let err = write_tail_logs(vec![log_line("web", "line 1")], &mut closed_pipe).unwrap_err();
        assert_eq!(
            err.downcast_ref::<io::Error>().unwrap().kind(),
            io::ErrorKind::BrokenPipe
        );
    }
}
