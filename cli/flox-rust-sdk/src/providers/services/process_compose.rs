//! Service management for Flox.
//!
//! We use `process-compose` as a backend to manage services.
//!
//! Note that `process-compose` terminates when all services are stopped. To prevent this, we inject
//! a dummy service (`flox_never_exit`) that sleeps indefinitely.

use std::collections::BTreeMap;
use std::env;
use std::io::{BufRead, BufReader, Read};
use std::num::NonZeroU32;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, LazyLock, Mutex};

use flox_core::process_compose::{PROCESS_NEVER_EXIT_NAME, manager_responds};
use flox_core::traceable_path;
use flox_manifest::interfaces::AsLatestSchema;
use flox_manifest::lockfile::Lockfile;
use flox_manifest::parsed::Inner;
use flox_manifest::parsed::latest::{ServiceShutdown, Services};
#[cfg(test)]
use flox_test_utils::proptest::alphanum_string;
#[cfg(test)]
use proptest::prelude::*;
use regex::Regex;
use serde::ser::SerializeStruct;
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use tempfile::NamedTempFile;
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};
use tracing::debug;

use crate::flox::Flox;
use crate::utils::CommandExt;
/// The path to the nix provided `sleep` binary.
///
/// This is used to prevent `process-compose` from exiting when all services are stopped,
/// by running a dummy service that sleeps indefinitely.
/// Not all systems have a `sleep` command that supports `sleep infinity`,
/// so we use a nix provided `sleep` binary instead.
static SLEEP_BIN: LazyLock<String> =
    LazyLock::new(|| env::var("SLEEP_BIN").unwrap_or(env!("SLEEP_BIN").to_string()));

pub const SERVICE_CONFIG_FILENAME: &str = "service-config.yaml";
pub static PROCESS_COMPOSE_BIN: LazyLock<String> = LazyLock::new(|| {
    env::var("PROCESS_COMPOSE_BIN").unwrap_or(env!("PROCESS_COMPOSE_BIN").to_string())
});
pub const DEFAULT_TAIL: usize = 15;

