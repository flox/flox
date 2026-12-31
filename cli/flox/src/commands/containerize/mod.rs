use std::convert::Infallible;
use std::fmt::Display;
use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::str::FromStr;
use std::{fs, io};

use anyhow::{Context, Result, anyhow, bail};
use bpaf::Bpaf;
use flox_core::activate::context::ActivateMode;
use flox_events::{CliEnvironmentPayload, EventKind, EventsHub};
use flox_manifest::interfaces::AsLatestSchema;
use flox_manifest::lockfile::Lockfile;
use flox_manifest::parsed::common::{Containerize as ManifestContainerize, ContainerizeConfig};
use flox_rust_sdk::flox::Flox;
use flox_rust_sdk::models::environment::Environment;
use flox_rust_sdk::providers::container_builder::{ContainerBuilder, MkContainerNix, OCIConfig};
use flox_rust_sdk::utils::{ReaderExt, WireTap};
use indoc::{formatdoc, indoc};
use macos_containerize_proxy::ContainerizeProxy;
use tracing::{debug, info, instrument};

use super::{EnvironmentSelect, environment_select};
use crate::commands::SHELL_COMPLETION_FILE;
use crate::environment_subcommand_metric;
use crate::utils::events::env_detail_from_concrete;
use crate::utils::message;
use crate::utils::openers::first_in_path;

mod macos_containerize_proxy;

// Containerize an environment
#[derive(Bpaf, Clone, Debug)]
pub struct Containerize {
    #[bpaf(external(environment_select), fallback(Default::default()))]
    environment: EnvironmentSelect,

    /// Container runtime to
    /// store the image (when '--file' is not specified)
    /// or build the image (when on macOS).
    /// Defaults to detecting the first available on PATH.
    #[bpaf(long, argument("docker|podman"))]
    runtime: Option<Runtime>,

    /// File to write the container image to.
    /// '-` to write to stdout.
    /// Defaults to '{name}-container.tar' if '--runtime' isn't specified or detected.
    #[bpaf(short, long, argument("file"), complete_shell(SHELL_COMPLETION_FILE))]
    file: Option<FileOrStdout>,

    /// Tag to apply to the container, defaults to 'latest'
    #[bpaf(short, long, argument("tag"))]
    tag: Option<String>,

    /// Set metadata for an image
    #[bpaf(long("label"), argument("key=value"))]
    labels: Vec<String>,

