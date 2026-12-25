use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::LazyLock;
use std::{env, fs};

use flox_config::FLOX_CONFIG_FILE;
use flox_core::activate::context::ActivateMode;
use flox_core::util::NIXPKGS_CACERT_BUNDLE_CRT;
use flox_core::vars::FLOX_DISABLE_METRICS_VAR;
use flox_rust_sdk::flox::{FLOX_VERSION, Flox};
use flox_rust_sdk::models::floxmeta::FLOXHUB_TOKEN_ENV_VAR;
use flox_rust_sdk::providers::container_builder::{ContainerBuilder, ContainerSource};
use flox_rust_sdk::providers::nix::{NIX_VERSION, NixSubstituterConfig};
use flox_rust_sdk::utils::ReaderExt;
use floxhub_client::auth::Credential;
use indoc::formatdoc;
use thiserror::Error;
use tracing::{debug, info, instrument};

use super::Runtime;

const NIX_PROXY_IMAGE: &str = "nixos/nix";
static NIX_PROXY_IMAGE_REF: LazyLock<Option<String>> =
    LazyLock::new(|| env::var("_FLOX_CONTAINERIZE_PROXY_IMAGE_REF").ok());

const FLOX_FLAKE: &str = "github:flox/flox";
const FLOX_PROXY_IMAGE_FLOX_CONFIG_DIR: &str = "/root/.config/flox";
static FLOX_CONTAINERIZE_FLAKE_REF_OR_REV: LazyLock<Option<String>> =
    LazyLock::new(|| env::var("_FLOX_CONTAINERIZE_FLAKE_REF_OR_REV").ok());
const CONTAINER_NIX_CACHE_VOLUME: &str = "flox-nix";

const MOUNT_ENV: &str = "/flox_env";
const MOUNT_CA_BUNDLE: &str = "/flox_ca_bundle.crt";

#[derive(Debug, Error)]
pub enum ContainerizeProxyError {
    #[error("failed to populate proxy container cache volume")]
    PopulateCacheVolume(#[source] std::io::Error),
}

/// An implementation of [ContainerBuilder] for macOS that uses `flox
/// containerize` within a proxy container of a given [Runtime].
#[derive(Debug, Clone)]
pub(crate) struct ContainerizeProxy {
    environment_path: PathBuf,
    container_runtime: Runtime,
    labels: Vec<String>,
    mode: Option<ActivateMode>,
}

impl ContainerizeProxy {
    pub(crate) fn new(
        environment_path: PathBuf,
        container_runtime: Runtime,
        labels: Vec<String>,
        mode: Option<ActivateMode>,
    ) -> Self {
        Self {
            environment_path,
            container_runtime,
            labels,
            mode,
        }
    }

    /// Base command for the container runtime.
    fn runtime_base_command(&self) -> Command {
        let mut command = self.container_runtime.to_command();
        command.arg("run");
        command.arg("--rm");
        command
    }

    // Use a Nix container that matches the version of Nix that this Flox
    // has been built with because it's smaller and changes less frequently
    // than a Flox container of the corresponding version, which result in less
    // container image pulls. It also prevents the chicken-and-egg problem when
    // we bump `VERSION` in Flox but haven't published the container image yet.
    fn container_image(&self) -> String {
        format!(
            "{}:{}",
            NIX_PROXY_IMAGE,
            NIX_PROXY_IMAGE_REF
                .clone()
                .unwrap_or(NIX_VERSION.to_string())
        )
    }

    /// Add a cache volume mount to the container runtime command.
    fn add_cache_mount(&self, command: &mut Command, path: &str) {
        command.args([
            "--mount",
            &format!("type=volume,src={CONTAINER_NIX_CACHE_VOLUME},dst={path}"),
        ]);
    }

