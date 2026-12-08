use std::fs::read_to_string;
use std::num::ParseIntError;
use std::process::Command;

use sysinfo::{Pid, ProcessesToUpdate, System};
use tracing::{debug, trace, warn};

#[derive(Debug, thiserror::Error)]
pub enum ProcStatusError {
    #[error("failed to list processes")]
    RunCommand(std::io::Error),
    #[error("failed to list processes")]
    PsFailed,
    #[error("failed to list processes")]
    ParsePid(ParseIntError),
    #[error("failed to list processes")]
    ParsePsOutput,
}

/// The state that a process is in.
#[derive(Debug, Copy, Clone, PartialEq, Eq)]
pub enum ProcStatus {
    /// The process is running (or runnable, which includes "idle").
    Running,
    /// The process has exited, but has not been cleaned up by the parent.
    Zombie,
    /// Process is dead and will transition to a zombie or disappear.
    /// Technically we shouldn't see this, but just in case:
    /// https://unix.stackexchange.com/a/653370
    AboutToBeZombie,
    /// The process has terminated and been cleaned up. This is also the fallback
    /// for when there is an error reading the process status.
    Dead,
}

/// Reads the state of a process on macOS using `/bin/ps`, which can report
/// whether a process is a zombie. This is a stopgap until we someday use
/// `libproc`. Any failure is interpreted as an indication that the process
/// is no longer running.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn read_pid_status_macos(pid: i32) -> ProcStatus {
    let stdout = match Command::new("/bin/ps")
        .args(["-o", "state=", "-p"])
        .arg(format!("{pid}"))
        .output()
    {
        Ok(output) => output.stdout,
        Err(err) => {
            warn!(
                %err,
                pid,
                "failed while calling /bin/ps, treating as not running"
            );
            return ProcStatus::Dead;
        },
    };
    if let Some(state) = stdout.first() {
        match state {
            // '?' means "unknown" from `ps` included with macOS. Note that
            // this is *not the same* as `procps` on Linux or from Nixpkgs.
            b'Z' | b'?' => ProcStatus::Zombie,
            _ => ProcStatus::Running,
        }
    } else {
        debug!(pid, "no output from /bin/ps, treating as not running");
        ProcStatus::Dead
    }
}

/// Tries to read the state of a process on Linux via `/proc`. Any failure
/// is interpreted as an indication that the process is no longer running.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn read_pid_status_linux(pid: i32) -> ProcStatus {
    let path = format!("/proc/{pid}/stat");
    let stat = match read_to_string(path) {
        Ok(stat) => stat,
        Err(err) => {
            trace!(
                %err,
                pid,
                "failed to parse /proc/<pid>/stat, treating as not running"
            );
            return ProcStatus::Dead;
        },
    };
    if let Some(status) = parse_pid_status_linux(&stat) {
        status
    } else {
        warn!(
            pid,
            "failed to parse /proc/<pid>/stat, treating as not running"
        );
        ProcStatus::Dead
    }
}

fn parse_pid_status_linux(stat: &str) -> Option<ProcStatus> {
    // comm is parenthesized but may itself contain spaces and parentheses.
    // The remaining fields cannot contain ')', so its last occurrence ends comm.
    let (_, fields) = stat.rsplit_once(')')?;
    let state = fields.split_whitespace().next()?;
    match state.as_bytes() {
        b"X" | b"x" => Some(ProcStatus::AboutToBeZombie),
        b"Z" => Some(ProcStatus::Zombie),
        [_] => Some(ProcStatus::Running),
        _ => None,
    }
}

/// Returns the status of the provided PID.
pub fn read_pid_status(pid: i32) -> ProcStatus {
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    panic!("unsupported operating system");

    #[cfg(target_os = "linux")]
    let status = read_pid_status_linux(pid);

    #[cfg(target_os = "macos")]
    let status = read_pid_status_macos(pid);

    status
}

/// Returns whether the process is considered running.
pub fn pid_is_running(pid: i32) -> bool {
    read_pid_status(pid) == ProcStatus::Running
}

/// Check if the current process is a descendant of the given PID.
///
/// Walks up the process tree from the current process to see if `ancestor_pid`
/// is in the parent chain.
pub fn is_descendant_of(ancestor_pid: i32) -> bool {
    let ancestor = Pid::from_u32(ancestor_pid as u32);
    let mut system = System::new();
    let mut check_pid = Pid::from_u32(std::process::id());

    // Safety limit - process trees shouldn't be deeper than this.
    for _ in 0..256 {
        // Don't refresh all to avoid unnecessary overhead.
        system.refresh_processes(ProcessesToUpdate::Some(&[check_pid]), false);
        let Some(process) = system.process(check_pid) else {
            return false;
        };
        let Some(parent_pid) = process.parent() else {
            return false;
        };

        if parent_pid == ancestor {
            return true;
        }
        if parent_pid.as_u32() <= 1 {
            return false; // Reached init/kernel
        }
        check_pid = parent_pid;
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn linux_status_ignores_process_name_contents() {
        for (stat, expected) in [
            ("199482 (npm exec ng tes) Z 2765 0", ProcStatus::Zombie),
            ("123 (worker Z) R 1 0", ProcStatus::Running),
            ("123 (worker ) task) Z 1 0", ProcStatus::Zombie),
            ("123 (worker (job)) X 1 0", ProcStatus::AboutToBeZombie),
            ("123 (worker (task) x 1 0", ProcStatus::AboutToBeZombie),
            ("123 (worker\njob) S 1 0", ProcStatus::Running),
        ] {
            assert_eq!(parse_pid_status_linux(stat), Some(expected), "{stat:?}");
        }
    }

    #[test]
    fn linux_status_rejects_missing_or_malformed_state() {
        for stat in ["123 (sleep", "123 (sleep)", "123 (sleep) ZZ 1"] {
            assert_eq!(parse_pid_status_linux(stat), None, "{stat:?}");
        }
    }
}
