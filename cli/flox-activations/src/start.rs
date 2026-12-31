//! Start logic for activations.
//!
//! This module contains the core logic for starting new activations,
//! including spawning the executive process, running hooks, and
//! managing process-compose for services.

use std::fs::{DirBuilder, File};
use std::os::unix::fs::DirBuilderExt;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use flox_core::activate::context::{ActivateCtx, AttachCtx, AttachProjectCtx};
use flox_core::activations::{
    ActivationState,
    StartIdentifier,
    StartOrAttachResult,
    acquire_activations_json_lock,
    read_activations_json,
    state_json_path,
    write_activations_json,
};
use flox_core::process_compose::manager_responds;
use indoc::{formatdoc, indoc};
use nix::sys::signal::{Signal, kill};
use nix::sys::wait::{WaitPidFlag, WaitStatus, waitpid};
use nix::unistd::{Pid, getpid};
use signal_hook::consts::{SIGCHLD, SIGUSR1};
use signal_hook::iterator::Signals;
use tracing::{debug, error, warn};
use uuid::Uuid;

use crate::attach_diff::assemble_activate_command;
use crate::cli::executive::{ExecutiveCtx, shut_down_and_remove_state};
use crate::process_compose::{
    ManagerSocketStatus,
    latest_services_log,
    log_tail,
    log_timestamp_now,
    process_compose_down,
    start_services_via_socket,
    wait_for_manager_to_stop,
    wait_for_socket_ready,
};
use crate::vars::FLOX_ACTIVATIONS_BIN;
use crate::vars_from_env::VarsFromEnvironment;

/// Marker the activate script writes into the start state directory as its
/// last act, so that a hook which exited or exec'd out — taking the rest of
/// the script with it — is distinguishable from one that returned normally.
const ACTIVATE_COMPLETE_MARKER: &str = "complete";

/// How long to wait for a newly spawned `process-compose` to answer.
///
/// Only reached when something is wrong: the wait ends as soon as the socket
/// answers, a few hundred milliseconds on an idle machine.
const DEFAULT_ACTIVATE_TIMEOUT: Duration = Duration::from_secs(2);

/// Start a new activation because we either have a:
/// - different store path
/// - fresh state file, which could be caused by no executive
pub fn start(
    context: &ActivateCtx,
    subsystem_verbosity: u32,
    vars_from_env: &VarsFromEnvironment,
    start_id: StartIdentifier,
    activations: &mut ActivationState,
    activations_json_path: &Path,
    lock: File,
) -> Result<StartOrAttachResult, anyhow::Error> {
    let start_state_dir = start_id.start_state_dir(&context.activation_state_dir)?;
    DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&start_state_dir)?;

    let new_executive = match context.project_ctx.as_ref() {
        // Start a new executive.
        Some(project) if !activations.executive_started() => {
            // Register signal handler BEFORE spawning executive to avoid race condition
            // where SIGUSR1 arrives before handler is registered
            let signals = Signals::new([SIGCHLD, SIGUSR1])?;
            let exec_pid = spawn_executive(
                &context.attach_ctx,
                project,
                &context.activation_state_dir,
                &start_state_dir,
                context.metrics_uuid,
            )?;
            activations.set_executive_pid(exec_pid.as_raw());
            Some((exec_pid, signals))
        },
        // Executive already started
        Some(_) => None,
        // Use own PID as an executive when there's no project, e.g. containerize.
        None => {
            let pid_self = std::process::id() as i32;
            activations.set_executive_pid(pid_self);
            None
        },
    };

    write_activations_json(activations, activations_json_path, lock)?;

    if let Some((exec_pid, signals)) = new_executive {
        wait_for_executive(exec_pid, signals)?;
    }

    // A start whose hook.on-activate failed never reaches ready, so there is
    // no hook.on-deactivate bookend to close: remove the start here rather
    // than leaving it to the executive's sweep. If removal fails, the start
    // is recovered as abandoned once this process exits.
    if let Err(err) = run_activate_script(
        context,
        subsystem_verbosity,
        vars_from_env,
        &start_state_dir,
    ) {
        if let Err(cleanup_err) = discard_failed_start(
            &start_id,
            &context.activation_state_dir,
            activations_json_path,
        ) {
            warn!(%cleanup_err, ?start_id, "failed to remove start after hook.on-activate failed");
        }
        return Err(err);
    }

    // Re-acquire lock to mark ready
    let (activations_opt, lock) = read_activations_json(activations_json_path)?;
    let mut activations = activations_opt.expect("state.json should exist");
    activations.set_ready(&start_id);
    write_activations_json(&activations, activations_json_path, lock)?;

    Ok(StartOrAttachResult::Start { start_id })
}