    /// Containerize the environment in either "dev" or "run" mode.
    /// Overrides the "options.activate.mode" setting in the manifest.
    #[bpaf(short, long)]
    mode: Option<ActivateMode>,
}
impl Containerize {
    #[instrument(name = "containerize", skip_all)]
    pub async fn handle(self, mut flox: Flox) -> Result<()> {
        let mut env = self
            .environment
            .detect_concrete_environment(&mut flox, "Containerize")
            .await?;
        environment_subcommand_metric!("containerize", env);
        if let Err(err) = EventsHub::global().record_event(EventKind::CliEnvironmentContainerize(
            CliEnvironmentPayload::new(env_detail_from_concrete(&flox, &env)),
        )) {
            debug!(error = %err, "Failed to record v2 event");
        }

        // Check that a specified runtime exists.
        if let Some(runtime) = &self.runtime {
            runtime.validate_in_path()?
        }
        let runtime = self.runtime.or_else(Runtime::detect_from_path);
        let output = match (&runtime, self.file) {
            // Specified file.
            (_, Some(dest)) => OutputTarget::File(dest),
            // Or specified or detected runtime.
            (Some(runtime), None) => OutputTarget::Runtime(runtime.clone()),
            // Or default file.
            (None, None) => OutputTarget::default_file(env.name().as_ref()),
        };

        let output_tag: &str = match self.tag {
            Some(tag) => &tag.to_string(),
            None => "latest",
        };

        let _span = tracing::info_span!(
            "building and writing container",
            progress = format!("Creating container image and writing to {output}")
        );

        let _former_default_systems_notice = message::FormerDefaultSystemsNotice::new(&env, &flox);
        let built_environment = env.build(&flox)?;
        let env_name = env.name();
        let lockfile: Lockfile = env.lockfile(&flox)?.into();
        let manifest = lockfile.migrated_manifest()?;
        let manifest = manifest.as_latest_schema();
        let source = if std::env::consts::OS == "linux" {
            let mode = self
                .mode
                .unwrap_or(manifest.options.activate.mode.clone().unwrap_or_default());
            let container_config =
                build_container_config(manifest.containerize.as_ref(), &self.labels);
            // this method is only executed on linux
            #[cfg_attr(not(target_os = "linux"), allow(deprecated))]
            let builder = MkContainerNix::new(
                built_environment.for_mode(&mode),
                mode,
                manifest.options.cuda_detection.unwrap_or(true),
                container_config,
            );

            builder.create_container_source(&flox, env_name.as_ref(), output_tag)?
        } else {
            let env_path = env.parent_path()?;
            let Some(proxy_runtime) = runtime else {
                bail!(indoc! {r#"
                    No container runtime found in PATH.

                    Exporting a container on macOS requires Docker or Podman to be installed.
                "#});
            };
            let builder = ContainerizeProxy::new(env_path, proxy_runtime, self.labels, self.mode);
            builder.create_container_source(&flox, env_name.as_ref(), output_tag)?
        };

        let mut writer = output.to_writer()?;
        source.stream_container(&mut writer)?;
        writer.wait()?;

        message::created(format!("'{env_name}:{output_tag}' written to {output}"));
        Ok(())
    }
}

fn build_container_config(
    manifest_containerize: Option<&ManifestContainerize>,
    labels: &[String],
) -> Option<OCIConfig> {
    manifest_containerize
        .and_then(|c| c.config.clone())
        .or_else(|| (!labels.is_empty()).then(Default::default))
        .map(|mut config| {
            extend_config(labels, &mut config);
            config.into()
        })
}

fn extend_config(labels: &[String], config: &mut ContainerizeConfig) {
    if !labels.is_empty() {
        let mut label_map = config.labels.take().unwrap_or_default();

        label_map.extend(labels.iter().map(|label| {
            if let Some((key, value)) = label.split_once('=') {
                (key.to_string(), value.to_string())
            } else {
                (label.to_string(), String::new())
            }
        }));

        config.labels = Some(label_map);
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum FileOrStdout {
    File(PathBuf),
    Stdout,
}

impl FromStr for FileOrStdout {
    type Err = Infallible;

    fn from_str(s: &str) -> std::result::Result<Self, Self::Err> {
        if s == "-" {
            Ok(FileOrStdout::Stdout)
        } else {
            Ok(FileOrStdout::File(PathBuf::from(s)))
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Bpaf)]
enum OutputTarget {
    /// The output the user named with '--file'.
    File(FileOrStdout),
    /// The file written when the user named no output and no runtime was found.
    DefaultFile(PathBuf),
    Runtime(Runtime),
}

impl OutputTarget {
    fn default_file(env_name: impl AsRef<str>) -> Self {
        OutputTarget::DefaultFile(PathBuf::from(format!(
            "{}-container.tar",
            env_name.as_ref()
        )))
    }

    fn to_writer(&self) -> Result<Box<dyn ContainerSink + '_>> {
        let writer: Box<dyn ContainerSink> = match self {
            // Follows a symlink at `path`, unlike the default file:
            // the user named this path, and '/dev/stdout' is a symlink on Linux.
            OutputTarget::File(FileOrStdout::File(path)) => {
                let file = fs::OpenOptions::new()
                    .write(true)
                    .create(true)
                    .truncate(true)
                    .open(path)
                    .context("Could not open output file")?;

                Box::new(file)
            },
            OutputTarget::File(FileOrStdout::Stdout) => Box::new(io::stdout()),
            OutputTarget::DefaultFile(path) => Box::new(open_default_file(path)?),
            OutputTarget::Runtime(runtime) => Box::new(runtime.to_writer()?),
        };

        Ok(writer)
    }
}

/// Open the default output file for writing, refusing to follow a symlink at `path`.
///
/// The user did not name this path,
/// so a symlink at it would send the image over a file they did not choose.
fn open_default_file(path: &Path) -> Result<fs::File> {
    fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        // Not a `symlink_metadata()` check before the open,
        // which would let a symlink be put at `path` between the check and the open.
        .custom_flags(nix::libc::O_NOFOLLOW)
        .open(path)
        .map_err(|err| match err.raw_os_error() {
            // `ELOOP` is read as "`path` is a symlink".
            // The kernel also reports it for a symlink loop in a parent directory,
            // which the default path, a bare file name, does not have.
            Some(nix::libc::ELOOP) => anyhow!(formatdoc! {"
                Default output file '{path}' is a symbolic link.
                Remove the link, or use '--file <FILE>' to name the output file.",
                path = path.display()
            }),
            _ => anyhow!(err).context("Could not open output file"),
        })
}

impl Display for OutputTarget {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            OutputTarget::File(FileOrStdout::File(path)) | OutputTarget::DefaultFile(path) => {
                write!(f, "file '{}'", path.display())
            },
            OutputTarget::File(FileOrStdout::Stdout) => write!(f, "stdout"),
            OutputTarget::Runtime(runtime) => write!(f, "{runtime}"),
        }
    }
}

/// A sink for writing container tarballs
///
/// This trait extends the `Write` trait with a `wait` method,
/// which blocks until all data has been written to the sink
/// and returns any errors the sink may have encountered
/// that are not strictly I/O errors (e.g. process exit status).
///
/// In case of sinks that are subprocesses,
/// the `wait` method should also wait for the subprocess to exit,
/// in order not to orphan the process.
trait ContainerSink: Write + Send {
    fn wait(&mut self) -> Result<()>;
}

impl ContainerSink for fs::File {
    fn wait(&mut self) -> Result<()> {
        self.sync_all()?;
        Ok(())
    }
}

impl ContainerSink for io::Stdout {
    fn wait(&mut self) -> Result<()> {
        self.flush()?;
        Ok(())
    }
}

#[derive(Debug)]
struct RuntimeSink {
    /// An optional collector for the runtime's stderr
    /// to be displayed to the user in case of errors.
    /// This is an Option, due to [ContainerSink::wait]
    /// taking a mutable reference.
    stderr: Option<WireTap<String>>,
    child: Child,
}

impl Write for RuntimeSink {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.child.stdin.as_mut().unwrap().write(buf)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.child.stdin.as_mut().unwrap().flush()
    }
}

impl ContainerSink for RuntimeSink {
    fn wait(&mut self) -> Result<()> {
        self.flush()?;
        drop(self.child.stdin.take());
        let status = self.child.wait()?;
        let stderr = self
            .stderr
            .take()
            .expect("stderr is tapped and `ContainerSink::wait` is called only once")
            .wait();
        if !status.success() {
            return Err(anyhow!("Writing to runtime was unsuccessful").context(stderr));
        }

        Ok(())
    }
}

/// The container registry to load the container into
/// Currently only supports Docker and Podman
#[derive(Debug, Clone, PartialEq, Eq)]
enum Runtime {
    Docker,
    Podman,
}

impl Runtime {
    /// Detect the container runtime from the PATH environment variable.
    fn detect_from_path() -> Option<Self> {
        let path_var = match std::env::var("PATH") {
            Err(e) => {
                debug!("Could not read PATH variable: {e}");
                return None;
            },
            Ok(path) => path,
        };

        let Some((_, runtime)) =
            first_in_path(["docker", "podman"], std::env::split_paths(&path_var))
        else {
            debug!("No container runtime found in PATH");
            return None;
        };

        debug!(runtime, "Detected container runtime");
        let runtime =
            Runtime::from_str(runtime).expect("Should search for valid runtime names only");

        Some(runtime)
    }