    /// Copy the Nix store from the container image to the cache volume.
    #[instrument(skip_all, fields(progress = "Populating proxy container cache volume"))]
    fn populate_cache_volume(&self) -> Result<(), ContainerizeProxyError> {
        let mut command = self.runtime_base_command();

        // The cache volume has to be mounted in parallel to the container's own
        // `/nix` and at a prefix where it can be treated as a new local root:
        // https://nix.dev/manual/nix/2.24/command-ref/new-cli/nix3-help-stores#local-store
        let cache_root = "/cache";
        self.add_cache_mount(&mut command, &format!("{cache_root}/nix"));

        command.arg(self.container_image());
        // We have to additionally copy some parts of `/nix/var/nix` so that the
        // container isn't broken when the cache volume shadows its `/nix`.
        command.args(["bash", "-c", &formatdoc! {"
            set -euo pipefail
            nix --extra-experimental-features nix-command copy --all --no-check-sigs --to {cache_root}
            cp -R /nix/var/nix/profiles /nix/var/nix/gcroots {cache_root}/nix/var/nix/
        "}]);

        debug!(?command, "running populate cache volume command");
        let mut child = command
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(ContainerizeProxyError::PopulateCacheVolume)?;

        let stderr = child
            .stderr
            .take()
            .expect("STDERR is piped")
            .tap_lines(|line| info!("{line}"));

        child
            .stdout
            .take()
            .expect("STDOUT is piped")
            .tap_lines(|line| info!("{line}"));

        let status = child
            .wait()
            .map_err(ContainerizeProxyError::PopulateCacheVolume)?;

        if !status.success() {
            return Err(ContainerizeProxyError::PopulateCacheVolume(
                std::io::Error::other(stderr.wait().to_string()),
            ));
        }

        Ok(())
    }

    /// Inception L1: Container runtime args.
    fn add_runtime_args(&self, command: &mut Command, flox: &Flox) {
        // The `--userns` flag creates a mapping of users in the container,
        // which we need. However, in order to work we also need the user
        // in the container to be `root` otherwise you run into multi-user
        // issues. The empty string `""` argument to `--userns` maps the
        // current user to `root` inside the container.
        if self.container_runtime == Runtime::Podman {
            command.args(["--userns", ""]);
        }
        command.args([
            "--mount",
            &format!(
                "type=bind,source={},target={}",
                self.environment_path.to_string_lossy(),
                MOUNT_ENV
            ),
        ]);

        self.add_cache_mount(command, "/nix");

        // Honour config from the user's flox.toml
        // This could include things like floxhub_token and floxhub_url
        let flox_toml = flox.config_dir.join(FLOX_CONFIG_FILE);
        if flox_toml.exists() {
            let mut flox_toml_mount = OsString::new();
            flox_toml_mount.push("type=bind,source=");
            flox_toml_mount.push(flox_toml);
            flox_toml_mount.push(format!(
                ",target={}/{}",
                FLOX_PROXY_IMAGE_FLOX_CONFIG_DIR, FLOX_CONFIG_FILE
            ));
            command.arg("--mount");
            command.arg(flox_toml_mount);
        }

        // Pass the resolved FloxHub token into the container. The token now
        // lives in the host OS keyring (removed from flox.toml), which the
        // container cannot reach, so the bind-mounted flox.toml no longer
        // carries it. In-container flox honours FLOX_FLOXHUB_TOKEN at the
        // highest precedence (bypassing both stores), restoring prior behaviour
        // regardless of where the host stores the token. Only set when a token
        // is present (skipped in Kerberos mode / logged out).
        if let Credential::Auth0(Some(token)) = flox.auth_context.credential() {
            add_floxhub_token_env(command, token.secret());
        }

        // If metrics are disabled (no device UUID), propagate that into the
        // proxy container. This covers both the env var and config file paths
        // (e.g. /etc/flox.toml) that may not be mounted into the container.
        if flox.metrics_device_uuid.is_none() {
            command.args(["--env", &format!("{}=true", FLOX_DISABLE_METRICS_VAR)]);
        }

        // Propagate the host's nix substituters and trusted public keys into
        // the proxy container so that all nix invocations can fetch packages
        // from the same caches available on the host.
        match NixSubstituterConfig::from_nix_config() {
            Ok(config) => {
                let config_str = config.to_string();
                if !config_str.is_empty() {
                    command.args(["--env", &format!("NIX_CONFIG={config_str}")]);
                }
            },
            Err(err) => {
                tracing::warn!(%err, "failed to read nix substituter config, continuing without extra substituters");
            },
        }

        // Propagate the CA certificates that the user chose on the host, e.g.
        // for a VPN that inspects TLS, so that downloads in the proxy container
        // trust them too.
        if let Some(ca_bundle) = user_ca_bundle(
            env::var_os("NIX_SSL_CERT_FILE"),
            env::var_os("SSL_CERT_FILE"),
        ) {
            add_ca_bundle(command, &ca_bundle, &flox.temp_dir);
        }

        command.arg(self.container_image());
    }

    /// Inception L2: Nix args.
    fn add_nix_args(&self, command: &mut Command) {
        command.arg("nix");
        command.args([
            "--extra-experimental-features",
            "nix-command flakes",
            "--accept-flake-config",
        ]);

        let flox_version = &*FLOX_VERSION;
        let flox_version_tag = format!("v{}", flox_version.base_semver());
        let flox_flake = format!(
            "{}/{}",
            FLOX_FLAKE,
            // Use a more specific commit if available, e.g. pushed to GitHub.
            (*FLOX_CONTAINERIZE_FLAKE_REF_OR_REV)
                .clone()
                .unwrap_or(flox_version.commit_sha().unwrap_or(flox_version_tag))
        );
        command.args(["run", &flox_flake, "--"]);
    }

    /// Inception L3: Flox args.
    fn add_flox_args(&self, command: &mut Command, flox: &Flox, tag: impl AsRef<str>) {
        // TODO: this should probably be a method on Verbosity
        match flox.verbosity {
            -1 => {
                command.arg("--quiet");
            },
            _ if flox.verbosity > 0 => {
                command.arg(format!(
                    "-{}",
                    "v".repeat(flox.verbosity.try_into().unwrap())
                ));
            },
            _ => {},
        }
        command.arg("containerize");
        command.args(["--dir", MOUNT_ENV]);
        command.args(["--tag", tag.as_ref()]);
        command.args(["--file", "-"]);
        command.args(self.labels.iter().flat_map(|l| ["--label", l]));
        if let Some(mode) = &self.mode {
            command.args(["--mode", &mode.to_string()]);
        }
    }
}

impl ContainerBuilder for ContainerizeProxy {
    type Error = ContainerizeProxyError;

    /// Create a [ContainerSource] for macOS that streams the output via a proxy container.
    fn create_container_source(
        &self,
        flox: &Flox,
        // Inferred from `self.environment_path` by flox _inside_ the container.
        _name: impl AsRef<str>,
        tag: impl AsRef<str>,
    ) -> Result<ContainerSource, Self::Error> {
        self.populate_cache_volume()?;

        let mut command = self.runtime_base_command();
        self.add_runtime_args(&mut command, flox);
        self.add_nix_args(&mut command);
        self.add_flox_args(&mut command, flox, tag);

        let container_source = ContainerSource::new(command);
        Ok(container_source)
    }
}

/// Forward the FloxHub token into the proxy container via the child process
/// environment — never as a command-line argument.
///
/// A value placed in argv (`--env VAR=secret`) is visible in process listings
/// and in the command logged by `stream_container` / `command.display()`.
/// Setting it on the child environment and passing `--env VAR` (no `=value`)
/// keeps it out of argv; the container runtime forwards the inherited value,
/// and `DisplayCommand` redacts it because `FLOX_FLOXHUB_TOKEN` is in
/// `SENSITIVE_ENV_VARS`.
fn add_floxhub_token_env(command: &mut Command, token_secret: &str) {
    command.env(FLOXHUB_TOKEN_ENV_VAR, token_secret);
    command.args(["--env", FLOXHUB_TOKEN_ENV_VAR]);
}

/// The CA certificates that the user chose on the host, if any.
///
/// `NIX_SSL_CERT_FILE` takes precedence, as it does for Nix, unless it's the
/// default that flox itself fills in.
fn user_ca_bundle(
    nix_ssl_cert_file: Option<OsString>,
    ssl_cert_file: Option<OsString>,
) -> Option<PathBuf> {
    nix_ssl_cert_file
        .filter(|path| path != NIXPKGS_CACERT_BUNDLE_CRT)
        .into_iter()
        .chain(ssl_cert_file)
        .find(|path| !path.is_empty())
        .map(PathBuf::from)
}

/// Mount CA certificates into the proxy container and use them for Nix, Flox
/// and Git.
///
/// All three variables have to be set because the `nixos/nix` image already
/// points them at its own certificates.
fn add_ca_bundle(command: &mut Command, ca_bundle: &Path, temp_dir: &Path) {
    // Mount a copy because the original may be outside of the directories that
    // the container runtime's VM shares with the host.
    let shared_ca_bundle = temp_dir.join("flox_ca_bundle.crt");
    if let Err(err) = fs::copy(ca_bundle, &shared_ca_bundle) {
        tracing::warn!(%err, path = %ca_bundle.display(), "failed to copy CA certificates, continuing without them");
        return;
    }

    let mut mount = OsString::from("type=bind,source=");
    mount.push(shared_ca_bundle);
    mount.push(format!(",target={MOUNT_CA_BUNDLE},readonly"));
    command.arg("--mount");
    command.arg(mount);

    for name in ["NIX_SSL_CERT_FILE", "SSL_CERT_FILE", "GIT_SSL_CAINFO"] {
        command.args(["--env", &format!("{name}={MOUNT_CA_BUNDLE}")]);
    }
}

#[cfg(test)]
mod tests {
    use flox_rust_sdk::flox::test_helpers::flox_instance;
    use flox_rust_sdk::utils::CommandExt;

    use super::*;

    /// Arguments of the proxy command that mention the user's CA certificates,
    /// given the host's `NIX_SSL_CERT_FILE` and `SSL_CERT_FILE`.
    fn ca_cert_args(
        flox: &Flox,
        nix_ssl_cert_file: Option<&str>,
        ssl_cert_file: Option<&str>,
    ) -> Vec<String> {
        let proxy = ContainerizeProxy::new(PathBuf::from("/env"), Runtime::Docker, vec![], None);
        let mut command = Command::new("docker");
        temp_env::with_vars(
            [
                ("NIX_SSL_CERT_FILE", nix_ssl_cert_file),
                ("SSL_CERT_FILE", ssl_cert_file),
            ],
            || proxy.add_runtime_args(&mut command, flox),
        );
        command
            .get_args()
            .map(|arg| arg.to_string_lossy().into_owned())
            .filter(|arg| arg.contains("/flox_ca_bundle.crt"))
            .collect()
    }

    #[test]
    fn user_ca_certs_are_used_in_proxy_container() {
        let (flox, tempdir) = flox_instance();
        let user_certs = tempdir.path().join("corporate.pem");
        fs::write(&user_certs, "corporate CA").unwrap();

        let args = ca_cert_args(&flox, None, user_certs.to_str());

        let copied_certs = flox.temp_dir.join("flox_ca_bundle.crt");
        let expected = vec![
            format!(
                "type=bind,source={},target=/flox_ca_bundle.crt,readonly",
                copied_certs.display()
            ),
            "NIX_SSL_CERT_FILE=/flox_ca_bundle.crt".to_string(),
            "SSL_CERT_FILE=/flox_ca_bundle.crt".to_string(),
            "GIT_SSL_CAINFO=/flox_ca_bundle.crt".to_string(),
        ];
        assert_eq!(args, expected);
        assert_eq!(fs::read_to_string(copied_certs).unwrap(), "corporate CA");
    }

    #[test]
    fn unreadable_user_ca_certs_are_skipped() {
        let (flox, tempdir) = flox_instance();
        let missing = tempdir.path().join("missing.pem");

        assert_eq!(
            ca_cert_args(&flox, None, missing.to_str()),
            Vec::<String>::new()
        );
    }

    #[test]
    fn user_ca_bundle_ignores_flox_default_and_empty_values() {
        let select = |nix_ssl_cert_file: Option<&str>, ssl_cert_file: Option<&str>| {
            user_ca_bundle(
                nix_ssl_cert_file.map(OsString::from),
                ssl_cert_file.map(OsString::from),
            )
        };
        let flox_default = Some(NIXPKGS_CACERT_BUNDLE_CRT);
        let nix = Some(PathBuf::from("/nix.pem"));
        let system = Some(PathBuf::from("/system.pem"));

        assert_eq!(select(None, None), None);
        assert_eq!(select(flox_default, None), None);
        assert_eq!(select(Some(""), Some("")), None);
        assert_eq!(select(None, Some("/system.pem")), system);
        assert_eq!(select(Some(""), Some("/system.pem")), system);
        assert_eq!(select(flox_default, Some("/system.pem")), system);
        assert_eq!(select(Some("/nix.pem"), Some("/system.pem")), nix);
    }

    /// The FloxHub token must never appear in the proxy command's argv or in the
    /// command logged via `command.display()`/`stream_container` — both are
    /// visible in process listings and traces. It belongs only in the child
    /// environment, where `DisplayCommand` redacts it (FLOX_FLOXHUB_TOKEN is in
    /// SENSITIVE_ENV_VARS).
    #[test]
    fn floxhub_token_passed_via_env_not_argv_or_logs() {
        const SECRET: &str = "super-secret-floxhub-jwt";
        let mut command = Command::new("docker");
        add_floxhub_token_env(&mut command, SECRET);

        let args: Vec<String> = command
            .get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        assert!(
            args.iter().all(|a| !a.contains(SECRET)),
            "token leaked into argv (visible in process listings): {args:?}"
        );

        let logged = command.display().to_string();
        assert!(
            !logged.contains(SECRET),
            "token leaked into the logged command: {logged}"
        );

        // The runtime is still told to forward the variable, and the value
        // rides in the child environment.
        assert!(
            args.iter().any(|a| a == FLOXHUB_TOKEN_ENV_VAR),
            "expected '--env {FLOXHUB_TOKEN_ENV_VAR}' to forward the variable: {args:?}"
        );
        let in_env = command.get_envs().any(|(k, v)| {
            k == std::ffi::OsStr::new(FLOXHUB_TOKEN_ENV_VAR)
                && v == Some(std::ffi::OsStr::new(SECRET))
        });
        assert!(in_env, "token not carried in the child environment");
    }
}