/// Run the activate script for a new start, which runs hook.on-activate.
///
/// Fails if the script exits nonzero or stops before writing its completion
/// marker.
fn run_activate_script(
    context: &ActivateCtx,
    subsystem_verbosity: u32,
    vars_from_env: &VarsFromEnvironment,
    start_state_dir: &Path,
) -> Result<()> {
    let mut start_command = assemble_activate_command(
        context,
        subsystem_verbosity,
        vars_from_env.clone(),
        start_state_dir,
    );
    debug!("spawning activate script: {:?}", start_command);
    let status = start_command.spawn()?.wait()?;
    if !status.success() {
        // hook.on-activate may have already printed to stderr
        bail!("Running hook.on-activate failed");
    }

    if !start_state_dir.join(ACTIVATE_COMPLETE_MARKER).exists() {
        bail!(indoc! {"
            The hook.on-activate script did not complete normally.

            Review your script for the use of:
            - 'exit' commands, which should be replaced with 'return'
            - 'exec' commands, which should be run in a subshell: '(exec command)'"});
    }

    Ok(())
}

/// Remove a start whose hook.on-activate failed from state.json, along with
/// its state directory.
///
/// The state directory is removed under the lock and before state.json is
/// written, so a failure leaves the start listed for abandoned-start
/// recovery rather than leaking the directory.
fn discard_failed_start(
    start_id: &StartIdentifier,
    activation_state_dir: &Path,
    activations_json_path: &Path,
) -> Result<()> {
    let (activations_opt, lock) = read_activations_json(activations_json_path)?;

    // Nothing to clean up if the activation state was removed from under us.
    let Some(mut activations) = activations_opt else {
        return Ok(());
    };

    start_id.remove_start_state_dir(activation_state_dir)?;
    activations.remove_failed_start(start_id);
    write_activations_json(&activations, activations_json_path, lock)?;
    Ok(())
}

/// Start services with a new process-compose instance.
///
/// Serializes service-manager startup across concurrent activations with a
/// dedicated lockfile separate from `state.json`, so `executive` can update
/// `state.json` without deadlocking. If a manager is already answering for
/// `start_id`'s store path, requested services are started via its socket
/// without restarting the manager.
pub fn start_services_with_new_process_compose(
    activation_state_dir: &Path,
    project: &AttachProjectCtx,
    start_id: &StartIdentifier,
) -> Result<(), anyhow::Error> {
    let _services_lock =
        acquire_activations_json_lock(activation_state_dir.join("services-start"))?;

    let activations_json_path = state_json_path(activation_state_dir);
    let (activations_opt, lock) = read_activations_json(&activations_json_path)?;
    let Some(activations) = activations_opt else {
        // `cleanup_all` (or external removal) may have removed `state.json`
        // while we waited on `services-start`, and locking recreated
        // `activation_state_dir` with only empty lockfiles. Clean up while
        // holding `lock` so we do not leak stale lockfiles or panic.
        shut_down_and_remove_state(
            &project.process_compose_bin,
            &project.flox_services_socket,
            activation_state_dir,
        )
        .context("failed to clean up after removed activation state")?;
        bail!("activation state was removed before services could be started");
    };
    let executive_pid = activations.executive_pid();
    let is_current = activations.process_compose_is_current(Some(&start_id.store_path));
    // Don't hold the state.json lock because the executive needs it when starting `process-compose`
    drop(lock);

    if is_current && manager_responds(&project.flox_services_socket) {
        debug!("process-compose is already running and current, starting services via socket");
        return start_services_via_socket(
            &project.process_compose_bin,
            &project.flox_services_socket,
            &project.services_to_start,
        );
    }

    debug!("starting new process-compose for services");
    signal_new_process_compose(project, executive_pid, is_current)?;
    start_services_via_socket(
        &project.process_compose_bin,
        &project.flox_services_socket,
        &project.services_to_start,
    )?;

    Ok(())
}

/// Stop an older service manager if one is answering and wait for its socket
/// to stop responding before signaling the executive to start a new one.
///
/// Never tears down a manager whose store path already matches
/// `start_id.store_path` (e.g. if it finished binding its socket between
/// checks). Until an older manager stops answering, the executive declines to
/// start another and `wait_for_socket_ready` would mistake it for the new one.
fn ensure_old_manager_stopped(
    process_compose_bin: &Path,
    socket_path: &Path,
    is_current: bool,
    timeout: Duration,
) -> Result<(), anyhow::Error> {
    if is_current || !manager_responds(socket_path) {
        return Ok(());
    }

    debug!("shutting down old process-compose");
    if let Err(err) = process_compose_down(process_compose_bin, socket_path) {
        error!(%err, "failed to stop process-compose");
    }
    if wait_for_manager_to_stop(socket_path, timeout) == ManagerSocketStatus::Responsive {
        bail!(formatdoc! {"
            Failed to restart services: the previous service manager did not stop within {timeout:.1?}.
            It may still be shutting down.
            Check with 'flox services status'."});
    }

    Ok(())
}

/// Start a new process-compose instance by signaling the executive.
fn signal_new_process_compose(
    project: &AttachProjectCtx,
    executive_pid: i32,
    is_current: bool,
) -> Result<(), anyhow::Error> {
    let process_compose_bin = project.process_compose_bin.as_path();
    let socket_path = project.flox_services_socket.as_path();
    let activation_timeout = std::env::var("_FLOX_SERVICES_ACTIVATE_TIMEOUT")
        .ok()
        .and_then(|t| t.parse().ok())
        .map(Duration::from_secs_f64)
        .unwrap_or(DEFAULT_ACTIVATE_TIMEOUT);

    ensure_old_manager_stopped(
        process_compose_bin,
        socket_path,
        is_current,
        activation_timeout,
    )?;

    debug!(
        executive_pid,
        "sending SIGUSR1 to executive to start new process-compose",
    );
    // Taken before signalling, so it is older than the log the executive is
    // about to name and newer than every log already there.
    let signalled_at = log_timestamp_now().ok();
    kill(Pid::from_raw(executive_pid), Signal::SIGUSR1)?;

    if wait_for_socket_ready(socket_path, activation_timeout) == ManagerSocketStatus::Closed {
        bail!(socket_not_ready_message(
            &project.flox_env_log_dir,
            activation_timeout,
            signalled_at.as_deref(),
        ));
    }

    Ok(())
}

/// Explain a service startup that never produced a usable socket.
///
/// The executive spawns `process-compose` and reports neither its outcome nor
/// its log path back here, so the log is the only account of what went wrong.
fn socket_not_ready_message(
    log_dir: &Path,
    waited: Duration,
    signalled_at: Option<&str>,
) -> String {
    let log = latest_services_log(log_dir, signalled_at);
    let tail = log.as_deref().and_then(|path| log_tail(path, 10));

    let Some(tail) = tail else {
        return formatdoc! {"
            Failed to start services: the service manager did not respond within {waited:.1?}.
            It may still be starting.
            Check with 'flox services status'."};
    };

    let indented = tail
        .lines()
        .map(|line| format!("  {line}"))
        .collect::<Vec<_>>()
        .join("\n");

    formatdoc! {"
        Failed to start services: the service manager did not respond within {waited:.1?}.
        Its log ends with:
        {indented}
        The full log is at {log}.",
        log = log.unwrap_or_default().display(),
    }
}

fn spawn_executive(
    attach: &AttachCtx,
    project: &AttachProjectCtx,
    activation_state_dir: &Path,
    start_state_dir: &Path,
    metrics_uuid: Option<Uuid>,
) -> Result<Pid, anyhow::Error> {
    let parent_pid = getpid();

    let executive_ctx = ExecutiveCtx {
        attach_ctx: attach.clone(),
        project_ctx: project.clone(),
        activation_state_dir: activation_state_dir.to_path_buf(),
        parent_pid: parent_pid.as_raw(),
        metrics_uuid,
    };

    let temp_file = tempfile::NamedTempFile::with_prefix_in("executive_ctx_", start_state_dir)?;
    serde_json::to_writer(&temp_file, &executive_ctx)?;
    let executive_ctx_path = temp_file.path().to_path_buf();
    temp_file.keep()?;

    // Spawn executive
    let mut executive = Command::new((*FLOX_ACTIVATIONS_BIN).clone());
    executive.args([
        "executive",
        // This is ony provided for the purpose of humans identifying the
        // process from args.
        "--dot-flox-path",
        &project.dot_flox_path.to_string_lossy(),
        "--executive-ctx",
        &executive_ctx_path.to_string_lossy(),
    ]);
    executive
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());

    // The executive outlives the shell that started it, so it must not keep
    // the descriptors that shell happened to have open. Anything it holds
    // stays open for whoever is on the other end: under bats that is FD 3,
    // which the runner waits on before it finishes, so one executive
    // outliving its test turns a failed test into a run that hangs until CI
    // kills it. It also inherits the activation state lock, which it has no
    // use for and re-acquires for itself when it needs one.
    //
    // ## SAFETY:
    //
    // [pre_exec](std::os::unix::process::CommandExt::pre_exec) is unsafe
    // because it runs in the forked child, in an environment where many of
    // the guarantees provided by the Rust ownership model do not hold. The
    // closure is limited to marking inherited descriptors close-on-exec,
    // which is safer than closing them after exec, where the process may
    // already have opened descriptors of its own.
    unsafe {
        use std::os::unix::process::CommandExt as _;
        executive.pre_exec(|| {
            close_fds::CloseFdsBuilder::new().cloexecfrom(3);
            Ok(())
        });
    }

    debug!(
        "Spawning executive process to start activation: {:?}",
        executive
    );
    let child = executive.spawn()?;
    Ok(Pid::from_raw(child.id() as i32))
}

/// Wait for the executive to signal that it has started by sending SIGUSR1.
/// If the executive dies, then we error.
/// Signals should have been registered for SIGCHLD and SIGUSR1
fn wait_for_executive(child_pid: Pid, mut signals: Signals) -> Result<(), anyhow::Error> {
    debug!(
        "Awaiting SIGUSR1 from child process with PID: {}",
        child_pid
    );

    // I think the executive will always either successfully send SIGUSR1,
    // or it will exit sending SIGCHLD
    // If I'm wrong, this will loop forever
    loop {
        let pending = signals.wait();
        // We want to handle SIGUSR1 rather than SIGCHLD if both
        // are received
        // I'm not 100% confident SIGCHLD couldn't be delivered prior to
        // SIGUSR1 or SIGUSR2,
        // but I haven't seen that since switching to signals.wait() instead
        // of signals.forever()
        // If that does happen, the user would see
        // "Error: Activation process {} terminated unexpectedly"
        // which isn't a huge problem
        let signals = pending.collect::<Vec<_>>();
        // Proceed after receiving SIGUSR1
        if signals.contains(&SIGUSR1) {
            debug!(
                "Received SIGUSR1 (executive started successfully) from child process {}",
                child_pid
            );
            return Ok(());
        } else if signals.contains(&SIGCHLD) {
            // SIGCHLD can come from any child process, not just ours.
            // Use waitpid with WNOHANG to check if OUR child has exited.
            match waitpid(child_pid, Some(WaitPidFlag::WNOHANG)) {
                Ok(WaitStatus::StillAlive) => {
                    // Our child is still alive, SIGCHLD was from a different process
                    debug!(
                        "Received SIGCHLD but child {} is still alive, continuing to wait",
                        child_pid
                    );
                    continue;
                },
                Ok(status) => {
                    // Our child has exited
                    return Err(anyhow!(
                        // TODO: we should print the path to the log file
                        "Executive {} terminated unexpectedly with status: {:?}",
                        child_pid,
                        status
                    ));
                },
                Err(nix::errno::Errno::ECHILD) => {
                    // Child already reaped, this shouldn't happen but handle gracefully
                    return Err(anyhow!(
                        "Executive {} terminated unexpectedly (already reaped)",
                        child_pid
                    ));
                },
                Err(e) => {
                    // Unexpected error from waitpid
                    return Err(anyhow!(
                        "Failed to check status of executive process {}: {}",
                        child_pid,
                        e
                    ));
                },
            }
        } else {
            unreachable!("Received unexpected signal or empty iterator over signals");
        }
    }
}

#[cfg(test)]
mod tests {
    use std::io::{Read, Write};
    use std::os::unix::net::UnixListener;
    use std::path::PathBuf;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::thread::JoinHandle;

    use super::*;

    struct LiveSocketGuard {
        _dir: tempfile::TempDir,
        socket: PathBuf,
        keep_running: Arc<AtomicBool>,
        server: Option<JoinHandle<()>>,
    }

    impl LiveSocketGuard {
        fn start() -> Self {
            let dir = tempfile::Builder::new()
                .prefix("pcsock")
                .tempdir_in("/tmp")
                .unwrap();
            let socket = dir.path().join("s.sock");
            let listener = UnixListener::bind(&socket).unwrap();
            let keep_running = Arc::new(AtomicBool::new(true));
            let server_flag = Arc::clone(&keep_running);
            let server = std::thread::spawn(move || {
                listener.set_nonblocking(true).unwrap();
                while server_flag.load(Ordering::Relaxed) {
                    if let Ok((mut stream, _)) = listener.accept() {
                        let _ = stream.set_nonblocking(false);
                        let mut request = [0u8; 1024];
                        let _ = stream.read(&mut request);
                        let _ = stream.write_all(
                            b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                        );
                    } else {
                        std::thread::sleep(Duration::from_millis(5));
                    }
                }
            });

            Self {
                _dir: dir,
                socket,
                keep_running,
                server: Some(server),
            }
        }
    }

    impl Drop for LiveSocketGuard {
        fn drop(&mut self) {
            self.keep_running.store(false, Ordering::Relaxed);
            if let Some(server) = self.server.take() {
                let _ = server.join();
            }
        }
    }

    fn test_project_ctx(socket: PathBuf, process_compose_bin: PathBuf) -> AttachProjectCtx {
        AttachProjectCtx {
            env_project: PathBuf::from("/tmp/project"),
            dot_flox_path: PathBuf::from("/tmp/dot-flox"),
            flox_env_log_dir: PathBuf::from("/tmp/log"),
            process_compose_bin,
            flox_services_socket: socket,
            services_to_start: vec!["one".to_string()],
        }
    }

    #[test]
    fn start_services_errors_and_cleans_up_when_state_json_missing() {
        let dir = tempfile::tempdir().unwrap();
        let state_dir = dir.path().join("activation-state");
        let project = test_project_ctx(
            dir.path().join("missing.sock"),
            PathBuf::from("/usr/bin/false"),
        );
        let start_id = StartIdentifier::new("/nix/store/aaaa-env");

        let err =
            start_services_with_new_process_compose(&state_dir, &project, &start_id).unwrap_err();
        assert!(
            err.to_string()
                .contains("activation state was removed before services could be started"),
            "unexpected error: {err:#}"
        );
        assert!(
            !state_dir.exists(),
            "recreated activation_state_dir should be cleaned up when state.json is missing"
        );
    }

    #[test]
    fn ensure_old_manager_stopped_skips_shutdown_when_current() {
        let guard = LiveSocketGuard::start();

        ensure_old_manager_stopped(
            Path::new("/usr/bin/false"),
            &guard.socket,
            true,
            Duration::from_millis(200),
        )
        .unwrap();
        assert!(manager_responds(&guard.socket));
    }

    #[test]
    fn ensure_old_manager_stopped_times_out_when_old_manager_stays_up() {
        let guard = LiveSocketGuard::start();

        let err = ensure_old_manager_stopped(
            Path::new("/usr/bin/false"),
            &guard.socket,
            false,
            Duration::from_millis(100),
        )
        .unwrap_err();
        assert!(
            err.to_string()
                .contains("previous service manager did not stop"),
            "unexpected error: {err:#}"
        );
    }

    #[test]
    fn ensure_old_manager_stopped_succeeds_after_old_manager_stops() {
        let dir = tempfile::Builder::new()
            .prefix("pcsock")
            .tempdir_in("/tmp")
            .unwrap();
        let socket = dir.path().join("s.sock");
        let listener = UnixListener::bind(&socket).unwrap();
        // Answers twice: once for the initial `manager_responds` check and once
        // for the first `wait_for_manager_to_stop` poll before stopping.
        let server = std::thread::spawn(move || {
            for _ in 0..2 {
                if let Ok((mut stream, _)) = listener.accept() {
                    let mut request = [0u8; 1024];
                    let _ = stream.read(&mut request);
                    let _ = stream.write_all(
                        b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                    );
                }
            }
        });

        ensure_old_manager_stopped(
            Path::new("/usr/bin/false"),
            &socket,
            false,
            Duration::from_secs(2),
        )
        .unwrap();
        server.join().unwrap();
    }
}