    /// Get the unqualified command name for the runtime.
    fn to_cmd(&self) -> &str {
        match self {
            Runtime::Docker => "docker",
            Runtime::Podman => "podman",
        }
    }

    /// Validate that the container runtime is available in the PATH.
    fn validate_in_path(&self) -> Result<()> {
        let path_var = std::env::var("PATH").context("Could not read PATH variable")?;
        let paths = std::env::split_paths(path_var.as_str());
        let cmd = self.to_cmd();
        match first_in_path([cmd], paths) {
            Some(_) => Ok(()),
            None => Err(anyhow!(format!(
                "Container runtime '{cmd}' not found in PATH.",
            ))),
        }
    }

    /// Get a writer to the registry,
    /// Essentially spawns a `docker load` or `podman load` process
    /// and returns a handle to its stdin.
    fn to_writer(&self) -> Result<impl ContainerSink> {
        let cmd = self.to_cmd();
        let mut child = Command::new(cmd)
            .arg("load")
            .stdin(Stdio::piped())
            .stderr(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .context(format!("Failed to call runtime {cmd}"))?;

        let stderr_tap = child
            .stderr
            .take()
            .expect("Stderr is piped")
            .tap_lines(|line| info!("{line}"));

        child
            .stdout
            .take()
            .expect("Stdout is piped")
            .tap_lines(|line| info!("{line}"));

        Ok(RuntimeSink {
            child,
            stderr: Some(stderr_tap),
        })
    }

    fn to_command(&self) -> Command {
        let cmd = match self {
            Runtime::Docker => "docker",
            Runtime::Podman => "podman",
        };

        Command::new(cmd)
    }
}

impl Display for Runtime {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Runtime::Docker => write!(f, "Docker runtime"),
            Runtime::Podman => write!(f, "Podman runtime"),
        }
    }
}