#[derive(Debug, thiserror::Error, strum::IntoStaticStr)]
#[strum(serialize_all = "snake_case", prefix = "service.")]
pub enum ServiceError {
    #[error("failed to generate service config")]
    GenerateConfig(#[source] serde_yaml::Error),
    #[error("failed to write service config")]
    WriteConfig(#[source] std::io::Error),
    #[error("there was a problem calling the service manager")]
    ProcessComposeCmd(#[source] std::io::Error),
    /// This variant is specifically for errors that are logged by process-compose as opposed to
    /// errors that may be encountered calling process-compose or interpreting its output.
    #[error(transparent)]
    LoggedError(#[from] LoggedError),
    #[error("failed to parse service manager output")]
    ParseOutput(#[source] serde_json::Error),
    #[error("failed to read process log line")]
    ReadLogLine(#[source] std::io::Error),
    #[error("failed to create pipe for log output")]
    PipeCreation(#[source] nix::Error),
    #[error("{0}")] // just pass through whatever the message is
    Passthrough(String),
}

impl ServiceError {
    /// Constructs a `ServiceError` from the output of an unsuccessful `process-compose` command.
    pub fn from_process_compose_log(output: impl AsRef<str>) -> Self {
        extract_err_msgs(&output)
            .map(|msgs| LoggedError::from(msgs).into())
            .unwrap_or_else(|| {
                ServiceError::ProcessComposeCmd(std::io::Error::other(output.as_ref().to_string()))
            })
    }
}

/// The deserialized representation of a `process-compose` config file.
#[derive(Debug, Clone, PartialEq)]
#[cfg_attr(test, derive(proptest_derive::Arbitrary))]
pub struct ProcessComposeConfig {
    pub log_level: ProcessComposeLogLevel,
    pub log_configuration: ProcessComposeLoggerConfig,
    pub disable_env_expansion: bool,
    #[cfg_attr(
        test,
        proptest(
            strategy = "proptest::collection::btree_map(alphanum_string(5), any::<ProcessConfig>(), 0..=3)"
        )
    )]
    pub processes: BTreeMap<String, ProcessConfig>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(test, derive(proptest_derive::Arbitrary))]
#[serde(rename_all = "lowercase")]
pub enum ProcessComposeLogLevel {
    Debug,
    Info,
}

impl Default for ProcessComposeConfig {
    fn default() -> Self {
        Self {
            log_level: ProcessComposeLogLevel::Debug,
            log_configuration: ProcessComposeLoggerConfig::default(),
            disable_env_expansion: true,
            processes: BTreeMap::new(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(test, derive(proptest_derive::Arbitrary))]
pub struct ProcessComposeLoggerConfig {
    /// Whether to enable color in the log output. We default this to `true` since it's
    /// redirected to a file.
    pub no_color: bool,
}

impl Default for ProcessComposeLoggerConfig {
    fn default() -> Self {
        Self { no_color: true }
    }
}

/// The config for a single service
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[cfg_attr(test, derive(proptest_derive::Arbitrary))]
pub struct ProcessConfig {
    #[cfg_attr(test, proptest(strategy = "alphanum_string(5)"))]
    pub command: String,
    #[cfg_attr(test, proptest(strategy = "arbitrary_process_config_environment()"))]
    #[serde(default, rename = "environment")]
    #[serde(skip_serializing_if = "Option::is_none")]
    #[serde(serialize_with = "serialize_process_vars")]
    #[serde(deserialize_with = "deserialize_process_vars")]
    pub vars: Option<BTreeMap<String, String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub is_daemon: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub shutdown: Option<ProcessShutdown>,
    #[cfg_attr(test, proptest(strategy = "arbitrary_process_depends_on()"))]
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub depends_on: Option<BTreeMap<String, ProcessDependsOn>>,
}

// process-compose expects environment variables as a list of "key=value" strings
// rather than a map, so we need to manually convert from one to the other.
fn serialize_process_vars<S: Serializer>(
    maybe_vars: &Option<BTreeMap<String, String>>,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    maybe_vars
        .as_ref()
        .map(|vars| {
            let mut joined = vec![];
            for (k, v) in vars.iter() {
                joined.push(format!("{k}={v}"));
            }
            joined
        })
        .serialize(serializer)
}

fn deserialize_process_vars<'de, D>(
    deserializer: D,
) -> Result<Option<BTreeMap<String, String>>, D::Error>
where
    D: Deserializer<'de>,
{
    let maybe_joined = Option::<Vec<String>>::deserialize(deserializer)?;
    Ok(maybe_joined.map(|joined| {
        let mut vars = BTreeMap::new();
        for name_and_value in joined.iter() {
            // We only read in this config in tests, so it's safe to unwrap.
            let (name, value) = name_and_value.split_once('=').unwrap();
            vars.insert(name.to_string(), value.to_string());
        }
        vars
    }))
}

/// How to shut down a service
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[cfg_attr(test, derive(proptest_derive::Arbitrary))]
pub struct ProcessShutdown {
    #[cfg_attr(test, proptest(strategy = "proptest::option::of(alphanum_string(5))"))]
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command: Option<String>,
    /// How long to wait for the service to shut down — whether via a shutdown
    /// command or a signal — before sending SIGKILL. When unset,
    /// process-compose applies its own default of 10 seconds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_seconds: Option<NonZeroU32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub signal: Option<i32>,
}

impl From<ServiceShutdown> for ProcessShutdown {
    fn from(value: ServiceShutdown) -> Self {
        Self {
            command: value.command,
            timeout_seconds: value.timeout_seconds,
            signal: value.signal,
        }
    }
}

/// A `depends_on` edge in a process-compose config: the dependent service waits
/// for `condition` on the depended-on service before it is started.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[cfg_attr(test, derive(proptest_derive::Arbitrary))]
pub struct ProcessDependsOn {
    #[cfg_attr(test, proptest(strategy = "alphanum_string(20)"))]
    pub condition: String,
}

#[cfg(test)]
fn arbitrary_process_config_environment()
-> impl proptest::strategy::Strategy<Value = Option<BTreeMap<String, String>>> {
    use flox_test_utils::proptest::alphanum_string;

    proptest::option::of(proptest::collection::btree_map(
        alphanum_string(4),
        alphanum_string(4),
        0..=3,
    ))
}

#[cfg(test)]
fn arbitrary_process_depends_on()
-> impl proptest::strategy::Strategy<Value = Option<BTreeMap<String, ProcessDependsOn>>> {
    use flox_test_utils::proptest::alphanum_string;

    proptest::option::of(proptest::collection::btree_map(
        alphanum_string(4),
        any::<ProcessDependsOn>(),
        0..=3,
    ))
}

/// Cre
pub fn generate_never_exit_process() -> ProcessConfig {
    ProcessConfig {
        command: format!("{} infinity", &*SLEEP_BIN),
        vars: None,
        is_daemon: None,
        shutdown: None,
        depends_on: None,
    }
}

impl From<Services> for ProcessComposeConfig {
    fn from(services: Services) -> Self {
        let processes = services
            .into_inner()
            .into_iter()
            .map(|(name, service)| {
                let command = service.command;
                let environment = service.vars.map(|vars| vars.inner().clone());
                let depends_on = service.depends_on.map(|deps| {
                    deps.into_iter()
                        .map(|(dep_name, dep)| {
                            (dep_name, ProcessDependsOn {
                                condition: dep.condition.as_process_compose_str().to_string(),
                            })
                        })
                        .collect()
                });
                (name, ProcessConfig {
                    command,
                    vars: environment,
                    is_daemon: service.is_daemon,
                    shutdown: service.shutdown.map(|s| s.into()),
                    depends_on,
                })
            })
            .collect();
        ProcessComposeConfig {
            processes,
            ..Default::default()
        }
    }
}

impl Serialize for ProcessComposeConfig {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        let mut processes = self.processes.clone();
        // Inject an extra process to prevent `process-compose` from exiting when all services are stopped.
        processes.insert(
            PROCESS_NEVER_EXIT_NAME.to_string(),
            generate_never_exit_process(),
        );

        let mut state = serializer.serialize_struct("ProcessComposeConfig", 1)?;
        state.serialize_field("log_level", &self.log_level)?;
        state.serialize_field("log_configuration", &self.log_configuration)?;
        // This prevents variables in the config file from being expanded
        // as a pre-processing step before starting services.
        state.serialize_field("disable_env_expansion", &self.disable_env_expansion)?;
        state.serialize_field("processes", &processes)?;
        state.end()
    }
}

impl<'de> Deserialize<'de> for ProcessComposeConfig {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        #[derive(Deserialize)]
        struct Inner {
            processes: BTreeMap<String, ProcessConfig>,
            log_level: ProcessComposeLogLevel,
            disable_env_expansion: bool,
            log_configuration: ProcessComposeLoggerConfig,
        }

        let mut inner = Inner::deserialize(deserializer)?;
        // Remove our extra process when reading back a config.
        inner.processes.remove(PROCESS_NEVER_EXIT_NAME);

        Ok(ProcessComposeConfig {
            processes: inner.processes,
            log_level: inner.log_level,
            disable_env_expansion: inner.disable_env_expansion,
            log_configuration: inner.log_configuration,
        })
    }
}

// generate the config string
// write it out to the path
pub fn write_process_compose_config(
    config: &ProcessComposeConfig,
    path: impl AsRef<Path>,
) -> Result<(), ServiceError> {
    let contents = serde_yaml::to_string(&config).map_err(ServiceError::GenerateConfig)?;
    std::fs::write(path, contents).map_err(ServiceError::WriteConfig)?;
    Ok(())
}

/// Determines the location to write the service config file
pub fn service_config_write_location(temp_dir: impl AsRef<Path>) -> Result<PathBuf, ServiceError> {
    let file = NamedTempFile::new_in(temp_dir).map_err(ServiceError::WriteConfig)?;
    let (_, path) = file
        .keep()
        .map_err(|e| ServiceError::WriteConfig(e.error))?;

    Ok(path)
}

/// Generate the YAML config file for services if the lockfile contains services.
pub fn maybe_make_service_config_file(
    flox: &Flox,
    lockfile: &Lockfile,
) -> Result<Option<PathBuf>, ServiceError> {
    let manifest = lockfile
        .migrated_manifest()
        .map_err(|err| ServiceError::Passthrough(err.to_string()))?;
    let services = &manifest.as_latest_schema().services;
    let service_config_path = if !services.inner().is_empty() {
        let config_path = service_config_write_location(&flox.temp_dir)?;
        // The lockfile carries the composed manifest, so this is the first
        // point at which a `depends-on` target contributed by an `[include]`d
        // environment resolves. A target that names no service even here is a
        // mistake no system can satisfy.
        services
            .validate_depends_on_targets()
            .map_err(|err| ServiceError::Passthrough(err.to_string()))?;
        let mut services_for_system = services.copy_for_system(&flox.system);
        // Logged rather than surfaced: a service excluded from this system by
        // `systems` is the manifest working as written, and this runs on every
        // build of the environment.
        for dropped in services_for_system.drop_depends_on_for_other_systems() {
            tracing::debug!(
                service = dropped.service,
                depends_on = dropped.target,
                system = flox.system,
                "dropped a 'depends-on' edge to a service that does not run on this system",
            );
        }
        write_process_compose_config(&services_for_system.into(), &config_path)?;
        tracing::debug!(path = traceable_path(&config_path), "wrote service config");
        Some(config_path)
    } else {
        None
    };
    Ok(service_config_path)
}

/// The parsed output of `process-compose process list` for a single process.
#[derive(Deserialize, Debug, Clone, PartialEq)]
pub struct ProcessState {
    pub name: String,
    namespace: String,
    pub status: String,
    system_time: String,
    age: u64,
    is_ready: String,
    restarts: u64,
    pub exit_code: i32,
    pub pid: u64,
    pub is_running: bool,
}

impl ProcessState {
    /// We restart `process-compose` with updated config after all services are stopped.
    /// We treat Disabled, Completed, Skipped, and Error as stopped.
    /// This means Foreground, Pending, Running, Launching, Launched,
    /// Restarting, and Terminating are treated as not stopped.
    /// https://github.com/F1bonacc1/process-compose/blob/8d6a662c71d24608daf93b51ca1d462a0d5725f9/src/types/process.go#L125-L137
    pub fn is_stopped(&self) -> bool {
        ["Disabled", "Completed", "Skipped", "Error"].contains(&self.status.as_str())
    }

    pub fn is_terminating(&self) -> bool {
        self.status == "Terminating"
    }
}

#[derive(Deserialize, Debug, Clone, PartialEq, derive_more::From)]
#[from(forward)]
pub struct ProcessStates(Vec<ProcessState>);

impl ProcessStates {
    /// Query the status of all processes using `process-compose process list`.
    ///
    /// Note that this strips out our `flox_never_exit` process.
    pub fn read(socket: impl AsRef<Path>) -> Result<ProcessStates, ServiceError> {
        // A socket with nothing behind it means no manager, not a manager that
        // failed to answer. Asking `process-compose` would only fork a process
        // to be refused, and callers would see "unresponsive" for an
        // environment whose services simply are not running.
        if !manager_responds(socket.as_ref()) {
            return Err(ServiceError::LoggedError(
                LoggedError::ServiceManagerNotRunning,
            ));
        }

        let mut cmd = base_process_compose_command(socket.as_ref());
        cmd.arg("list").args(["--output", "json"]);

        debug!(cmd = %cmd.display(), "running process-compose process list");

        let output = cmd.output().map_err(ServiceError::ProcessComposeCmd)?;
        if !output.status.success() {
            return Err(ServiceError::from_process_compose_log(
                String::from_utf8_lossy(&output.stderr),
            ));
        }
        let mut processes: ProcessStates =
            serde_json::from_slice(&output.stdout).map_err(ServiceError::ParseOutput)?;
        processes
            .0
            .retain(|state| state.name != PROCESS_NEVER_EXIT_NAME);

        Ok(processes)
    }

    /// Get the state of a single process by name.
    ///
    /// Returns `None` if the process is not found.
    pub fn process(&self, name: &str) -> Option<&ProcessState> {
        self.0.iter().find(|state| state.name == name)
    }

    /// Iterate over references to the contained [ProcessState]s.
    pub fn iter(&self) -> impl Iterator<Item = &ProcessState> {
        self.0.iter()
    }
}

impl IntoIterator for ProcessStates {
    type IntoIter = std::vec::IntoIter<ProcessState>;
    type Item = ProcessState;

    fn into_iter(self) -> Self::IntoIter {
        self.0.into_iter()
    }
}

/// Constructs a base `process-compose process` command to which additional
/// arguments can be appended.
fn base_process_compose_command(socket: impl AsRef<Path>) -> Command {
    let path = Path::new(&*PROCESS_COMPOSE_BIN);
    let mut cmd = Command::new(path);
    flox_core::util::restore_startup_tls_env(&mut cmd);
    cmd.env("PATH", path)
        .env("NO_COLOR", "1") // apparently it doesn't do this automatically even though it's not connected to a tty...
        .arg("--unix-socket")
        .arg(socket.as_ref().to_string_lossy().as_ref())
        .arg("process");

    cmd
}

/// Stop service(s) using `process-compose process stop`.
pub fn stop_services(
    socket: impl AsRef<Path>,
    names: &[impl AsRef<str>],
) -> Result<(), ServiceError> {
    let names = names.iter().map(|name| name.as_ref()).collect::<Vec<_>>();
    tracing::debug!(names = names.join(","), "stopping services");

    let mut cmd = base_process_compose_command(socket);
    cmd.arg("stop").args(&names);

    debug!(cmd = %cmd.display(), services = ?names, "stopping services");

    let output = cmd.output().map_err(ServiceError::ProcessComposeCmd)?;

    if output.status.success() {
        tracing::debug!("services stopped");
        Ok(())
    } else {
        tracing::debug!("stopping services failed");
        let stderr = String::from_utf8_lossy(&output.stderr);
        Err(ServiceError::from_process_compose_log(stderr))
    }
}

/// Start service using `process-compose process start`.
///
/// This will error if the service is already running,
/// so the caller is responsible for skipping starting services that are already
/// running.
pub fn start_service(socket: impl AsRef<Path>, name: impl AsRef<str>) -> Result<(), ServiceError> {
    let name = name.as_ref();
    tracing::debug!(%name, "starting service");

    let mut cmd = base_process_compose_command(socket);
    cmd.arg("start").arg(name);

    debug!(cmd = %cmd.display(), service = name, "starting service");

    let output = cmd.output().map_err(ServiceError::ProcessComposeCmd)?;

    if output.status.success() {
        debug!("service started");
        Ok(())
    } else {
        // Note that process compose treats an already running service as an
        // error
        // https://github.com/F1bonacc1/process-compose/blob/v1.9.0/src/app/project_runner.go#L262
        // As far as I can tell, it doesn't error for anything else other than a
        // process not existing.
        // Exec failures are just treated as the process having an exit code of
        // 1
        tracing::debug!("starting service '{}' failed", name);
        let stderr = String::from_utf8_lossy(&output.stderr);
        Err(ServiceError::from_process_compose_log(stderr))
    }
}

/// Restart service using `process-compose process restart`.
pub fn restart_service(
    socket: impl AsRef<Path>,
    name: impl AsRef<str>,
) -> Result<(), ServiceError> {
    tracing::debug!(name = name.as_ref().to_string(), "restarting service");

    let mut cmd = base_process_compose_command(socket);
    cmd.args(["restart", name.as_ref()]);

    debug!(command = %cmd.display(), service = name.as_ref(), "restarting service");

    let output = cmd.output().map_err(ServiceError::ProcessComposeCmd)?;

    if output.status.success() {
        tracing::debug!("service restarted");
        Ok(())
    } else {
        tracing::debug!("restarting service failed");
        let stderr = String::from_utf8_lossy(&output.stderr);
        Err(ServiceError::from_process_compose_log(stderr))
    }
}

/// Strings extracted from a process-compose error log.
///
/// This is just raw data intended to be interpreted into a specific kind of error
/// from process-compose.
#[derive(Debug, Clone)]
pub struct ProcessComposeLogContents {
    pub err_msg: String,
    pub cause_msg: String,
}

/// The types of errors that are logged by process-compose.
///
/// These are errors formed by interpreting strings extracted from process-compose logs.
#[derive(Debug, Clone, PartialEq, thiserror::Error)]
pub enum LoggedError {
    #[error("service manager is not running")]
    ServiceManagerNotRunning,
    #[error("service '{0}' is not running")]
    ServiceNotRunning(String),
    #[error("unknown error: {0}")]
    Other(String),
}

/// Extracts an error message from the process-compose output if one exists.
///
/// Error messages appear in logs as:
/// <timestamp> FTL <err> error="<cause>"
fn extract_err_msgs(output: impl AsRef<str>) -> Option<ProcessComposeLogContents> {
    let output = output.as_ref();
    // Unwrapping is safe here because the regex is a constant
    let regex = Regex::new(r#"FTL (.+) error="(.+)""#).expect("failed to compile regex");
    if let Some(captures) = regex.captures(output) {
        return Some(ProcessComposeLogContents {
            // Unwrapping is safe here, the regex guarantees that these capture groups exist
            err_msg: captures
                .get(1)
                .expect("missing first log capture group")
                .as_str()
                .to_string(),
            cause_msg: captures
                .get(2)
                .expect("missing second log capture group")
                .as_str()
                .to_string(),
        });
    }
    None
}

impl From<ProcessComposeLogContents> for LoggedError {
    fn from(contents: ProcessComposeLogContents) -> Self {
        // Unwrapping is safe here, the regex is a constant
        let regex = Regex::new(r"process ([a-zA-Z0-9_-]+) is not running")
            .expect("failed to compile regex");
        if let Some(captures) = regex.captures(&contents.cause_msg) {
            return LoggedError::ServiceNotRunning(
                // Unwrapping is safe here, the regex guarantees that this capture group exists
                captures
                    .get(1)
                    .expect("failed to extract capture group")
                    .as_str()
                    .to_string(),
            );
        }

        // `process-compose` distinguishes a socket that is absent from one
        // nobody is listening on. Both mean the same thing to a user, and
        // neither is worth a separate message: no manager is running.
        if contents
            .cause_msg
            .contains("connect: no such file or directory")
            || contents.cause_msg.contains("connect: connection refused")
        {
            return LoggedError::ServiceManagerNotRunning;
        }

        LoggedError::Other(contents.cause_msg)
    }
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct ProcessComposeLogLine {
    pub process: String,
    pub message: String,
}

impl ProcessComposeLogLine {
    /// Construct a new log line.
    fn new(process: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            process: process.into(),
            message: message.into(),
        }
    }
}

pub struct ProcessComposeLogStream {
    receiver: UnboundedReceiver<ProcessComposeLogLine>,
    readers: Vec<ProcessComposeLogReader>,
}

impl ProcessComposeLogStream {
    /// Create a new log stream by attaching to the logs of multiple processes.
    ///
    /// For each `process` in `processes`, a new [ProcessComposeLogReader] will be started,
    /// which will read log lines for the process and send them via MPSC to the receiver.
    /// Call [Self::next_line] from async contexts so waiting yields to the runtime
    /// (allowing signals like Ctrl-C to cancel immediately), or iterate synchronously
    /// via [Iterator] outside an async runtime.
    pub fn new(
        socket: impl AsRef<Path>,
        processes: impl IntoIterator<Item = impl AsRef<str>>,
        tail: usize,
    ) -> Result<ProcessComposeLogStream, ServiceError> {
        let (sender, receiver) = unbounded_channel();

        let readers = processes
            .into_iter()
            .map(|process| {
                ProcessComposeLogReader::start(sender.clone(), socket.as_ref(), process, tail)
            })
            .collect::<Result<Vec<_>, _>>()?;

        Ok(ProcessComposeLogStream { receiver, readers })
    }

    #[cfg(any(test, feature = "tests"))]
    fn from_commands(
        commands: impl IntoIterator<Item = (String, Command)>,
    ) -> Result<(Self, Vec<u32>), ServiceError> {
        let (sender, receiver) = unbounded_channel();
        let readers = commands
            .into_iter()
            .map(|(process, cmd)| {
                ProcessComposeLogReader::start_command(sender.clone(), cmd, process)
            })
            .collect::<Result<Vec<_>, _>>()?;
        let pids = readers.iter().map(|reader| reader.pid).collect();
        Ok((Self { receiver, readers }, pids))
    }

    /// Receive the next log line asynchronously, yielding to the runtime when no
    /// line is immediately ready so signals and cancellation are not blocked.
    pub async fn next_line(&mut self) -> Option<Result<ProcessComposeLogLine, ServiceError>> {
        match self.receiver.recv().await {
            Some(line) => Some(Ok(line)),
            None => self.drain_reader_errors(),
        }
    }

    /// Drain remaining readers after all senders close and surface the first error.
    fn drain_reader_errors(&mut self) -> Option<Result<ProcessComposeLogLine, ServiceError>> {
        while let Some(reader) = self.readers.pop() {
            if let Err(e) = reader.finish() {
                return Some(Err(e));
            }
        }
        None
    }
}

impl Drop for ProcessComposeLogStream {
    fn drop(&mut self) {
        // Close the receiver and kill all child processes first so every reader
        // unblocks in parallel before each reader's Drop joins its thread.
        self.receiver.close();
        for reader in &self.readers {
            reader.cancel_and_kill();
        }
    }
}

/// An iterator over log lines from multiple processes.
///
/// This iterator will block until a log line is received from any of the processes.
/// Once _all_ processes have stopped,
/// the iterator will return possible errors returned by the reader threads.
/// Note that as long as at least one process is running,
/// the iterator will keep outputting logs from that process.
///
/// Consider: send errors via the channel, to end logging early.
impl Iterator for ProcessComposeLogStream {
    type Item = Result<ProcessComposeLogLine, ServiceError>;

    fn next(&mut self) -> Option<Self::Item> {
        match self.receiver.blocking_recv() {
            Some(line) => Some(Ok(line)),
            // All senders have been dropped, so we won't receive any more messages.
            // Drain remaining reader return values.
            None => self.drain_reader_errors(),
        }
    }
}

/// Thin wrapper around the output of a single tailing [ProcessComposeLogReader].
///
/// This is an alternative to [ProcessComposeLogStream],
/// which runs a single reader for a single process,
/// and only collects the last up to `tail` lines.
/// Unlike [ProcessComposeLogStream], this struct does not provide an [Iterator]
/// to continuously read log lines.
/// Because log lines are currently not timestamped,
/// we can only meaningfully provide tail logs for a single process.
pub struct ProcessComposeLogTail {
    lines: Vec<ProcessComposeLogLine>,
}

impl ProcessComposeLogTail {
    /// Create a new log tail for a single process.
    ///
    /// This will start a `process-compose process logs --tail` process.
    /// The reader will read all lines from the process and return them as a vector.
    /// Empirically, `process-compose` will **quit** after reading `tail` lines,
    /// even if the process is still running.
    /// Thus collecting logs rather than streaming will not block indefinitely,
    /// unlike the streaming counterpart [ProcessComposeLogStream].
    pub fn new(
        socket: impl AsRef<Path>,
        process: impl AsRef<str>,
        tail: usize,
    ) -> Result<ProcessComposeLogTail, ServiceError> {
        let mut cmd = base_process_compose_command(socket);
        cmd.arg("logs").arg(process.as_ref());
        cmd.arg("--tail").arg(tail.to_string());

        debug!(
            cmd = %cmd.display(),
            "running process-compose logs --tail",
        );

        // Create a pipe to read combined stdout and stderr.
        // Process-compose logs to stdout, but we want to capture stderr as well,
        // as it prints an error message after the last line is read,
        // which we use to stop reading early,
        // as process-compose will block for about a second after printing the last line.
        let (read_pipe, stdout_pipe_write) =
            nix::unistd::pipe().map_err(ServiceError::PipeCreation)?;
        let stderr_write_pipe = stdout_pipe_write
            .try_clone()
            .map_err(ServiceError::ReadLogLine)?;
        cmd.stdout(Stdio::from(stdout_pipe_write));
        cmd.stderr(Stdio::from(stderr_write_pipe));

        let mut child = cmd.spawn().map_err(ServiceError::ProcessComposeCmd)?;

        let output = BufReader::new(std::fs::File::from(read_pipe));

        let mut lines = Vec::with_capacity(tail);
        for line in output.lines() {
            let line = line.map_err(ServiceError::ReadLogLine)?;

            // `process-compose logs --tail` will print an error message to stderr
            // after the last line is read.
            //
            // ```
            // write close: write unix ->/tmp/.tmpnYlCZ2/S.process-compose: write: broken pipe
            // ```
            //
            // Calling process-compose takes about ~1 second
            // even though process-compose will print the logs immediately,
            // it will block for around a second before exiting :)
            // Hence, we read both stdout and stderr
            // and break once we see the line "write close: [..]".
            // This relies on the assumption that the last line is always
            // the aforementioned error message.
            if line.starts_with("write close: write unix") {
                debug!("last line read, stopping log reader");
                break;
            }

            lines.push(ProcessComposeLogLine::new(process.as_ref(), line));
        }

        // finished reading, either by reading all lines or by breaking out of the loop early
        // kill the child process and wait for it to exit to avoid 🧟.
        child
            .kill()
            .and_then(|_| child.wait())
            .map_err(ServiceError::ProcessComposeCmd)?;

        Ok(ProcessComposeLogTail { lines })
    }

    /// Get an iterator over the log lines.
    pub fn iter(&self) -> impl Iterator<Item = &ProcessComposeLogLine> {
        self.lines.iter()
    }

    /// Get the log lines as a vector.
    pub fn into_inner(self) -> Vec<ProcessComposeLogLine> {
        self.lines
    }
}

impl IntoIterator for ProcessComposeLogTail {
    type IntoIter = std::vec::IntoIter<ProcessComposeLogLine>;
    type Item = ProcessComposeLogLine;

    fn into_iter(self) -> Self::IntoIter {
        self.lines.into_iter()
    }
}

/// Representation of a thread reading logs from a `process-compose process logs` process.
struct ProcessComposeLogReader {
    handle: Option<std::thread::JoinHandle<Result<(), ServiceError>>>,
    child: Arc<Mutex<Option<Child>>>,
    cancelled: Arc<AtomicBool>,
    #[cfg(any(test, feature = "tests"))]
    pid: u32,
}

impl ProcessComposeLogReader {
    /// Start a new log reader for a single process
    /// and listen to its output on a separate thread.
    ///
    /// For each logged line, a [ProcessComposeLogLine] is created
    /// and sent via an MPSC channel.
    /// [ProcessComposeLogReader] is meant to be used in conjunction with [ProcessComposeLogStream],
    /// which holds the receiver end of the channel, receiving log lines from multiple readers.
    fn start(
        sender: UnboundedSender<ProcessComposeLogLine>,
        socket: impl AsRef<Path>,
        process: impl AsRef<str>,
        tail: usize,
    ) -> Result<ProcessComposeLogReader, ServiceError> {
        let mut cmd = base_process_compose_command(socket);
        cmd.arg("logs").arg(process.as_ref()).arg("--follow");
        cmd.arg("--tail").arg(tail.to_string());

        Self::start_command(sender, cmd, process.as_ref().to_string())
    }

    /// Spawn `cmd` synchronously so the child is tracked for cancellation/Drop
    /// before returning, then stream its stdout lines on a dedicated reader thread.
    fn start_command(
        sender: UnboundedSender<ProcessComposeLogLine>,
        mut cmd: Command,
        process: String,
    ) -> Result<ProcessComposeLogReader, ServiceError> {
        cmd.stderr(Stdio::piped()).stdout(Stdio::piped());

        debug!(cmd = %cmd.display(), service = process, "attaching to logs");

        let mut child = cmd.spawn().map_err(ServiceError::ProcessComposeCmd)?;
        #[cfg(any(test, feature = "tests"))]
        let pid = child.id();
        let stdout = child.stdout.take().expect("failed to get stdout");
        let mut stderr = child.stderr.take().expect("failed to get stderr");

        let child_slot = Arc::new(Mutex::new(Some(child)));
        let cancelled = Arc::new(AtomicBool::new(false));
        let thread_child = Arc::clone(&child_slot);
        let thread_cancelled = Arc::clone(&cancelled);

        let handle = std::thread::spawn(move || {
            let span = tracing::debug_span!("process-compose-log-reader", process = &process);
            let _guard = span.enter();

            let reader = BufReader::new(stdout);
            let mut stopped_by_receiver = false;
            let mut read_error = None;

            // `process-compose process logs` will keep blocking even
            // when the process **and socket** are gone.
            // Thus reader.lines() will keep blocking indefinitely until
            // `Drop` kills the child process.
            for line in reader.lines() {
                if thread_cancelled.load(Ordering::Acquire) {
                    break;
                }
                let line = match line {
                    Ok(line) => line,
                    Err(_) if thread_cancelled.load(Ordering::Acquire) => break,
                    Err(err) => {
                        read_error = Some(err);
                        break;
                    },
                };
                // The receiver end was dropped, so we can't send any more messages.
                // Break out of the loop and terminate/reap the child process.
                if sender
                    .send(ProcessComposeLogLine::new(&process, line))
                    .is_err()
                {
                    debug!("receiver dropped, stopping log reader");
                    stopped_by_receiver = true;
                    break;
                }
            }

            let mut child = thread_child
                .lock()
                .expect("log reader child mutex poisoned")
                .take()
                .expect("child should only be taken once on thread exit");

            let exit_status = match child.try_wait().map_err(ServiceError::ProcessComposeCmd)? {
                Some(status) => status,
                None => {
                    let _ = child.kill();
                    child.wait().map_err(ServiceError::ProcessComposeCmd)?
                },
            };

            if stopped_by_receiver || thread_cancelled.load(Ordering::Acquire) {
                return Ok(());
            }

            if let Some(err) = read_error {
                return Err(ServiceError::ReadLogLine(err));
            }

            if !exit_status.success() {
                let mut output = String::new();
                stderr
                    .read_to_string(&mut output)
                    .map_err(ServiceError::ProcessComposeCmd)?;

                debug!(output, "child process quit with error");

                let err = ServiceError::from_process_compose_log(output);
                Err(err)?;
            }
            Ok(())
        });

        Ok(ProcessComposeLogReader {
            handle: Some(handle),
            child: child_slot,
            cancelled,
            #[cfg(any(test, feature = "tests"))]
            pid,
        })
    }

    /// Signal shutdown and kill the child if it has not yet been taken for reaping.
    fn cancel_and_kill(&self) {
        self.cancelled.store(true, Ordering::Release);
        if let Some(child) = self
            .child
            .lock()
            .expect("log reader child mutex poisoned")
            .as_mut()
        {
            let _ = child.kill();
        }
    }

    /// Join the reader thread without triggering cancellation, returning its outcome.
    fn finish(mut self) -> Result<(), ServiceError> {
        self.handle
            .take()
            .expect("reader handle missing")
            .join()
            .expect("reader thread panicked")
    }
}

impl Drop for ProcessComposeLogReader {
    fn drop(&mut self) {
        if let Some(handle) = self.handle.take() {
            self.cancel_and_kill();
            let _ = handle.join();
        }
    }
}

pub mod test_helpers {

    use std::thread;
    use std::time::Duration;

    use tempfile::TempDir;

    use super::*;

    /// Shorthand for generating a ProcessState with fields that we care about.
    pub fn generate_process_state(
        name: &str,
        status: &str,
        pid: u64,
        is_running: bool,
    ) -> ProcessState {
        ProcessState {
            name: name.to_string(),
            namespace: "".to_string(),
            status: status.to_string(),
            system_time: "".to_string(),
            age: 0,
            is_ready: "".to_string(),
            restarts: 0,
            exit_code: 0,
            pid,
            is_running,
        }
    }

    pub fn generate_completed_process_state(name: &str, pid: u64, exit_code: i32) -> ProcessState {
        ProcessState {
            name: name.to_string(),
            namespace: "".to_string(),
            status: "Completed".to_string(),
            system_time: "".to_string(),
            age: 0,
            is_ready: "".to_string(),
            restarts: 0,
            exit_code,
            pid,
            is_running: false,
        }
    }

    /// Shorthand for generating a ProcessState that resembles a *stopped* process.
    /// Process-compose sets the status to "Stopped" and exit code to -1 for stopped processes.
    pub fn generate_stopped_process_state(name: &str, pid: u64) -> ProcessState {
        ProcessState {
            name: name.to_string(),
            namespace: "".to_string(),
            status: "Stopped".to_string(),
            system_time: "".to_string(),
            age: 0,
            is_ready: "".to_string(),
            restarts: 0,
            exit_code: -1,
            pid,
            is_running: false,
        }
    }

    /// A test helper that starts a `process-compose` instance with a given [ProcessComposeConfig].
    /// The process is stopped when the instance is dropped or [TestProcessComposeInstance::stop]
    /// is called.
    pub struct TestProcessComposeInstance {
        _temp_dir: TempDir,
        socket: PathBuf,
        child: std::process::Child,
    }

    impl TestProcessComposeInstance {
        /// Start a `process-compose` instance with the given [ProcessComposeConfig].
        /// Wait for the socket to appear before returning.
        ///
        /// Panics if the socket doesn't appear after 5 tries with backoff.
        pub fn start(config: &ProcessComposeConfig) -> Self {
            Self::start_services(config, &[])
        }

        /// Start a `process-compose` instance with the given [ProcessComposeConfig].
        /// Wait for the socket to appear before returning.
        ///
        /// Panics if the socket doesn't appear after 5 tries with backoff.
        ///
        /// Only starts specified services,
        /// or if none are specified starts all services.
        pub fn start_services(config: &ProcessComposeConfig, services: &[String]) -> Self {
            let temp_dir = TempDir::new_in("/tmp").unwrap();

            let config_path = temp_dir.path().join("config.yaml");
            let socket = temp_dir.path().join("S.process-compose");
            write_process_compose_config(config, &config_path).unwrap();

            let mut cmd = Command::new(&*PROCESS_COMPOSE_BIN);
            // Services must not inherit certificate paths the TLS library
            // wrote into this process since startup.
            flox_core::util::restore_startup_tls_env(&mut cmd);

            // apparently it doesn't do this automatically even though it's not connected to a tty...
            cmd.env("NO_COLOR", "1");
            cmd.arg("--unix-socket")
                .arg(&socket)
                .arg("--config")
                .arg(config_path)
                .arg("--tui=false")
                .arg("up")
                .stdout(Stdio::null())
                .stderr(Stdio::inherit());

            if !services.is_empty() {
                cmd.args(services);
            }

            // Dropping the child as stopping is handled via a process-compose command.
            let child = cmd.spawn().unwrap();

            // Wait for the manager to answer, not merely for its socket to
            // appear. `process-compose` creates the file when it binds and
            // accepts some time after that, so waiting on the file hands tests
            // a socket that nothing is listening on yet.
            let max_tries = 5;
            let mut ready = false;
            for backoff in 1..=max_tries {
                debug!("waiting for the service manager to answer");
                thread::sleep(Duration::from_millis(100 * backoff));

                if manager_responds(&socket) {
                    ready = true;
                    break;
                }
            }
            assert!(ready, "service manager never answered on {socket:?}");

            Self {
                _temp_dir: temp_dir,
                socket,
                child,
            }
        }

        /// Get the path to the socket.
        pub fn socket(&self) -> &Path {
            self.socket.as_ref()
        }

        /// Stop the `process-compose` instance.
        pub fn stop(self) {
            drop(self)
        }
    }

    /// Test helper to construct a [ProcessComposeLogStream] from dummy commands
    /// without requiring a running `process-compose` binary.
    #[cfg(any(test, feature = "tests"))]
    pub fn log_stream_from_commands(
        commands: impl IntoIterator<Item = (String, Command)>,
    ) -> Result<(ProcessComposeLogStream, Vec<u32>), ServiceError> {
        ProcessComposeLogStream::from_commands(commands)
    }

    /// Test helper returning a command that prints `ready_line` and then sleeps
    /// via `exec` so killing the child immediately closes stdout.
    #[cfg(any(test, feature = "tests"))]
    pub fn silent_follow_command(ready_line: &str) -> Command {
        let mut cmd = Command::new("/bin/sh");
        cmd.args([
            "-c",
            "printf '%s\\n' \"$1\"; exec \"$2\" 60",
            "sh",
            ready_line,
            &*SLEEP_BIN,
        ]);
        cmd
    }

    /// Try to stop the process-compose instance by sending a SIGTERM
    /// to the process-compose process, which will stop all services.
    /// This should be functionally equivalent to calling `process-compose down`.
    impl std::ops::Drop for TestProcessComposeInstance {
        fn drop(&mut self) {
            let term_result = nix::sys::signal::kill(
                nix::unistd::Pid::from_raw(self.child.id() as i32),
                nix::sys::signal::SIGTERM,
            );

            if let Err(e) = term_result {
                debug!("failed to send SIGTERM to process-compose: {:?}", e);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::time::Duration;

    use flox_manifest::parsed::latest::{
        ServiceDependency,
        ServiceDescriptor,
        ServiceStartCondition,
    };
    use indoc::formatdoc;
    use itertools::Itertools;
    use pretty_assertions::assert_eq;
    use proptest::prelude::*;
    use tempfile::TempDir;
    use test_helpers::TestProcessComposeInstance;

    use super::*;

    /// A socket nobody is listening on is a manager that is not running, the
    /// same as no socket at all.
    #[test]
    fn connection_refused_reads_as_no_manager() {
        let contents = ProcessComposeLogContents {
            err_msg: "failed to read process states".to_string(),
            cause_msg: "dial unix /run/flox.abc123.sock: connect: connection refused".to_string(),
        };

        assert_eq!(
            LoggedError::from(contents),
            LoggedError::ServiceManagerNotRunning
        );
    }

    /// A missing socket reads the same way, through the other branch.
    #[test]
    fn missing_socket_reads_as_no_manager() {
        let contents = ProcessComposeLogContents {
            err_msg: "failed to read process states".to_string(),
            cause_msg: "dial unix /run/flox.abc123.sock: connect: no such file or directory"
                .to_string(),
        };

        assert_eq!(
            LoggedError::from(contents),
            LoggedError::ServiceManagerNotRunning
        );
    }

    proptest! {
        #[test]
        fn test_process_compose_config_round_trip(config: ProcessComposeConfig) {
            let temp_dir = TempDir::new().unwrap();
            let path = service_config_write_location(&temp_dir).unwrap();
            write_process_compose_config(&config, &path).unwrap();
            let contents = std::fs::read_to_string(&path).unwrap();
            let deserialized: ProcessComposeConfig = serde_yaml::from_str(&contents).unwrap();
            prop_assert_eq!(config, deserialized);
        }
    }

    #[test]
    fn test_process_compose_config_injects_never_exit_process() {
        // This is complimentary to the round-trip test above which doesn't see the injected process.
        let config_in = ProcessComposeConfig {
            processes: BTreeMap::from([("foo".to_string(), ProcessConfig {
                command: String::from("bar"),
                vars: None,
                is_daemon: None,
                shutdown: None,
                depends_on: None,
            })]),
            ..Default::default()
        };
        let config_out = serde_yaml::to_string(&config_in).unwrap();
        assert_eq!(config_out, formatdoc! { "
            log_level: debug
            log_configuration:
              no_color: true
            disable_env_expansion: true
            processes:
              flox_never_exit:
                command: {sleep} infinity
              foo:
                command: bar
        ", sleep = &*SLEEP_BIN });
    }

    /// The `depends_on` and `shutdown.{timeout_seconds,signal}` fields must
    /// serialize under exactly the keys process-compose expects in its config.
    #[test]
    fn service_orchestration_serializes_to_process_compose_schema() {
        let config = ProcessComposeConfig {
            processes: BTreeMap::from([
                ("db".to_string(), ProcessConfig {
                    command: "run-db".to_string(),
                    vars: None,
                    is_daemon: None,
                    shutdown: Some(ProcessShutdown {
                        command: Some("stop-db".to_string()),
                        timeout_seconds: Some(NonZeroU32::new(30).unwrap()),
                        signal: Some(2),
                    }),
                    depends_on: None,
                }),
                ("web".to_string(), ProcessConfig {
                    command: "run-web".to_string(),
                    vars: None,
                    is_daemon: None,
                    shutdown: None,
                    depends_on: Some(BTreeMap::from([("db".to_string(), ProcessDependsOn {
                        condition: "process_completed_successfully".to_string(),
                    })])),
                }),
            ]),
            ..Default::default()
        };

        let yaml = serde_yaml::to_string(&config).unwrap();
        assert_eq!(yaml, formatdoc! { "
            log_level: debug
            log_configuration:
              no_color: true
            disable_env_expansion: true
            processes:
              db:
                command: run-db
                shutdown:
                  command: stop-db
                  timeout_seconds: 30
                  signal: 2
              flox_never_exit:
                command: {sleep} infinity
              web:
                command: run-web
                depends_on:
                  db:
                    condition: process_completed_successfully
        ", sleep = &*SLEEP_BIN });
    }

    /// The manifest orchestration fields convert straight through to the
    /// process-compose config, mapping each start condition to its literal
    /// process-compose string.
    #[test]
    fn service_orchestration_converts_from_manifest() {
        let mut services = Services::default();
        services
            .inner_mut()
            .insert("db".to_string(), ServiceDescriptor {
                command: "run-db".to_string(),
                vars: None,
                is_daemon: None,
                shutdown: Some(ServiceShutdown {
                    command: None,
                    timeout_seconds: Some(NonZeroU32::new(30).unwrap()),
                    signal: Some(2),
                }),
                depends_on: None,
                systemd: None,
                systems: None,
            });
        services
            .inner_mut()
            .insert("web".to_string(), ServiceDescriptor {
                command: "run-web".to_string(),
                vars: None,
                is_daemon: None,
                shutdown: None,
                depends_on: Some(BTreeMap::from([("db".to_string(), ServiceDependency {
                    condition: ServiceStartCondition::ProcessCompletedSuccessfully,
                })])),
                systemd: None,
                systems: None,
            });

        let config: ProcessComposeConfig = services.into();

        assert_eq!(config, ProcessComposeConfig {
            processes: BTreeMap::from([
                ("db".to_string(), ProcessConfig {
                    command: "run-db".to_string(),
                    vars: None,
                    is_daemon: None,
                    shutdown: Some(ProcessShutdown {
                        command: None,
                        timeout_seconds: NonZeroU32::new(30),
                        signal: Some(2),
                    }),
                    depends_on: None,
                }),
                ("web".to_string(), ProcessConfig {
                    command: "run-web".to_string(),
                    vars: None,
                    is_daemon: None,
                    shutdown: None,
                    depends_on: Some(BTreeMap::from([("db".to_string(), ProcessDependsOn {
                        condition: "process_completed_successfully".to_string(),
                    })])),
                }),
            ]),
            ..Default::default()
        });
    }

    /// Test that [ProcessComposeLogReader] reads logs in order and sends them to the receiver.
    #[test]
    fn test_single_process_logs_received_in_order() {
        let instance = TestProcessComposeInstance::start(&ProcessComposeConfig {
            processes: [("foo".to_string(), ProcessConfig {
                command: String::from(
                    "i=0; while true; do i=$((i+1)); echo foo \"$((i))\"; sleep 0.1; done",
                ),
                vars: None,
                is_daemon: None,
                shutdown: None,
                depends_on: None,
            })]
            .into(),
            ..Default::default()
        });

        let (sender, mut receiver) = unbounded_channel();
        // Start a log reader for the process, set a tail of DEFAULT_TAIL lines, to ensure we get all logs.
        let _reader =
            ProcessComposeLogReader::start(sender, instance.socket(), "foo", DEFAULT_TAIL).unwrap();

        let logs = std::iter::from_fn(|| receiver.blocking_recv())
            .take(5)
            .collect::<Vec<_>>();

        assert_eq!(logs, vec![
            ProcessComposeLogLine::new("foo", "foo 1"),
            ProcessComposeLogLine::new("foo", "foo 2"),
            ProcessComposeLogLine::new("foo", "foo 3"),
            ProcessComposeLogLine::new("foo", "foo 4"),
            ProcessComposeLogLine::new("foo", "foo 5"),
        ]);
    }

    /// Test that [ProcessComposeLogReader] reads at most `tail` lines from the process.
    ///
    /// We rely on the `--tail` behavior of `process-compose process logs`,
    /// thus this test specifically targets `process-compose`.
    #[test]
    fn test_process_compose_tail_n_lines_if_process_finished() {
        let instance = TestProcessComposeInstance::start(&ProcessComposeConfig {
            processes: [("foo".to_string(), ProcessConfig {
                command: String::from("echo 1; echo 2; echo 3;"),
                vars: None,
                is_daemon: None,
                shutdown: None,
                depends_on: None,
            })]
            .into(),
            ..Default::default()
        });

        let tail = ProcessComposeLogTail::new(instance.socket(), "foo", 3).unwrap();

        assert_eq!(tail.into_inner(), vec![
            ProcessComposeLogLine::new("foo", "1"),
            ProcessComposeLogLine::new("foo", "2"),
            ProcessComposeLogLine::new("foo", "3"),
        ]);
    }

    /// Test that [ProcessComposeLogReader] reads at most `tail` lines from the process,
    /// even if the process logged more lines.
    ///
    /// We rely on the `--tail` behavior of `process-compose process logs`,
    /// thus this test specifically targets `process-compose`.
    #[test]
    fn test_process_compose_tail_max_n_lines_if_finished_with_more() {
        let instance = TestProcessComposeInstance::start(&ProcessComposeConfig {
            processes: [("foo".to_string(), ProcessConfig {
                command: String::from("echo 1; echo 2; echo 3; echo 4;"),
                vars: None,
                is_daemon: None,
                shutdown: None,
                depends_on: None,
            })]
            .into(),
            ..Default::default()
        });

        let tail = ProcessComposeLogTail::new(instance.socket(), "foo", 3).unwrap();

        // The process should have logged 4 lines, but we only read 3.
        // This assumes that the printing happens nearly instantaneously,
        // i.e. that all lines are printed before the reader starts reading.
        assert_eq!(tail.into_inner(), vec![
            ProcessComposeLogLine::new("foo", "2"),
            ProcessComposeLogLine::new("foo", "3"),
            ProcessComposeLogLine::new("foo", "4"),
        ]);
    }

    /// Test that [ProcessComposeLogReader] reads less than `tail` lines from the process,
    /// even if the process logs less than `tail` lines.
    ///
    /// We rely on the `--tail` behavior of `process-compose process logs`,
    /// thus this test specifically targets `process-compose`.
    #[test]
    fn test_process_compose_tail_stops_with_less_n_lines_when_stopped() {
        let instance = TestProcessComposeInstance::start(&ProcessComposeConfig {
            processes: [("foo".to_string(), ProcessConfig {
                command: String::from("echo 1; echo 2; echo 3"),
                vars: None,
                is_daemon: None,
                shutdown: None,
                depends_on: None,
            })]
            .into(),
            ..Default::default()
        });

        let tail = ProcessComposeLogTail::new(instance.socket(), "foo", 4).unwrap();

        // The only logs 3 lines, even though we request 4
        assert_eq!(tail.into_inner(), vec![
            ProcessComposeLogLine::new("foo", "1"),
            ProcessComposeLogLine::new("foo", "2"),
            ProcessComposeLogLine::new("foo", "3"),
        ]);
    }

    /// Test that [ProcessComposeLogReader] reads at most `tail` lines from the process,
    /// even if the process logs more lines eventually,
    /// but has yet only logged `tail` lines.
    ///
    /// We rely on the `--tail` behavior of `process-compose process logs`,
    /// thus this test specifically targets `process-compose`.
    #[test]
    fn test_process_compose_tail_prints_n_lines_when_running() {
        let instance = TestProcessComposeInstance::start(&ProcessComposeConfig {
            processes: [("foo".to_string(), ProcessConfig {
                command: String::from("echo 1; echo 2; echo 3; sleep 3; echo 4"),
                vars: None,
                is_daemon: None,
                shutdown: None,
                depends_on: None,
            })]
            .into(),
            ..Default::default()
        });

        let tail = ProcessComposeLogTail::new(instance.socket(), "foo", 3).unwrap();

        // The process logs 4 lines, eventually, but we read before the 4th line is logged,
        // thus we only expect the first 3 lines.
        assert_eq!(tail.into_inner(), vec![
            ProcessComposeLogLine::new("foo", "1"),
            ProcessComposeLogLine::new("foo", "2"),
            ProcessComposeLogLine::new("foo", "3"),
        ]);
    }

    /// Test that [ProcessComposeLogReader] reads at less than `tail` lines from the process,
    /// even if the process logs more lines eventually,
    /// but has yet only logged less than `tail` lines.
    ///
    /// We rely on the `--tail` behavior of `process-compose process logs`,
    /// thus this test specifically targets `process-compose`.
    #[test]
    fn test_process_compose_tail_prints_less_n_lines_when_running() {
        let instance = TestProcessComposeInstance::start(&ProcessComposeConfig {
            processes: [("foo".to_string(), ProcessConfig {
                command: String::from("echo 1; echo 2; echo 3; sleep 3; echo 4"),
                vars: None,
                is_daemon: None,
                shutdown: None,
                depends_on: None,
            })]
            .into(),
            ..Default::default()
        });

        let tail = ProcessComposeLogTail::new(instance.socket(), "foo", 4).unwrap();

        // The process logs 4 lines, eventually, but we read before the 4th line is logged,
        // thus we only expect the first 3 lines.
        // The log command should not wait for the 4th line
        assert_eq!(tail.into_inner(), vec![
            ProcessComposeLogLine::new("foo", "1"),
            ProcessComposeLogLine::new("foo", "2"),
            ProcessComposeLogLine::new("foo", "3"),
        ]);
    }

    /// Test that [ProcessComposeLogStream] reads logs from multiple processes in order
    /// and maintains the order of logs from each process.
    /// Logs across different processes ar printed in a partial order,
    /// i.e. the order of logs is preserved _per process_.
    #[test]
    fn test_multiple_process_logs_received_in_order() {
        let instance = TestProcessComposeInstance::start(&ProcessComposeConfig {
            processes: [
                ("foo".to_string(), ProcessConfig {
                    command: "i=0; while true; do i=$((i+1)); echo \"$((i))\"; sleep 0.1; done"
                        .to_string(),
                    vars: None,
                    is_daemon: None,
                    shutdown: None,
                    depends_on: None,
                }),
                ("bar".to_string(), ProcessConfig {
                    command: "i=0; while true; do i=$((i+1)); echo \"$((i))\"; sleep 0.1; done"
                        .to_string(),
                    vars: None,
                    is_daemon: None,
                    shutdown: None,
                    depends_on: None,
                }),
            ]
            .into(),
            ..Default::default()
        });

        // set a tail of 0 to ensure we only get live logs
        let stream = ProcessComposeLogStream::new(instance.socket(), ["foo", "bar"], 0)
            .unwrap()
            .map(|line| line.unwrap())
            .take(10);

        let groups = stream.chunk_by(|line| line.process.clone());
        let groups = groups.into_iter().collect::<HashMap<_, _>>();

        assert_eq!(groups.len(), 2, "expected two processes");

        for (process, lines) in groups.into_iter() {
            let lines = lines.collect::<Vec<_>>();
            let lines_sorted = lines
                .clone()
                .into_iter()
                .sorted_by_key(|line| line.message.clone())
                .collect::<Vec<_>>();
            assert_eq!(
                lines, lines_sorted,
                "{process} lines out of order: {lines:#?}"
            );
        }
    }

    /// Test that [ProcessComposeLogStream] returns an error when the socket doesn't exist.
    #[test]
    fn test_socket_gone() {
        let instance = TestProcessComposeInstance::start(&ProcessComposeConfig {
            processes: [("foo".to_string(), ProcessConfig {
                command: String::from(
                    "i=0; while true; do i=$((i+1)); echo foo \"$((i))\"; sleep 0.1; done",
                ),
                vars: None,
                is_daemon: None,
                shutdown: None,
                depends_on: None,
            })]
            .into(),
            ..Default::default()
        });

        let socket = instance.socket().to_path_buf();
        instance.stop();

        let mut stream = ProcessComposeLogStream::new(socket, ["foo"], DEFAULT_TAIL).unwrap();

        let first_message = stream.next().unwrap();
        // the only error in the stream should be that the socket doesn't exist
        assert!(
            matches!(
                first_message,
                Err(ServiceError::LoggedError(
                    LoggedError::ServiceManagerNotRunning
                ))
            ),
            "expected socket error, got {:?}",
            first_message
        );

        let remaining_messages = stream.collect::<Vec<_>>();
        assert!(
            remaining_messages.is_empty(),
            "expected no more messages, got: {:?}",
            remaining_messages
        );
    }

    /// Test that [ProcessStates] are read and can be retrieved by name.
    ///
    /// Names of processes that are not found should return `None`.
    #[test]
    fn get_process_state_by_name() {
        let instance = TestProcessComposeInstance::start(&ProcessComposeConfig {
            processes: [
                ("foo".to_string(), ProcessConfig {
                    command: String::from("sleep 1"),
                    vars: None,
                    is_daemon: None,
                    shutdown: None,
                    depends_on: None,
                }),
                ("bar".to_string(), ProcessConfig {
                    command: String::from("true"),
                    vars: None,
                    is_daemon: None,
                    shutdown: None,
                    depends_on: None,
                }),
                ("baz".to_string(), ProcessConfig {
                    command: String::from("false"),
                    vars: None,
                    is_daemon: None,
                    shutdown: None,
                    depends_on: None,
                }),
            ]
            .into(),
            ..Default::default()
        });

        let states = ProcessStates::read(instance.socket()).expect("failed to read process states");

        assert!(states.process("foo").is_some(), "foo not found");
        assert!(states.process("not_found").is_none(), "not_found found");
    }

    /// Test that [ProcessStates] reads and parses.
    #[test]
    fn test_process_states_read() {
        let instance = TestProcessComposeInstance::start(&ProcessComposeConfig {
            processes: [
                ("foo".to_string(), ProcessConfig {
                    command: String::from("sleep 1"),
                    vars: None,
                    is_daemon: None,
                    shutdown: None,
                    depends_on: None,
                }),
                ("bar".to_string(), ProcessConfig {
                    command: String::from("true"),
                    vars: None,
                    is_daemon: None,
                    shutdown: None,
                    depends_on: None,
                }),
                ("baz".to_string(), ProcessConfig {
                    command: String::from("false"),
                    vars: None,
                    is_daemon: None,
                    shutdown: None,
                    depends_on: None,
                }),
            ]
            .into(),
            ..Default::default()
        });

        let mut states = None;
        for _ in 0..10 {
            std::thread::sleep(Duration::from_millis(10));
            states = ProcessStates::read(instance.socket())
                .inspect_err(|err| {
                    println!("error reading states: {:?}", err);
                })
                .ok();

            if let Some(ref states) = states {
                // Even if `process-compose list` succeeded, the processes might
                // be "Running"
                if states.process("bar").unwrap().status == "Completed"
                    && states.process("baz").unwrap().status == "Completed"
                {
                    break;
                }
            }
        }
        let states = states.expect("failed to read process states");

        let foo = states.process("foo").expect("foo not found");
        assert_eq!(foo.name, "foo");
        assert_eq!(foo.status, "Running");
        assert!(foo.is_running);

        let bar = states.process("bar").expect("bar not found");
        assert_eq!(bar.name, "bar");
        assert_eq!(bar.status, "Completed");
        assert!(!bar.is_running);
        assert_eq!(bar.exit_code, 0);

        let baz = states.process("baz").expect("baz not found");
        assert_eq!(baz.name, "baz");
        assert_eq!(baz.status, "Completed");
        assert!(!baz.is_running);
        assert_eq!(baz.exit_code, 1);
    }

    fn process_exists(pid: u32) -> bool {
        !matches!(
            nix::sys::signal::kill(nix::unistd::Pid::from_raw(pid as i32), None),
            Err(nix::errno::Errno::ESRCH)
        )
    }

    #[test]
    fn log_reader_drop_kills_and_reaps_child_immediately() {
        let (sender, mut receiver) = unbounded_channel();
        let reader = ProcessComposeLogReader::start_command(
            sender,
            test_helpers::silent_follow_command("ready"),
            "svc".to_string(),
        )
        .unwrap();
        let pid = reader.pid;

        let line = receiver.blocking_recv().unwrap();
        assert_eq!(line, ProcessComposeLogLine::new("svc", "ready"));
        assert!(process_exists(pid));

        let started = std::time::Instant::now();
        drop(reader);
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "dropping ProcessComposeLogReader should not wait for sleep 60"
        );
        assert!(
            !process_exists(pid),
            "child PID {pid} should be killed and reaped on Drop"
        );
    }

    #[test]
    fn log_stream_drop_kills_multiple_children_and_reaps_them() {
        let (mut stream, pids) = test_helpers::log_stream_from_commands([
            ("one".to_string(), test_helpers::silent_follow_command("a")),
            ("two".to_string(), test_helpers::silent_follow_command("b")),
        ])
        .unwrap();

        let mut seen = Vec::new();
        for _ in 0..2 {
            seen.push(stream.next().unwrap().unwrap().process);
        }
        seen.sort();
        assert_eq!(seen, vec!["one", "two"]);

        let started = std::time::Instant::now();
        drop(stream);
        assert!(started.elapsed() < Duration::from_secs(2));
        for pid in pids {
            assert!(
                !process_exists(pid),
                "child PID {pid} should be killed and reaped on stream drop"
            );
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn log_stream_next_line_yields_to_local_set_until_cancelled() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let (mut stream, pids) = test_helpers::log_stream_from_commands([(
                    "svc".to_string(),
                    test_helpers::silent_follow_command("boot"),
                )])
                .unwrap();

                let first = stream.next_line().await.unwrap().unwrap();
                assert_eq!(first, ProcessComposeLogLine::new("svc", "boot"));

                let (cancel_tx, cancel_rx) = tokio::sync::oneshot::channel::<()>();
                let signal_task = tokio::task::spawn_local(async move {
                    let _ = cancel_rx.await;
                });

                let started = std::time::Instant::now();
                let _ = cancel_tx.send(());

                let interrupted = tokio::select! {
                    biased;
                    _ = signal_task => true,
                    _ = stream.next_line() => false,
                };
                assert!(
                    interrupted,
                    "LocalSet cancellation must not be blocked by stream.next_line()"
                );
                assert!(started.elapsed() < Duration::from_secs(2));

                drop(stream);
                for pid in pids {
                    assert!(
                        !process_exists(pid),
                        "child PID {pid} should be killed and reaped after cancellation"
                    );
                }
            })
            .await;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn log_stream_next_line_surfaces_child_error_on_nonzero_exit() {
        let mut cmd = Command::new("/bin/sh");
        cmd.args([
            "-c",
            "printf '%s\\n' 'FTL fail error=\"connect: connection refused\"' >&2; exit 1",
        ]);
        let (mut stream, _pids) =
            test_helpers::log_stream_from_commands([("svc".to_string(), cmd)]).unwrap();

        let first = stream.next_line().await.unwrap();
        assert!(matches!(
            first,
            Err(ServiceError::LoggedError(
                LoggedError::ServiceManagerNotRunning
            ))
        ));
        assert!(stream.next_line().await.is_none());
    }

    #[tokio::test(flavor = "current_thread")]
    async fn log_stream_next_line_surfaces_read_error_and_reaps_child() {
        let mut cmd = Command::new("/bin/sh");
        cmd.args(["-c", "printf '\\377\\n'; exec \"$1\" 60", "sh", &*SLEEP_BIN]);
        let (mut stream, pids) =
            test_helpers::log_stream_from_commands([("svc".to_string(), cmd)]).unwrap();

        let first = stream.next_line().await.unwrap();
        assert!(matches!(first, Err(ServiceError::ReadLogLine(_))));
        assert!(stream.next_line().await.is_none());
        for pid in pids {
            assert!(
                !process_exists(pid),
                "child PID {pid} should be killed and reaped on read error"
            );
        }
    }
}