impl FromStr for Runtime {
    type Err = anyhow::Error;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "docker" => Ok(Runtime::Docker),
            "podman" => Ok(Runtime::Podman),
            _ => Err(anyhow!("Runtime must be 'docker' or 'podman'")),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::symlink;

    use super::*;

    /// Create a symlink in `dir` that points at a file containing "original",
    /// returning the paths of the link and of the file.
    fn symlink_to_existing_file(dir: &Path) -> (PathBuf, PathBuf) {
        let target = dir.join("target");
        let link = dir.join("env-container.tar");
        fs::write(&target, "original").unwrap();
        symlink(&target, &link).unwrap();
        (link, target)
    }

    #[test]
    fn default_file_refuses_symlink() {
        let tempdir = tempfile::tempdir().unwrap();
        let (link, target) = symlink_to_existing_file(tempdir.path());

        let err = OutputTarget::DefaultFile(link.clone())
            .to_writer()
            .err()
            .expect("opening a symlink at the default path should fail");

        assert_eq!(err.to_string(), formatdoc! {"
                Default output file '{link}' is a symbolic link.
                Remove the link, or use '--file <FILE>' to name the output file.",
            link = link.display()
        });
        assert_eq!(fs::read_to_string(&target).unwrap(), "original");
    }

    #[test]
    fn specified_file_follows_symlink() {
        let tempdir = tempfile::tempdir().unwrap();
        let (link, target) = symlink_to_existing_file(tempdir.path());

        let output = OutputTarget::File(FileOrStdout::File(link));
        let mut writer = output.to_writer().unwrap();
        writer.write_all(b"image").unwrap();
        writer.wait().unwrap();

        assert_eq!(fs::read_to_string(&target).unwrap(), "image");
    }

    #[test]
    fn runtime_parse() {
        "docker".parse::<Runtime>().unwrap();
        "podman".parse::<Runtime>().unwrap();
        assert!("invalid".parse::<Runtime>().is_err());
    }

    #[test]
    fn detect_runtime_in_path() {
        let tempdir = tempfile::tempdir().unwrap();

        let docker_target = Runtime::Docker;
        let podman_target = Runtime::Podman;

        let docker_bin = tempdir.path().join("docker-bin");
        let podman_bin = tempdir.path().join("podman-bin");
        let combined_bin = tempdir.path().join("combined-bin");
        let neither_bin = tempdir.path().join("neither-bin");

        fs::create_dir(&docker_bin).unwrap();
        fs::create_dir(&podman_bin).unwrap();
        fs::create_dir(&combined_bin).unwrap();
        fs::create_dir(&neither_bin).unwrap();

        fs::write(docker_bin.join("docker"), "").unwrap();
        fs::write(podman_bin.join("podman"), "").unwrap();
        fs::write(combined_bin.join("docker"), "").unwrap();
        fs::write(combined_bin.join("podman"), "").unwrap();

        let docker_first_path =
            Some(std::env::join_paths([&docker_bin, &podman_bin, &combined_bin]).unwrap());
        let podman_first_path =
            Some(std::env::join_paths([&podman_bin, &docker_bin, &combined_bin]).unwrap());
        let combined_path =
            Some(std::env::join_paths([&combined_bin, &podman_bin, &docker_bin]).unwrap());
        let neither_path = Some(std::env::join_paths([neither_bin]).unwrap());

        // Check that a Runtime can be detected in PATH.
        let target = temp_env::with_var("PATH", docker_first_path.as_ref(), || {
            Runtime::detect_from_path()
        });
        assert_eq!(target, Some(docker_target.clone()));

        let target = temp_env::with_var("PATH", podman_first_path.as_ref(), || {
            Runtime::detect_from_path()
        });
        assert_eq!(target, Some(podman_target.clone()));

        let target = temp_env::with_var("PATH", combined_path.as_ref(), || {
            Runtime::detect_from_path()
        });
        assert_eq!(target, Some(docker_target.clone()));

        let target = temp_env::with_var("PATH", neither_path.as_ref(), || {
            Runtime::detect_from_path()
        });
        assert_eq!(target, None);

        // Check that a specified Runtime is in PATH.
        assert!(temp_env::with_var("PATH", docker_first_path, || {
            docker_target.validate_in_path().is_ok()
        }));
        assert!(temp_env::with_var("PATH", podman_first_path, || {
            docker_target.validate_in_path().is_ok()
        }));
        assert!(temp_env::with_var("PATH", combined_path, || {
            docker_target.validate_in_path().is_ok()
        }));
        assert!(temp_env::with_var("PATH", neither_path, || {
            docker_target.validate_in_path().is_err()
        }));
    }

    #[test]
    fn build_container_config_skips_empty_config_without_labels() {
        assert_eq!(build_container_config(None, &[]), None);
        assert_eq!(
            build_container_config(Some(&ManifestContainerize { config: None }), &[]),
            None
        );
    }

    #[test]
    fn build_container_config_applies_cli_labels_without_manifest_config() {
        let config = build_container_config(None, &["env=prod".to_string(), "flag".to_string()]);
        let expected = Some(OCIConfig::from(ContainerizeConfig {
            labels: Some(
                [
                    ("env".to_string(), "prod".to_string()),
                    ("flag".to_string(), String::new()),
                ]
                .into_iter()
                .collect(),
            ),
            ..Default::default()
        }));
        assert_eq!(config, expected);
    }

    #[test]
    fn build_container_config_merges_cli_labels_with_manifest_config() {
        let manifest_containerize = ManifestContainerize {
            config: Some(ContainerizeConfig {
                user: Some("alice".to_string()),
                labels: Some(
                    [
                        ("a".to_string(), "1".to_string()),
                        ("b".to_string(), "2".to_string()),
                    ]
                    .into_iter()
                    .collect(),
                ),
                ..Default::default()
            }),
        };
        let config = build_container_config(
            Some(&manifest_containerize),
            &["b=override".to_string(), "c=3".to_string()],
        );
        let expected = Some(OCIConfig::from(ContainerizeConfig {
            user: Some("alice".to_string()),
            labels: Some(
                [
                    ("a".to_string(), "1".to_string()),
                    ("b".to_string(), "override".to_string()),
                    ("c".to_string(), "3".to_string()),
                ]
                .into_iter()
                .collect(),
            ),
            ..Default::default()
        }));
        assert_eq!(config, expected);
    }
}
