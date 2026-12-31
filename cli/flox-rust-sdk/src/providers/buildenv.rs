use std::collections::{BTreeSet, HashMap};
use std::ffi::OsStr;
use std::fmt::{Display, Write as _};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus, Stdio};
use std::sync::LazyLock;
use std::thread::ScopedJoinHandle;
use std::{env, fmt};

use flox_core::activate::mode::ActivateMode;
use flox_core::canonical_path::CanonicalPath;
use flox_manifest::ManifestError;
use flox_manifest::interfaces::{AsLatestSchema, PackageLookup};
use flox_manifest::lockfile::{
    LockedPackage,
    LockedPackageCatalog,
    LockedPackageFlake,
    LockedPackageStorePath,
    Lockfile,
    PackageToList,
};
use flox_manifest::parsed::Inner;
use flox_manifest::parsed::latest::{ManifestPackageDescriptor, SelectedOutputs};
use flox_manifest::raw::RETIRED_SYSTEM;
use floxhub_client::{CatalogClientTrait, FloxhubClientError, ResolveAuthError, StoreInfo};
use indoc::formatdoc;
use nix_progress::{DownloadProgress, DownloadSummary};
use pollster::FutureExt as _;
use rsevents_extra::Semaphore;
use serde::{Deserialize, Serialize};
use thiserror::Error;
use tracing::{Span, debug, info_span, instrument, trace, warn};
use tracing_indicatif::span_ext::IndicatifSpanExt;
use url::Url;

use super::nix::nix_base_command;
use super::nix_auth::{AuthError, AuthProvider};
use super::vars_order;
use crate::data::System;
use crate::models::nix_plugins::NIX_PLUGINS;
use crate::providers::nix_auth::{catalog_auth_to_envs, store_needs_auth};
use crate::utils::{CommandExt, WireTap};

static BUILDENV_NIX: LazyLock<PathBuf> = LazyLock::new(|| {
    std::env::var("FLOX_BUILDENV_NIX")
        .unwrap_or_else(|_| env!("FLOX_BUILDENV_NIX").to_string())
        .into()
});

/// Returns `true` if `path` is accessible on the local filesystem.
///
/// Uses `metadata()` rather than `Path::exists()` so callers can distinguish
/// "does not exist" from "permission denied" if needed in future — the two are
/// equivalent for Nix store paths owned by the Nix daemon.
fn path_is_present(path: &str) -> bool {
    std::fs::metadata(path).is_ok()
}

/// Scheme and rules-version of the `flox-nixpkgs` proxy fetcher. The proxy wraps
/// the realm's nixpkgs base catalog so evaluation checks (allowUnfree,
/// allowBroken) are controlled by manifest options rather than Nix's built-in
/// guards.
const FLOX_NIXPKGS_SCHEME: &str = "flox-nixpkgs:v0";

/// Build the `flox-nixpkgs` proxy flake ref for a base catalog package's
/// fully-qualified `locked_url`
/// (`https://<host>/<owner>/nixpkgs?rev=<rev>`, as mastered by the realm's
/// catalog server).
///
/// The realm host is carried through as the proxy's `?host=` attribute so the
/// fetch targets the nixpkgs the catalog server actually mastered (e.g. an
/// on-premise fork) rather than defaulting to github.com. Only the host, owner,
/// and rev are needed — the proxy always wraps `<owner>/nixpkgs`.
fn flox_nixpkgs_flake_ref(locked_url: &str, attr_path: &str) -> Result<String, BuildEnvError> {
    let malformed = |detail: &str| {
        BuildEnvError::LockfileContents(format!(
            "Locked package '{attr_path}' is a base catalog package, but its locked url '{locked_url}' {detail}."
        ))
    };

    let url =
        Url::parse(locked_url).map_err(|err| malformed(&format!("is not a valid URL: {err}")))?;
    let host = url.host_str().ok_or_else(|| malformed("has no host"))?;
    // The owner is passed through verbatim. The flox-nixpkgs proxy still
    // constrains it to `flox`/`NixOS`; relaxing that allowlist to arbitrary
    // realm orgs is out of scope for this effort (tracked with SL-007).
    let owner = url
        .path_segments()
        .and_then(|mut segments| segments.find(|segment| !segment.is_empty()))
        .ok_or_else(|| malformed("has no owner path segment"))?;
    let rev = url
        .query_pairs()
        .find(|(key, _)| key == "rev")
        .map(|(_, value)| value.into_owned())
        .ok_or_else(|| malformed("has no 'rev' query parameter"))?;

    // Omit `?host=` for github.com so a public ref stays byte-identical to the
    // pre-host form (`flox-nixpkgs:v0/<owner>/<rev>`). The proxy treats absent
    // and `github.com` hosts identically, but the fetcher cache keys on the
    // `host` attr — so adding `?host=github.com` would miss every existing
    // cache entry and needlessly re-fetch public nixpkgs after an upgrade.
    if host == "github.com" {
        return Ok(format!("{FLOX_NIXPKGS_SCHEME}/{owner}/{rev}"));
    }
    Ok(format!("{FLOX_NIXPKGS_SCHEME}/{owner}/{rev}?host={host}"))
}

/// Name to use in error messages when a package can't be downloaded from
/// `cache.nixos.org` as a fallback for other locations.
const LOCATION_FALLBACK_NAME: &str = "base catalog";

///A collection of failed attempts to download a package from specific sources.
#[derive(Debug, Clone, PartialEq)]
pub struct DownloadAttempts(pub Vec<DownloadAttempt>);

impl Display for DownloadAttempts {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for (i, attempt) in self.0.iter().enumerate() {
            if i > 0 {
                f.write_str("\n\n")?;
            }
            write!(f, "{attempt}")?;
        }
        Ok(())
    }
}

/// A failed attempt to download a package from a specific source.
#[derive(Debug, Clone, PartialEq)]
pub struct DownloadAttempt {
    pub location: String,
    pub error: String,
}

impl Display for DownloadAttempt {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{}:\n{}",
            self.location,
            indent::indent_all_by(2, self.error.trim_end())
        )
    }
}

/// A custom package has been uploaded, but the current user hasn't configured
/// a trusted public key that matches a signature of this package.
#[derive(Debug, Clone)]
pub struct UntrustedPackageError {
    pub install_id: String,
    /// Public keys that the catalog expects the package to be signed by.
    pub expected_keys: Vec<String>,
}

impl Display for UntrustedPackageError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        writeln!(
            f,
            "Package '{}' is not signed by a trusted key.",
            self.install_id
        )?;
        if !self.expected_keys.is_empty() {
            // Nix accepts a signature from any one trusted key.
            writeln!(f, "Trust any key below to use it:")?;
            for key in &self.expected_keys {
                writeln!(f, "  {key}")?;
            }
        }
        write!(
            f,
            "See https://flox.dev/docs/customer/signing-keys/ for more information."
        )
    }
}

impl std::error::Error for UntrustedPackageError {}

/// Locking rejects [RETIRED_SYSTEM] in `options.systems`, so the message
/// doesn't advise adding it.
fn lockfile_missing_current_system_message(system: &str, locked_systems: &[String]) -> String {
    let next_step = if system == RETIRED_SYSTEM {
        format!("Flox no longer supports '{system}', so it can't be added to 'options.systems'.")
    } else {
        format!(
            "Run 'flox upgrade' to re-lock the environment for your system, or add '{system}' to 'options.systems' with 'flox edit'."
        )
    };
    formatdoc! {"
        This environment is not locked for your system ({system}).
        Locked systems: {locked}
        {next_step}",
        locked = locked_systems.join(", "),
    }
}

#[derive(Debug, Error)]
pub enum BuildEnvError {
    #[error("Failed to realize '{install_id}':\n{message}")]
    Realise2 { install_id: String, message: String },

    #[error(transparent)]
    Manifest(#[from] ManifestError),

    /// An error that occurred while composing the environment.
    /// I.e. `nix build` returned with a non-zero exit code.
    /// The error message is the stderr of the `nix build` command.
    // TODO: this requires to capture the stderr of the `nix build` command
    // or essentially "tee" it if we also want to forward the logs to the user.
    // At the moment, the "interesting" logs
    // are emitted by the `realise` portion of the build.
    // So in the interest of initial simplicity
    // we can defer forwarding the nix build logs and capture output with [Command::output].
    #[error("Failed to construct environment: {0}")]
    Build(String),

    #[error(
        "Lockfile is not compatible with the current system\n\
        Supported systems: {0}", systems.join(", "))]
    LockfileIncompatible { systems: Vec<String> },

    #[error(
        "Found a reference cycle in the '[vars]' section: {cycle}.\n\
        Remove one of these references so the variables no longer form a loop."
    )]
    VarsCycle { cycle: String },

    #[error("{}", lockfile_missing_current_system_message(system, locked_systems))]
    LockfileMissingCurrentSystem {
        system: String,
        locked_systems: Vec<String>,
    },

    /// An error that occurred while creating GC roots via `create_gc_root_in`.
    #[error("Failed to link environment: {0}")]
    Link(String),

    /// An error that occurred while calling the client
    #[error("Unexpected error calling the catalog client")]
    CatalogError(#[source] FloxhubClientError),

    /// An error that occurred while accessing the cache
    #[error("Unexpected error accessing cache: {0}")]
    CacheError(String),

    /// An error that occurred while calling nix build.
    #[error("Failed to call 'nix build'")]
    CallNixBuild(#[source] std::io::Error),

    /// An error that occurred while deserializing the output of the `nix build` command.
    #[error("Failed to deserialize 'nix build' output:\n{output}\nError: {err}")]
    ReadOutputs {
        output: String,
        err: serde_json::Error,
    },

    #[error(
        "Can't find download location for package '{0}'.\nYou may not be authenticated or package may have been deleted.\nTry logging in with 'flox auth login'"
    )]
    NoPackageStoreLocation(String),
    #[error("Couldn't download package '{install_id}' from the following locations\n\n{attempts}")]
    BuildPublishedPackage {
        install_id: String,
        attempts: DownloadAttempts,
    },

    /// See [`UntrustedPackageError`].
    #[error(transparent)]
    UntrustedPackage(UntrustedPackageError),

    #[error("authentication error")]
    Auth(#[source] AuthError),

    /// A catalog call during download failed with a 401 that classifies as
    /// "not logged in" or "login expired". The inner [`ResolveAuthError`] message
    /// names `flox auth login` directly; the variant is transparent so callers
    /// see that message rather than an intermediate wrapper.
    #[error(transparent)]
    DownloadAuth(#[from] ResolveAuthError),

    /// An error occurred while performing nix copy
    /// The contained string should be stderr, which may be a bit too much
    /// detail,
    /// but it will allow debugging for now.
    #[error("couldn't download package:\n{0}")]
    NixCopyError(String),

    /// An unhandled condition was encountered in the lockfile.  One example is
    /// a package that is expected to be a base catalog package but the
    /// lockfile appears to be a custom package or vice versa.
    #[error("encountered an error interpreting the lockfile: {0}")]
    LockfileContents(String),

    /// A catch-all error variant for rare situations
    #[error("{0}")]
    Other(String),

    /// Store paths were unavailable after all materialisation retry attempts.
    #[error(
        "Store paths were unavailable after {attempts} materialization attempts.\n\
        This is most likely caused by a concurrent garbage collection run.\n\
        If a garbage collection is in progress, wait for it to finish and retry.\n\
        Missing paths: {paths}"
    )]
    MaterialisationFailed { attempts: usize, paths: String },
}

#[derive(Debug, Clone, Serialize, Deserialize, Eq, PartialEq)]
pub struct BuildEnvOutputs {
    pub dev: BuiltStorePath,
    pub run: BuiltStorePath,
    /// A map of additional built store paths.
    /// These are the runtime environments for each manifest build.
    /// The main consumer of this is [super::build::FloxBuildMk].
    // todo: nest additional built paths for manifest builds
    #[serde(flatten)]
    pub manifest_build_runtimes: HashMap<String, BuiltStorePath>,
}

impl BuildEnvOutputs {
    /// Returns the built environment path for an activation mode.
    pub fn for_mode(self, mode: &ActivateMode) -> BuiltStorePath {
        match mode {
            ActivateMode::Dev => self.dev,
            ActivateMode::Run => self.run,
        }
    }
}

#[derive(
    Debug, Clone, Serialize, Deserialize, PartialEq, Eq, derive_more::Deref, derive_more::AsRef,
)]
pub struct BuiltStorePath(PathBuf);

pub trait BuildEnv {
    fn build(
        &self,
        client: &impl CatalogClientTrait,
        lockfile: &Path,
        service_config_path: Option<PathBuf>,
        out_link_prefix: Option<&Path>,
    ) -> Result<BuildEnvOutputs, BuildEnvError>;
}

pub struct BuildEnvNix<A> {
    auth: A,
}

/// Build the base `nix build` command shared by all store-path operations.
///
/// Enables impure language features, applies the store URL override from
/// `_FLOX_NIX_STORE_URL`, and requests build logs.
fn base_command() -> Command {
    let mut nix_build_command = nix_base_command();
    // allow impure language features such as `builtins.storePath`,
    // and use the auto store (which is used by the preceding `realise` command)
    // TODO: formalize this in a config file,
    // and potentially disable other user configs (allowing specific overrides)
    nix_build_command.args(["--option", "pure-eval", "false"]);
    apply_nix_store_url(&mut nix_build_command);
    // we generally want to see more logs (we can always filter them out)
    nix_build_command.arg("--print-build-logs");

    nix_build_command
}

/// What [run_with_download_progress] keeps while it reads Nix's stderr.
#[derive(Default)]
struct ProgressTap {
    progress: DownloadProgress,
    /// The summary last shown on the spinner.
    shown: Option<DownloadSummary>,
    /// The human readable part of stderr.
    stderr: String,
}

/// Run a `nix` command that substitutes `store_paths` and show how much has
/// been downloaded as the message of `span`'s spinner.
///
/// This appends [nix_progress::LOG_FORMAT_ARGS], which the progress parser
/// needs, then `--` and the `store_paths`. Callers add every other option to
/// `cmd` and must not end options with `--` themselves.
///
/// stderr is read on a separate thread by a [WireTap] that decodes it lossily
/// and keeps reading until the pipe closes or fails, so the child is always
/// waited on.
/// Returns the exit status and the human readable part of stderr.
fn run_with_download_progress<I, S>(
    cmd: &mut Command,
    store_paths: I,
    span: &Span,
) -> Result<(ExitStatus, String), BuildEnvError>
where
    I: IntoIterator<Item = S>,
    S: AsRef<OsStr>,
{
    cmd.args(nix_progress::LOG_FORMAT_ARGS)
        .arg("--")
        .args(store_paths);

    let mut child = cmd
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(BuildEnvError::CallNixBuild)?;
    let stderr_pipe = child.stderr.take().expect("stderr is piped");

    let span = span.clone();
    let tap = WireTap::tap_lines_with_context(
        stderr_pipe,
        ProgressTap::default(),
        move |state: &mut ProgressTap, line| {
            if let Some(text) = state.progress.ingest(line) {
                writeln!(state.stderr, "{text}").expect("Error writing line");
            }
            let summary = state.progress.summary();
            if state.shown.as_ref() != Some(&summary) {
                span.pb_set_message(&summary.to_string());
                state.shown = Some(summary);
            }
        },
    );

    let ProgressTap { stderr, .. } = tap.wait();
    let status = child.wait().map_err(BuildEnvError::CallNixBuild)?;
    Ok((status, stderr))
}

/// Fetch the given store paths via `nix build`, downloading from configured
/// substituters or building from source if needed.
///
/// When `out_link` is `Some(prefix)`, passes `--out-link <prefix>` so the
/// downloaded paths are registered as GC roots under that prefix.
/// When `out_link` is `None`, passes `--no-link` instead.
///
/// Returns `true` if all paths were fetched successfully, `false` otherwise.
pub fn substitute_store_paths(
    paths: impl IntoIterator<Item = impl AsRef<OsStr>>,
    out_link: Option<&Path>,
) -> Result<bool, BuildEnvError> {
    let paths: Vec<_> = paths.into_iter().collect();

    let mut cmd = base_command();
    cmd.arg("build");
    match out_link {
        Some(prefix) => {
            cmd.arg("--out-link").arg(prefix);
        },
        None => {
            cmd.arg("--no-link");
        },
    }
    cmd.arg("--").args(paths);

    debug!(cmd=%cmd.display(), "trying to fetch store paths");

    let output = cmd.output().map_err(BuildEnvError::CallNixBuild)?;
    let success = output.status.success();
    if !success {
        debug!(
            stderr = %String::from_utf8_lossy(&output.stderr),
            "store path fetch failed"
        );
    }
    Ok(success)
}

/// Build a catalog package from source when the binary cache does not have it.
///
/// Constructs the `flox-nixpkgs` flake installable from `locked_url` and
/// `attr_path`, then invokes `nix build` with the Nix plugins that allow
/// unfree and broken packages.
///
/// When `gc_root_prefix` is `Some(p)`, passes `--out-link <p>` so the build
/// output is registered as a GC root. When `None`, passes `--no-link`.
///
/// Returns `Err(BuildEnvError::Realise2)` if the build fails.
pub fn build_catalog_pkg_from_source(
    locked_url: &str,
    attr_path: &str,
    system: &str,
    unfree: Option<bool>,
    broken: Option<bool>,
    gc_root_prefix: Option<&Path>,
) -> Result<(), BuildEnvError> {
    // Route the base catalog package through the flox-nixpkgs proxy fetcher so
    // evaluation checks (allowUnfree, allowBroken) are controlled by manifest
    // options rather than Nix's built-in guards. The realm host from the locked
    // URL is carried through so the fetch targets the nixpkgs the catalog server
    // mastered, not a hardcoded github.com.
    let flake_ref = flox_nixpkgs_flake_ref(locked_url, attr_path)?;

    // Build all outputs (^*) from legacyPackages.<system>.<attr_path>.
    let installable = format!("{flake_ref}#legacyPackages.{system}.{attr_path}^*");

    let reason = match (unfree, broken) {
        (Some(true), _) => " (unfree license)",
        (_, Some(true)) => " (upstream build marked as broken)",
        _ => "",
    };

    let _span = info_span!(
        "build_catalog_pkg_from_source",
        progress = format!("Building '{attr_path}' from source{reason}"),
        print_when_non_interactive = true
    )
    .entered();

    let mut cmd = base_command();
    cmd.args(["--option", "extra-plugin-files", &*NIX_PLUGINS]);
    cmd.arg("build");
    cmd.arg("--no-write-lock-file");
    cmd.arg("--no-update-lock-file");
    cmd.args(["--option", "pure-eval", "true"]);
    match gc_root_prefix {
        Some(prefix) => {
            cmd.arg("--out-link").arg(prefix);
        },
        None => {
            cmd.arg("--no-link");
        },
    }
    cmd.arg(&installable);

    debug!(%installable, cmd=%cmd.display(), "building catalog package from source");

    let output = cmd.output().map_err(BuildEnvError::CallNixBuild)?;
    if output.status.success() {
        return Ok(());
    }
    Err(BuildEnvError::Realise2 {
        install_id: attr_path.to_string(),
        message: String::from_utf8_lossy(&output.stderr).to_string(),
    })
}

/// The caller's FloxHub credential state when downloading a custom catalog
/// package.
///
/// The `/store` endpoint downgrades an expired token to anonymous and returns
/// the same empty response as a missing token, so an empty store-info response
/// cannot distinguish the two. The expiry is knowable locally, so the caller
/// computes this state and passes it in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DownloadAuthState {
    /// No credential is present: the user is logged out.
    NoToken,
    /// A credential is present but its locally-known expiry has passed.
    Expired,
    /// A present credential whose expiry, if any, has not passed.
    Valid,
}

/// Build the error for a custom catalog package whose store-info response
/// carried no download location.
///
/// An empty response is the expected signal for a logged-out or expired user
/// — the `/store` endpoint serves anonymous and expired requests the same
/// empty response — so those get an auth prompt. A valid-credential user
/// reaching here means the package is genuinely absent. This mirrors how
/// `classify_unauthorized_resolve` renders a 401 from `/resolve`, where the
/// endpoint does distinguish the states.
fn empty_store_locations_error(auth_state: DownloadAuthState, install_id: &str) -> BuildEnvError {
    match auth_state {
        DownloadAuthState::NoToken => BuildEnvError::DownloadAuth(ResolveAuthError::Required {
            detail: format!(
                "Authentication is required to download custom package '{install_id}'."
            ),
        }),
        DownloadAuthState::Expired => BuildEnvError::DownloadAuth(ResolveAuthError::Expired),
        DownloadAuthState::Valid => BuildEnvError::NoPackageStoreLocation(install_id.to_string()),
    }
}

/// Schemes permitted for a catalog-supplied store-location URL before it is
/// handed to `nix copy --from`. The catalog server chooses this URL, so it is
/// outside the user's control; restrict it to the remote binary-cache
/// transports flox actually serves and reject local/exotic transports (`file`,
/// `ssh`, `ssh-ng`, …) that have no legitimate role in a download location but
/// can be abused to read local files or open outbound connections to
/// attacker-named hosts.
///
/// This restricts the *scheme* only, not the host, so an `http`/`https` URL
/// aimed at an internal address is still reachable. Host-level pinning is a
/// deliberate follow-up: it needs the realm's configured catalog host and must
/// not break on-prem private-range caches. Scheme restriction is the
/// non-breaking first line of defence.
const ALLOWED_STORE_LOCATION_SCHEMES: &[&str] = &["https", "http", "s3"];

/// The non-URL sentinel meaning "the local nix daemon store"; it is not a
/// parseable URL and is passed through to `nix copy --from` as-is.
const DAEMON_STORE_SENTINEL: &str = "daemon";

/// Nix store query parameters that override transport endpoints, local TLS/NAR
/// paths, AWS credential profiles, or signature trust when supplied by a
/// server-controlled store URL.
const DISALLOWED_STORE_QUERY_PARAMS: &[&str] = &[
    "endpoint",
    "scheme",
    "local-nar-cache",
    "tls-certificate",
    "tls-private-key",
    "trusted",
    "profile",
    "secret-key",
];

/// Validate and normalize a catalog-supplied store-location URL before it
/// reaches `store_needs_auth` or `nix copy --from`.
///
/// Rejects raw control characters and whitespace (so `Url::parse` cannot
/// silently strip leading/trailing C0 controls or interior tabs/newlines),
/// enforces [`ALLOWED_STORE_LOCATION_SCHEMES`] (or the exact `daemon`
/// sentinel), requires a host, rejects userinfo and `#fragment`, and blocks
/// dangerous Nix store query parameters. Returns the canonical normalized URL
/// string (`Url::as_str()`).
fn validate_store_location_url(url: &str) -> Result<String, String> {
    if url.bytes().any(|b| b <= 0x20 || b == 0x7f) {
        return Err("contains whitespace or control characters".to_string());
    }
    if url == DAEMON_STORE_SENTINEL {
        return Ok(DAEMON_STORE_SENTINEL.to_string());
    }
    let parsed = Url::parse(url).map_err(|e| format!("not a valid URL ({e})"))?;
    let scheme = parsed.scheme();
    if !ALLOWED_STORE_LOCATION_SCHEMES.contains(&scheme) {
        return Err(format!(
            "scheme '{scheme}' is not allowed (allowed: {}, or '{DAEMON_STORE_SENTINEL}')",
            ALLOWED_STORE_LOCATION_SCHEMES.join(", ")
        ));
    }
    if !parsed.has_host() {
        return Err("must include a host".to_string());
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err("must not contain userinfo".to_string());
    }
    if parsed.fragment().is_some() {
        return Err("must not contain a fragment".to_string());
    }
    for (param, _) in parsed.query_pairs() {
        let normalized_param = param.to_ascii_lowercase();
        if DISALLOWED_STORE_QUERY_PARAMS.contains(&normalized_param.as_str()) {
            return Err(format!("query parameter '{param}' is not allowed"));
        }
    }
    Ok(parsed.as_str().to_string())
}

/// Download store paths from custom catalog store locations.
///
/// Tries each `StoreInfo` location for the given store paths in order.
/// Publisher auth (AWS env vars) is used when a location carries `auth`;
/// FloxHub netrc auth is used when the URL needs auth and no publisher
/// auth is present. Falls back to the base substituters (cache.nixos.org)
/// if all custom locations fail — some custom packages are unmodified
/// nixpkgs re-uploads that are available there.
///
/// # Parameters
/// - `install_id`: install ID used in error messages (e.g. `"mycat/vim"`)
/// - `attr_path`: attribute path used in span labels (e.g. `"vim"`)
/// - `auth_state`: the caller's FloxHub credential state, used to tell apart
///   an empty store-info response caused by being logged out (prompt to log
///   in), one caused by an expired login (prompt to re-authenticate), and a
///   genuinely absent package for a logged-in user
/// - `maybe_netrc_path`: path to a temporary netrc file for FloxHub token
///   auth; `None` when the user is not authenticated
///
/// # Concurrency
/// This function issues one `nix copy` per location attempt with no internal
/// concurrency limit. Callers that invoke it in parallel loops must provide
/// their own concurrency guard (e.g. a `Semaphore`).
pub fn copy_from_custom_catalog_locations(
    store_paths: &[String],
    install_id: &str,
    attr_path: &str,
    store_locations: &HashMap<String, Vec<StoreInfo>>,
    auth_state: DownloadAuthState,
    maybe_netrc_path: Option<&Path>,
) -> Result<(), BuildEnvError> {
    copy_from_custom_catalog_locations_with(
        store_paths,
        install_id,
        attr_path,
        store_locations,
        auth_state,
        maybe_netrc_path,
        |cmd| cmd.output(),
        |paths| {
            substitute_store_paths(paths, None)
                .map_err(|e| BuildEnvError::NixCopyError(e.to_string()))
        },
    )
}

#[allow(clippy::too_many_arguments)]
fn copy_from_custom_catalog_locations_with(
    store_paths: &[String],
    install_id: &str,
    attr_path: &str,
    store_locations: &HashMap<String, Vec<StoreInfo>>,
    auth_state: DownloadAuthState,
    maybe_netrc_path: Option<&Path>,
    mut run_command: impl FnMut(&mut Command) -> Result<std::process::Output, std::io::Error>,
    mut substitute: impl FnMut(&[String]) -> Result<bool, BuildEnvError>,
) -> Result<(), BuildEnvError> {
    // The way the data structures are written it's possible to have
    // different package outputs come from different store locations. That's
    // not *really* possible though, so we're going to grab the store
    // locations for an arbitrary output and ASSUME that they're
    // representative for all outputs.
    let first_path = store_paths.first().ok_or_else(|| {
        BuildEnvError::NixCopyError(format!("no store paths provided for '{install_id}'"))
    })?;

    let locations = store_locations
        .get(first_path)
        .ok_or_else(|| empty_store_locations_error(auth_state, install_id))?;

    let span = info_span!(
        "substitute custom catalog package",
        progress = format!("Downloading '{attr_path}'")
    );
    let _span_guard = span.enter();

    let mut auth_error: Option<BuildEnvError> = None;
    let mut download_attempts = DownloadAttempts(vec![]);
    let mut any_location_succeeded = false;

    // TODO: check whether all store_paths already exist in the local Nix store
    // before starting the copy loop, to avoid nix copy subprocess overhead on
    // repeated activations where packages are already downloaded.
    for location in locations {
        let location_url = match &location.url {
            Some(url) => url,
            None => {
                return Err(BuildEnvError::NixCopyError(format!(
                    "missing store location URL for package '{install_id}'"
                )));
            },
        };
        // The store-location URL is chosen by the catalog server, not the user,
        // and is handed straight to `nix copy --from`. Reject transports that
        // have no legitimate role in a remote download location (e.g. `file`,
        // `ssh`) before they reach the subprocess. A rejected location is
        // skipped rather than fatal, so a legitimate later location (or the
        // public-cache fallback) can still satisfy the download.
        let normalized_url = match validate_store_location_url(location_url) {
            Ok(url) => url,
            Err(reason) => {
                download_attempts.0.push(DownloadAttempt {
                    location: location_url.clone(),
                    error: format!("rejected store location URL: {reason}"),
                });
                debug!(%attr_path, %location_url, %reason, "skipping disallowed store location URL");
                continue;
            },
        };
        let mut copy_command = nix_base_command();
        copy_command.arg("copy");
        // auth.is_some() corresponds to Publisher store type
        // auth.is_none() corresponds to NixCopy
        // TODO: this is turning into spaghetti and would be good to refactor,
        // but this code isn't very stable so hold off for now.
        if let Some(auth) = &location.auth {
            copy_command.envs(catalog_auth_to_envs(auth).map_err(BuildEnvError::Auth)?);
        } else {
            // We don't need a floxhub token for the NixOS public cache
            if store_needs_auth(&normalized_url) {
                if let Some(ref netrc_path) = maybe_netrc_path {
                    copy_command.arg("--netrc-file").arg(netrc_path);
                } else if auth_state == DownloadAuthState::NoToken {
                    // No netrc file and no credential: the user is logged out.
                    // An expired token still writes a netrc (the secret is
                    // present), so it takes the branch above, not this one;
                    // its empty-locations case is handled before the loop.
                    return Err(BuildEnvError::DownloadAuth(ResolveAuthError::Required {
                        detail: "Authentication is required to download this package.".to_string(),
                    }));
                }
            }
        }
        copy_command.arg("--from").arg(&normalized_url);
        copy_command.arg("--");
        for sp in store_paths {
            copy_command.arg(sp);
        }
        // Log at trace: the command includes --netrc-file <path> when netrc
        // auth is used; the path points to a temp file containing the token.
        trace!(cmd=%copy_command.display(), "trying to copy published package");
        let output =
            run_command(&mut copy_command).map_err(|e| BuildEnvError::CacheError(e.to_string()))?;

        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            if stderr.contains("because it lacks a signature by a trusted key") {
                return Err(BuildEnvError::UntrustedPackage(UntrustedPackageError {
                    install_id: install_id.to_string(),
                    expected_keys: location.public_keys.clone().unwrap_or_default(),
                }));
            }
            // We're expecting errors for netrc type auth, but not for
            // catalog provided auth.
            if location.auth.is_some() {
                auth_error = Some(BuildEnvError::NixCopyError(stderr.to_string()));
            }
            download_attempts.0.push(DownloadAttempt {
                location: normalized_url.clone(),
                error: stderr.to_string(),
            });
            debug!(%attr_path, location_url = %normalized_url, %stderr, "failed to copy custom package from store");
        } else {
            debug!(%attr_path, location_url = %normalized_url, "successfully copied custom package from store");
            any_location_succeeded = true;
            break;
        }
    }

    // Consider the package not found if (1) we never had any locations to
    // download from in the first place, or (2) we did have locations to
    // download from and we failed to find the package in any of them.
    let not_found_in_custom_catalogs = locations.is_empty() || !any_location_succeeded;

    // Some custom packages are just re-uploads of stuff in nixpkgs with
    // no modifications, so the package may be found in `cache.nixos.org`.
    // Fall back to attempting to download from the NixOS cache.
    if not_found_in_custom_catalogs {
        let ok = substitute(store_paths)?;
        if !ok {
            if locations.is_empty() {
                // No download locations were returned and the public cache also
                // has no copy. A logged-out or expired user reaching here is the
                // expected signal (the server returns an empty list for both),
                // so prompt for login; a valid-credential user means the package
                // is genuinely absent.
                return Err(empty_store_locations_error(auth_state, install_id));
            }
            download_attempts.0.push(DownloadAttempt {
                location: LOCATION_FALLBACK_NAME.to_string(),
                error: "substitution from base catalog failed".to_string(),
            });
            return Err(BuildEnvError::BuildPublishedPackage {
                install_id: install_id.to_string(),
                attempts: download_attempts,
            });
        }
    }

    // If a publisher-auth location failed but a later location succeeded (or
    // the public-cache fallback succeeded), auth_error is set but the download
    // completed. Return Ok — the caller has its store paths.
    let _ = auth_error;
    Ok(())
}

impl<A> BuildEnvNix<A>
where
    A: AuthProvider,
{
    pub fn new(auth: A) -> BuildEnvNix<A> {
        BuildEnvNix { auth }
    }

    /// Realise all store paths of packages that are installed to the environment,
    /// for the given system.
    /// This goes through all packages in the lockfile and realises them with
    /// the appropriate method for the package type.
    ///
    /// See the individual realisation functions for more details.
    fn realise_lockfile(
        &self,
        client: &impl CatalogClientTrait,
        lockfile: &Lockfile,
        system: &System,
    ) -> Result<(), BuildEnvError> {
        let mut base_catalog_pkgs = vec![];
        let mut custom_catalog_pkgs = vec![];
        let mut flake_pkgs = vec![];
        let mut store_path_pkgs = vec![];

        let complete_migrated_manifest = lockfile.migrated_manifest()?;
        let manifest = complete_migrated_manifest.as_latest_schema();

        for package in lockfile.packages.iter() {
            if package.system() != system {
                continue;
            }

            // Look up the package entry in the manifest using the install_id
            let install_id = package.install_id();
            let manifest_package =
                manifest.pkg_descriptor_with_id(install_id).ok_or_else(|| {
                    BuildEnvError::LockfileContents(format!(
                        "Could not find package with install_id '{install_id}' in manifest"
                    ))
                })?;

            match package {
                LockedPackage::Catalog(pkg) => {
                    if manifest_package.is_from_custom_catalog() {
                        custom_catalog_pkgs.push(pkg);
                    } else {
                        base_catalog_pkgs.push(pkg);
                    }
                },
                LockedPackage::Flake(pkg) => flake_pkgs.push(pkg),
                LockedPackage::StorePath(pkg) => store_path_pkgs.push(pkg),
            }
        }

        let max_parallel_downloads: Option<u16> = std::env::var("FLOX_MAX_PARALLEL_DOWNLOADS")
            .ok()
            .and_then(|value| value.parse::<u16>().ok());
        let semaphore = if let Some(max_par) = max_parallel_downloads {
            Semaphore::new(max_par, max_par)
        } else {
            Semaphore::new(20, 20)
        };

        let span = Span::current();

        // Only query store info if we have custom catalog packages and they
        // aren't already on the system.
        let all_custom_pkg_store_paths = custom_catalog_pkgs
            .iter()
            .flat_map(|pkg| pkg.outputs.values().map(|sp| sp.to_string()))
            .collect::<Vec<_>>();
        let all_custom_catalog_packages_valid = all_custom_pkg_store_paths
            .iter()
            .all(|sp| path_is_present(sp.as_str()));
        let store_locations = if all_custom_catalog_packages_valid {
            None
        } else {
            let store_locations = client
                .get_store_info(all_custom_pkg_store_paths)
                .block_on()
                .map_err(BuildEnvError::CatalogError)?;
            Some(store_locations)
        };

        // We optimistically try to create a netrc file but don't bail on error
        // in case the user doesn't need it. The `auth_state` captures whether
        // the user is logged out, expired, or valid, so the download helper can
        // tell apart the empty store-info responses the server returns for all
        // three. We're doing this weird dance because the thread-safety
        // (specifically, the lack of it) of the auth provider makes it a real
        // pain to pass it into other threads. It makes life *much* easier to do
        // some of this ahead of time.
        let auth_state = if !self.auth.has_credential() {
            DownloadAuthState::NoToken
        } else if self.auth.is_expired() {
            DownloadAuthState::Expired
        } else {
            DownloadAuthState::Valid
        };
        // Hold the TempPath alive for the duration of the build; dropping it
        // would delete the underlying file before nix copy can read it.
        let netrc_guard = self.auth.try_create_netrc();
        let borrowed_netrc_path: Option<&Path> = netrc_guard.as_deref();

        std::thread::scope(|s| {
            let mut thread_handles = vec![];

            // Substitute all base catalog and store path packages in a single
            // batched nix build invocation, running in parallel with any custom
            // catalog downloads below.
            let batch_handle = s.spawn(|| {
                Self::realise_base_and_store_batch(
                    &base_catalog_pkgs,
                    &store_path_pkgs,
                    span.clone(),
                    &semaphore,
                )
            });
            thread_handles.push(batch_handle);

            // Custom catalog packages run in parallel with the batch above.
            if let Some(ref store_locations) = store_locations {
                for pkg in custom_catalog_pkgs.iter() {
                    // Check if we already have the store paths for this package via stat().
                    if pkg.outputs.values().all(|p| path_is_present(p.as_str())) {
                        continue;
                    }
                    let handle = s.spawn(|| {
                        Self::realise_single_custom_catalog_pkg(
                            pkg,
                            store_locations,
                            auth_state,
                            borrowed_netrc_path,
                            span.clone(),
                            &semaphore,
                        )
                    });
                    thread_handles.push(handle);
                }
            }

            join_realise_results(thread_handles)
        })?;

        // Intentionally build flakes one at a time. We're not worried about
        // slowing down the build by oversubscribing the CPU so much as we're
        // worried about potentially running out of memory if we end up building
        // multiple things from source at a single time.
        for flake in flake_pkgs.iter() {
            Self::realise_flake(flake)?;
        }

        Ok(())
    }

    /// Tries to substitute a single custom catalog package given store info
    /// locations that have been looked up ahead of time.
    ///
    /// Some store info locations will require authentication, but the store
    /// paths for this package may be available at a different location that
    /// doesn't require authentication, so we authenticate lazily as that may
    /// fail.
    ///
    /// It's also possible that a user has simply published an unmodified
    /// package that exists in nixpkgs. To cover that case there is a fallback
    /// that will attempt to substitute from cache.nixos.org if substituting
    /// from the provided store info locations fails.
    ///
    /// Delegates to `copy_from_custom_catalog_locations`; adds the semaphore
    /// guard and parent-span context needed for concurrent environment builds.
    fn realise_single_custom_catalog_pkg(
        locked_pkg: &LockedPackageCatalog,
        store_locations: &HashMap<String, Vec<StoreInfo>>,
        auth_state: DownloadAuthState,
        maybe_netrc_path: Option<&Path>,
        parent_span: Span,
        semaphore: &Semaphore,
    ) -> Result<(), BuildEnvError> {
        let _sem_guard = semaphore.wait();
        // Enter parent span so the child span in copy_from_custom_catalog_locations
        // inherits the correct tracing hierarchy.
        let _parent_guard = parent_span.enter();
        let store_paths: Vec<String> = locked_pkg.outputs.values().cloned().collect();
        copy_from_custom_catalog_locations(
            &store_paths,
            &locked_pkg.install_id,
            &locked_pkg.attr_path,
            store_locations,
            auth_state,
            maybe_netrc_path,
        )
    }

    /// Substitute all base catalog and store path packages in a single
    /// `nix build --no-link --keep-going` invocation.
    ///
    /// `--keep-going` ensures that as many paths as possible are fetched even
    /// when some are unavailable, so the per-package fallback below only needs
    /// to handle packages that genuinely failed. On partial failure the
    /// fallback runs per-package to surface accurate `Realise2` errors with
    /// install IDs and messages.
    fn realise_base_and_store_batch(
        base_catalog_pkgs: &[&LockedPackageCatalog],
        store_path_pkgs: &[&LockedPackageStorePath],
        span: Span,
        semaphore: &Semaphore,
    ) -> Result<(), BuildEnvError> {
        let missing: Vec<String> = base_catalog_pkgs
            .iter()
            .flat_map(|pkg| pkg.outputs.values())
            .chain(store_path_pkgs.iter().map(|pkg| &pkg.store_path))
            .filter(|p| !path_is_present(p.as_str()))
            .cloned()
            .collect();

        if missing.is_empty() {
            return Ok(());
        }

        debug!(count = missing.len(), "substituting store paths in batch");

        let mut cmd = base_command();
        cmd.arg("build").arg("--no-link").arg("--keep-going");

        // Acquire one semaphore slot for the batch subprocess, consistent with
        // the per-package helpers. The slot is released before the per-package
        // fallback below so fallback calls can each acquire their own slot.
        let (status, stderr) = {
            let _guard = semaphore.wait();
            let download_span = info_span!(
                parent: span.clone(),
                "substitute packages",
                progress = "Downloading packages"
            );
            download_span
                .in_scope(|| run_with_download_progress(&mut cmd, &missing, &download_span))?
        };
        if status.success() {
            return Ok(());
        }

        debug!(
            %stderr,
            "batch substitution partially failed, falling back to per-package for error reporting"
        );

        // Per-package fallback: only process packages whose paths are still
        // missing after the batch attempt. Collect all errors rather than
        // short-circuiting on the first failure so every broken package is
        // attempted and logged.
        let mut errors: Vec<BuildEnvError> = Vec::new();
        for pkg in base_catalog_pkgs {
            if pkg.outputs.values().all(|p| path_is_present(p.as_str())) {
                continue;
            }
            if let Err(e) = Self::realise_single_base_catalog_pkg(pkg, span.clone(), semaphore) {
                errors.push(e);
            }
        }
        for pkg in store_path_pkgs {
            if path_is_present(pkg.store_path.as_str()) {
                continue;
            }
            if let Err(e) = Self::realise_single_store_path(pkg, span.clone(), semaphore) {
                errors.push(e);
            }
        }

        match errors.len() {
            0 => Ok(()),
            1 => Err(errors.into_iter().next().unwrap()),
            n => {
                for e in &errors {
                    debug!(error = %e, "per-package realization failed");
                }
                Err(BuildEnvError::Other(format!(
                    "{n} packages failed to realize; first error: {}",
                    errors[0]
                )))
            },
        }
    }

    /// Tries to substitute a single base catalog package, assuming that we have
    /// its metadata, but that the binary lives in the upstream Nix cache
    /// (e.g cache.nixos.org).
    fn realise_single_base_catalog_pkg(
        locked_pkg: &LockedPackageCatalog,
        span: Span,
        semaphore: &Semaphore,
    ) -> Result<(), BuildEnvError> {
        // Fast path: all outputs already present on disk.  Stat checks are
        // cheap and don't need concurrency limiting, so check before acquiring
        // a semaphore slot.
        if locked_pkg
            .outputs
            .values()
            .all(|p| path_is_present(p.as_str()))
        {
            return Ok(());
        }

        let _guard = semaphore.wait();

        // Attempt to download the store paths associated with the package outputs.
        let all_valid_after_build_or_substitution = {
            let span = info_span!(
                parent: span.clone(),
                "substitute catalog package",
                progress = format!("Downloading '{}'", locked_pkg.attr_path)
            );
            span.in_scope(|| Self::try_substitute_store_paths(locked_pkg.outputs.values()))?
        };

        // If all store paths are valid after substitution, we can return early.
        if all_valid_after_build_or_substitution {
            return Ok(());
        }

        // If we get here it means we need to build a package from source.
        // Delegate to the shared function so buildenv and `flox run` stay in sync.
        build_catalog_pkg_from_source(
            &locked_pkg.locked_url,
            &locked_pkg.attr_path,
            &locked_pkg.system,
            locked_pkg.unfree,
            locked_pkg.broken,
            None, // buildenv manages its own GC roots; use --no-link here
        )
    }

    /// Realise a package from a flake.
    /// [LockedPackageFlake] is a locked package from a flake installable.
    /// The package is realised by checking if the store paths are valid,
    /// and otherwise building the package to create valid store paths.
    /// Packages are built by optimistically joining the flake url and attr path,
    /// which has been previously evaluated successfully during locking,
    /// and building the package with essentially `nix build <flake-url>#<attr-path>^*`.
    /// We set `--option pure-eval true` to avoid improve reproducibility,
    /// and allow the use of the eval-cache to avoid costly re-evaluations.
    ///
    /// Note: an earlier version of this function performed a second stat check
    /// after a successful build to detect the "became valid in the meantime" case.
    /// That check is now provided by the outer [`materialise_with_retry`] loop,
    /// which re-stats all expected paths before calling `buildenv.nix`.
    #[instrument(skip_all, fields(progress = format!("Realizing flake package '{}'", locked.install_id)))]
    fn realise_flake(locked: &LockedPackageFlake) -> Result<(), BuildEnvError> {
        // Fast path: all outputs already present on disk.
        if locked
            .locked_installable
            .outputs
            .values()
            .all(|p| path_is_present(p.as_str()))
        {
            return Ok(());
        }

        let mut nix_build_command = base_command();

        // naïve url construction
        let installable = {
            let locked_url = &locked.locked_installable.locked_url;
            let attr_path = &locked.locked_installable.locked_flake_attr_path;

            format!("{}#{}^*", locked_url, attr_path)
        };

        let _span = info_span!(
            "build flake package",
            progress = format!("Building '{installable}'")
        )
        .entered();

        nix_build_command.arg("build");
        nix_build_command.arg("--no-write-lock-file");
        nix_build_command.arg("--no-update-lock-file");
        nix_build_command.args(["--option", "pure-eval", "true"]);
        nix_build_command.arg("--no-link");
        nix_build_command.arg("--");
        nix_build_command.arg(&installable);

        debug!(%installable, cmd=%nix_build_command.display(), "building flake package:");

        let output = nix_build_command
            .output()
            .map_err(BuildEnvError::CallNixBuild)?;

        if !output.status.success() {
            return Err(BuildEnvError::Realise2 {
                install_id: locked.install_id.clone(),
                message: String::from_utf8_lossy(&output.stderr).to_string(),
            });
        }

        Ok(())
    }

    /// Realise a package from a store path.
    /// [LockedPackageStorePath] is a locked package from a store path.
    /// The package is realised by checking if the store paths are valid,
    /// if the store path is not valid (and the store lacks the ability to reproduce it),
    /// This function will return an error.
    fn realise_single_store_path(
        locked: &LockedPackageStorePath,
        parent_span: Span,
        semaphore: &Semaphore,
    ) -> Result<(), BuildEnvError> {
        // Fast path: already present on disk.  Stat checks are cheap and
        // don't need concurrency limiting, so check before acquiring a
        // semaphore slot.
        if path_is_present(locked.store_path.as_str()) {
            return Ok(());
        }

        let _guard = semaphore.wait();

        let valid = {
            let span = info_span!(
                parent: parent_span.clone(),
                "substitute store path",
                progress = format!("Downloading '{}'", locked.store_path)
            );
            span.in_scope(|| Self::try_substitute_store_paths([&locked.store_path]))?
        };

        if !valid {
            return Err(BuildEnvError::Realise2 {
                install_id: locked.install_id.clone(),
                message: format!("'{}' is not available", locked.store_path),
            });
        }
        Ok(())
    }

    /// Fetch the given store paths via `nix build --no-link`, which will
    /// download from configured substituters or build from source if needed.
    ///
    /// Returns `true` if all paths were fetched successfully, `false`
    /// otherwise.
    fn try_substitute_store_paths(
        paths: impl IntoIterator<Item = impl AsRef<OsStr>>,
    ) -> Result<bool, BuildEnvError> {
        substitute_store_paths(paths, None)
    }

    /// Build the environment by evaluating and building
    /// the `buildenv.nix` expression.
    ///
    /// The `buildenv.nix` reads the lockfile and composes
    /// an environment derivation, with outputs for the `dev` and `run` modes,
    /// as well as additional outputs for each manifest build.
    /// Note that the `buildenv.nix` expression **does not** build any of the packages!
    /// Instead it will exclusively use the store paths of the packages,
    /// that have been realised via [Self::realise_lockfile].
    /// At the moment it is required that both `buildenv.nix`
    /// and [Self::realise_lockfile], realise the same packages and outputs consistently.
    /// Future improvements will allow to pass the store paths explicitly
    /// to the `buildenv.nix` expression.
    fn call_buildenv_nix(
        &self,
        lockfile_path: &Path,
        service_config_path: Option<PathBuf>,
        vars_order: &[String],
        out_link_prefix: Option<&Path>,
    ) -> Result<BuildEnvOutputs, BuildEnvError> {
        let mut nix_build_command = base_command();
        nix_build_command.args(["build", "--offline", "--json"]);
        if let Some(prefix) = out_link_prefix {
            nix_build_command.arg("--out-link").arg(prefix);
        } else {
            nix_build_command.arg("--no-link");
        }
        nix_build_command.arg("--file").arg(&*BUILDENV_NIX);
        nix_build_command
            .arg("--argstr")
            .arg("manifestLock")
            .arg(lockfile_path);
        nix_build_command
            .arg("--argstr")
            .arg("varsOrder")
            .arg(serde_json::to_string(vars_order).expect("var names serialize to JSON"));
        if let Some(service_config_path) = &service_config_path {
            nix_build_command
                .arg("--argstr")
                .arg("serviceConfigYaml")
                .arg(service_config_path);
        }
        debug!(cmd=%nix_build_command.display(), "building environment");

        let output = nix_build_command
            .output()
            .map_err(BuildEnvError::CallNixBuild)?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            return Err(BuildEnvError::Build(stderr.to_string()));
        }
        // defined inline as an implementation detail
        #[derive(Debug, Clone, Deserialize)]
        struct BuildEnvResultRaw {
            outputs: BuildEnvOutputs,
        }
        let build_env_result: Result<[BuildEnvResultRaw; 1], _> =
            serde_json::from_slice(&output.stdout).map_err(|err| BuildEnvError::ReadOutputs {
                output: String::from_utf8_lossy(&output.stdout).to_string(),
                err,
            });

        if let Ok([build_env_result]) = build_env_result {
            let outputs = build_env_result.outputs;
            remove_build_output_symlinks(out_link_prefix, &outputs);
            return Ok(outputs);
        }

        // Preexisting store paths produced by the build may have been (partially) swept away.
        // In that case the above `nix build` only documents the _new_ outputs.
        // A second build with the same arguments will be fully substituted and contain all outputs.
        //
        // We only try this once because the window for paths to disappear between the last build
        // and this one is particularly short, incorrect output is now reliably wrong
        // and should be propagated up.
        //
        // Note: this inner retry handles only the JSON-output-parse case (partially-swept
        // preexisting paths producing incomplete output). GC-race retries at the materialisation
        // level are handled by `materialise_with_retry` — do not consolidate these two loops.
        debug!(err=%build_env_result.unwrap_err(), "failed to deserialize output, retrying once");
        debug!(cmd=%nix_build_command.display(), "building environment");

        let output = nix_build_command
            .output()
            .map_err(BuildEnvError::CallNixBuild)?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            return Err(BuildEnvError::Build(stderr.to_string()));
        }

        let [build_env_result]: [BuildEnvResultRaw; 1] = serde_json::from_slice(&output.stdout)
            .inspect_err(|_| {
                debug!("failed to deserialize output on second try");
                remove_build_output_symlinks_by_scan(out_link_prefix);
            })
            .map_err(|err| BuildEnvError::ReadOutputs {
                output: String::from_utf8_lossy(&output.stdout).to_string(),
                err,
            })?;
        let outputs = build_env_result.outputs;
        remove_build_output_symlinks(out_link_prefix, &outputs);
        Ok(outputs)
    }
}

/// Remove the `<prefix>-build-*` symlinks that `nix build --out-link` creates
/// for manifest build outputs.
///
/// `nix build --out-link <prefix>` writes a symlink for every derivation
/// output: `<prefix>-run`, `<prefix>-dev`, and — for environments with build
/// sections — `<prefix>-build-<id>` for each manifest build output.  The
/// `build-*` symlinks clutter `.flox/run/`.  We delete them immediately after
/// the build — this also removes the GC roots for those outputs, which is
/// intentional.  The store paths are captured in
/// `outputs.manifest_build_runtimes` before deletion.
fn remove_build_output_symlinks(out_link_prefix: Option<&Path>, outputs: &BuildEnvOutputs) {
    let Some(prefix) = out_link_prefix else {
        return;
    };
    for key in outputs.manifest_build_runtimes.keys() {
        let mut link_name = prefix.as_os_str().to_owned();
        link_name.push("-");
        link_name.push(key.as_str());
        let link_path = PathBuf::from(link_name);
        if link_path.is_symlink()
            && let Err(e) = std::fs::remove_file(&link_path)
        {
            debug!(path=?link_path, error=%e, "failed to remove build output symlink from run dir");
        }
    }
}

/// Fallback version of [`remove_build_output_symlinks`] for the error path,
/// where we have a prefix but no parsed outputs to iterate over.  Scans the
/// parent directory and removes any symlink whose name starts with
/// `<prefix_filename>-build-`.
fn remove_build_output_symlinks_by_scan(out_link_prefix: Option<&Path>) {
    let Some(prefix) = out_link_prefix else {
        return;
    };
    let Some(parent) = prefix.parent() else {
        return;
    };
    let Some(prefix_name) = prefix.file_name().and_then(|n| n.to_str()) else {
        return;
    };
    let scan_prefix = format!("{prefix_name}-build-");
    let Ok(entries) = std::fs::read_dir(parent) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else {
            continue;
        };
        if name_str.starts_with(&scan_prefix)
            && entry.path().is_symlink()
            && let Err(e) = std::fs::remove_file(entry.path())
        {
            debug!(path=?entry.path(), error=%e, "failed to remove build output symlink from run dir");
        }
    }
}

/// Apply the `_FLOX_NIX_STORE_URL` store override to `cmd` if set, so that
/// Nix commands spawned outside of `base_command` (e.g. the
/// daemon-check and force-registration commands) target the same store as the
/// rest of environment construction.
fn apply_nix_store_url(cmd: &mut Command) {
    match std::env::var("_FLOX_NIX_STORE_URL").ok().as_deref() {
        None | Some("") => {
            debug!("using 'auto' store");
        },
        Some(store_url) => {
            debug!(%store_url, "overriding Nix store URL");
            cmd.args(["--option", "store", store_url]);
        },
    }
}

/// Queries the Nix daemon's store database for `paths` using `nix path-info
/// --json` and returns those that the daemon returns as `null` (i.e. paths
/// that may be present on the filesystem but are not registered in the
/// database).
fn nix_path_info_null_paths(paths: &[String]) -> Result<Vec<String>, std::io::Error> {
    if paths.is_empty() {
        return Ok(Vec::new());
    }
    let mut cmd = nix_base_command();
    apply_nix_store_url(&mut cmd);
    let output = cmd
        .args(["path-info", "--json", "--json-format", "1", "--"])
        .args(paths)
        .output()?;
    if !output.status.success() {
        return Err(std::io::Error::other(format!(
            "nix path-info exited {}: {}",
            output.status,
            String::from_utf8_lossy(&output.stderr).trim()
        )));
    }
    let map: serde_json::Map<String, serde_json::Value> =
        serde_json::from_slice(&output.stdout).map_err(std::io::Error::other)?;
    Ok(map
        .into_iter()
        .filter_map(|(path, value)| value.is_null().then_some(path))
        .collect())
}

/// Returns true if `err` reports a buildenv file collision from
/// `buildenv/builder.pl`. These errors are deterministic — the same lockfile
/// will always produce the same conflict — and must not be retried.
///
/// Matches on the conflict-specific resolution hints emitted by
/// `buildenv/builder.pl` (`Resolve by uninstalling one of the conflicting
/// packages`/`outputs`) rather than the broader `❌ ERROR:` sentinel installed
/// by the `$SIG{__DIE__}` handler at `buildenv/builder.pl:13`. The broader
/// sentinel covers builder.pl's filesystem `die` paths (EMFILE, ENOSPC, etc.
/// during mkpath/symlink), which are genuinely transient and must remain
/// retryable.
///
/// The matched text is `$FLOX_CONFLICT_HINT_PREFIX` in
/// `buildenv/builder.pl`, which both hints are built from. Two tests run
/// builder.pl for real and fail if it stops emitting that prefix:
/// `buildenv_tests::detects_conflicting_packages` covers a conflict between
/// packages and `buildenv_tests::detects_conflicting_outputs_of_one_package`
/// one between outputs of a single package. The stubbed stderr in
/// `materialise_retry_tests::deterministic_buildenv_conflict_short_circuits`
/// pins the retry behaviour but not the contract, so it would keep passing on
/// its own.
fn is_deterministic_buildenv_conflict(err: &BuildEnvError) -> bool {
    match err {
        BuildEnvError::Build(stderr) => {
            stderr.contains("Resolve by uninstalling one of the conflicting")
        },
        _ => false,
    }
}

/// Retry loop for materialisation and environment construction.
///
/// Calls `realise` to materialise store paths, then `missing_paths` to detect
/// any GC'd paths in the window between materialisation and the `buildenv.nix`
/// run. Missing paths after a successful `realise` indicate concurrent GC:
/// retry if attempts remain, or return
/// [`BuildEnvError::MaterialisationFailed`].
///
/// If `build_env` fails, `missing_paths` is called again to determine the
/// cause:
/// - Paths now missing: GC occurred between the pre-build stat and the
///   `buildenv.nix` run — retry if attempts remain, or return
///   [`BuildEnvError::MaterialisationFailed`].
/// - All paths still present per stat: `nix path-info --json` is run to
///   check the Nix daemon's store database.  If the daemon confirms all
///   paths are registered, retrying is still allowed because there is a
///   race window: a path can arrive on disk (passing stat()) before the
///   Nix daemon records it in its SQLite database (causing
///   `builtins.storePath` to fail), then the DB registration completes
///   before `nix path-info` runs.  Remaining retries are used to resolve
///   that window; the error is only propagated once retries are exhausted.
///   If the daemon returns `null` for any paths they are present on the
///   filesystem but not registered (e.g. a CI cache that bypassed the
///   daemon).  Those paths are force-registered with
///   `nix build --no-link --keep-going` and the attempt is retried.
///
/// Package-output conflicts detected by [`is_deterministic_buildenv_conflict`]
/// are short-circuited immediately without retrying; the same lockfile always
/// produces the same conflict.
///
/// `realise` errors always propagate immediately; a path that never appeared
/// in the store is not a GC race.
///
/// `expected_paths` returns the full list of store paths the environment
/// depends on. It is called once per attempt for diagnostic logging and
/// for the `nix path-info` store-database check on failure.
pub fn materialise_with_retry<T>(
    mut realise: impl FnMut() -> Result<(), BuildEnvError>,
    mut missing_paths: impl FnMut() -> Vec<String>,
    expected_paths: impl Fn() -> Vec<String>,
    mut build_env: impl FnMut() -> Result<T, BuildEnvError>,
) -> Result<T, BuildEnvError> {
    const MAX_RETRIES: usize = 3;
    for attempt in 1..=MAX_RETRIES {
        realise()?;
        let missing = missing_paths();
        if !missing.is_empty() {
            if attempt < MAX_RETRIES {
                debug!(
                    ?missing,
                    attempt,
                    MAX_RETRIES,
                    "store paths missing after materialization, GC suspected — retrying"
                );
                continue;
            }
            const MAX_DISPLAY: usize = 5;
            let total = missing.len();
            let display = if total <= MAX_DISPLAY {
                missing.join("\n  ")
            } else {
                format!(
                    "{}\n  ... and {} more",
                    missing[..MAX_DISPLAY].join("\n  "),
                    total - MAX_DISPLAY
                )
            };
            debug!(paths = ?missing, "full list of missing store paths after exhausting retries");
            return Err(BuildEnvError::MaterialisationFailed {
                attempts: MAX_RETRIES,
                paths: display,
            });
        }
        let confirmed = expected_paths();
        debug!(
            attempt,
            MAX_RETRIES,
            paths = ?confirmed,
            "all store paths present per stat(), calling buildenv.nix"
        );
        match build_env() {
            Ok(outputs) => return Ok(outputs),
            Err(e) => {
                // Re-stat to distinguish a GC race from a deterministic
                // failure. A path that was present before build_env but is
                // gone afterwards means GC swept it during the run — retry.
                // If all paths are still present, check nix path-info to
                // determine whether a DB-registration race or a genuinely
                // deterministic failure (bad lockfile, spawn error) is the
                // cause.
                let missing_after = missing_paths();
                if missing_after.is_empty() {
                    // All paths still present per stat() — check whether the
                    // Nix daemon agrees. CI caches may restore store content
                    // by copying files directly to /nix/store, bypassing the
                    // daemon, leaving paths on disk but unregistered.
                    match nix_path_info_null_paths(&confirmed) {
                        Ok(null_paths) if null_paths.is_empty() => {
                            // Short-circuit deterministic file collisions
                            // before spending retries. The same lockfile always
                            // produces the same conflict, so retrying cannot help.
                            if is_deterministic_buildenv_conflict(&e) {
                                debug!(
                                    error = %e,
                                    attempt,
                                    "buildenv.nix reported a deterministic \
                                    file collision — not retrying"
                                );
                                return Err(e);
                            }
                            // Daemon confirms all paths are registered. This is
                            // usually a genuine deterministic failure, but there
                            // is a race: a path can arrive on disk (passing
                            // stat()) before the Nix daemon records it in its DB
                            // (causing builtins.storePath to fail), then the DB
                            // registration completes before nix path-info runs.
                            // Allow remaining retries to resolve that window;
                            // only treat it as deterministic once retries are
                            // exhausted.
                            if attempt < MAX_RETRIES {
                                debug!(
                                    error = %e,
                                    attempt,
                                    MAX_RETRIES,
                                    "buildenv.nix failed with all paths confirmed in Nix store — possible DB-registration race, retrying"
                                );
                                continue;
                            }
                            warn!(
                                error = %e,
                                attempt,
                                MAX_RETRIES,
                                "buildenv.nix failed with all paths confirmed in Nix store after all retries — treating as deterministic"
                            );
                            return Err(e);
                        },
                        Ok(null_paths) => {
                            // Some paths are on disk but not registered with
                            // the daemon. Force-register them, then retry.
                            warn!(
                                ?null_paths,
                                attempt,
                                MAX_RETRIES,
                                "buildenv.nix failed: paths present on filesystem but \
                                not registered in Nix store — force-registering and retrying"
                            );
                            let mut reg_cmd = nix_base_command();
                            apply_nix_store_url(&mut reg_cmd);
                            let reg = reg_cmd
                                .arg("build")
                                .arg("--no-link")
                                .arg("--keep-going")
                                .arg("--")
                                .args(&null_paths)
                                .output()
                                .map_err(BuildEnvError::CallNixBuild)?;
                            if !reg.status.success() {
                                warn!(
                                    error = %e,
                                    status = %reg.status,
                                    stderr = %String::from_utf8_lossy(&reg.stderr),
                                    "failed to register unregistered paths — \
                                    propagating original error"
                                );
                                return Err(e);
                            }
                            if attempt < MAX_RETRIES {
                                continue;
                            }
                            // Last attempt: paths are now registered, try
                            // build_env once more without burning another
                            // loop iteration.
                            return build_env();
                        },
                        Err(path_info_err) => {
                            warn!(
                                error = %e,
                                path_info_error = %path_info_err,
                                attempt,
                                MAX_RETRIES,
                                "buildenv.nix failed and nix path-info check errored \
                                — treating as deterministic"
                            );
                            return Err(e);
                        },
                    }
                }
                if attempt < MAX_RETRIES {
                    debug!(
                        ?missing_after,
                        error = %e,
                        attempt,
                        MAX_RETRIES,
                        "store paths went missing during buildenv.nix, GC suspected — retrying"
                    );
                    continue;
                }
                const MAX_DISPLAY: usize = 5;
                let total = missing_after.len();
                let display = if total <= MAX_DISPLAY {
                    missing_after.join("\n  ")
                } else {
                    format!(
                        "{}\n  ... and {} more",
                        missing_after[..MAX_DISPLAY].join("\n  "),
                        total - MAX_DISPLAY
                    )
                };
                debug!(paths = ?missing_after, "full list of missing store paths after exhausting retries");
                return Err(BuildEnvError::MaterialisationFailed {
                    attempts: MAX_RETRIES,
                    paths: display,
                });
            },
        }
    }
    unreachable!("retry loop always returns")
}

/// Verify that a lockfile's inferred implicit systems include `system`.
fn check_lockfile_has_current_system(
    lockfile: &Lockfile,
    system: &str,
) -> Result<(), BuildEnvError> {
    let manifest = lockfile.migrated_manifest()?;
    let manifest = manifest.as_latest_schema();
    if manifest.options.systems.is_some() {
        return Ok(());
    }

    let locked_systems: BTreeSet<_> = lockfile
        .packages
        .iter()
        .filter(
            |package| match manifest.install.inner().get(package.install_id()) {
                Some(ManifestPackageDescriptor::Catalog(pkg)) => pkg.systems.is_none(),
                Some(ManifestPackageDescriptor::FlakeRef(pkg)) => pkg.systems.is_none(),
                // We currently lock an unscoped store path for every environment system,
                // even if the path contains a platform-specific binary. If that changes,
                // revisit using store-path locks to infer the environment's systems.
                Some(ManifestPackageDescriptor::StorePath(pkg)) => pkg.systems.is_none(),
                None => false,
            },
        )
        .map(|package| package.system().clone())
        .collect();
    if locked_systems.is_empty() || locked_systems.contains(system) {
        return Ok(());
    }
    Err(BuildEnvError::LockfileMissingCurrentSystem {
        system: system.to_string(),
        locked_systems: locked_systems.into_iter().collect(),
    })
}

impl<A> BuildEnv for BuildEnvNix<A>
where
    A: AuthProvider,
{
    #[instrument(skip_all, fields(progress = "Building environment"))]
    fn build(
        &self,
        client: &impl CatalogClientTrait,
        lockfile_path: &Path,
        service_config_path: Option<PathBuf>,
        out_link_prefix: Option<&Path>,
    ) -> Result<BuildEnvOutputs, BuildEnvError> {
        // Note: currently used in a single integration test to verify,
        // that the buildenv is not called a second time for remote environments,
        // that have already been built at the current revision.
        if env::var("_FLOX_TESTING_NO_BUILD").is_ok() {
            panic!("Can't build when _FLOX_TESTING_NO_BUILD is set");
        }

        let lockfile =
            Lockfile::read_from_file(&CanonicalPath::new(lockfile_path).unwrap()).unwrap();

        // Check if the lockfile is compatible with the current system.
        // Explicitly setting the `options.systems` field in the manifest,
        // has the semantics of restricting the environments to the specified systems.
        // Restricting systems can help the resolution process and avoid confusion,
        // when using the environment on unsupported systems.
        // Without this check the lockfile would succeed to build on any system,
        // but (in the general case) contain no packages,
        // because the lockfile won't contain locks of packages for the current system.
        let manifest = lockfile.migrated_manifest()?;
        let systems = &manifest.as_latest_schema().options.systems;
        if let Some(systems) = systems
            && !systems.contains(&env!("NIX_TARGET_SYSTEM").to_string())
        {
            return Err(BuildEnvError::LockfileIncompatible {
                systems: systems.clone(),
            });
        }

        // Without explicit `options.systems`, packages which inherit the
        // default systems may only have locks for other systems. Building
        // would silently omit those packages, so fail with a re-lock hint.
        check_lockfile_has_current_system(&lockfile, env!("NIX_TARGET_SYSTEM"))?;

        // Reject `[vars]` reference cycles before any build work rather than
        // letting bash fail opaquely at activation time.
        let vars_order = vars_order::render_order(manifest.as_latest_schema().vars.inner())
            .map_err(|cycle| BuildEnvError::VarsCycle {
                cycle: cycle.to_string(),
            })?;

        // Realise the packages in the lockfile, for the current system.
        // "Realising" a package means to check if the associated store paths are valid
        // and otherwise building the package to _create_ valid store paths.
        // The following build of the `buildenv.nix` file will exclusively use
        // the now valid store paths.
        // We split the realisation of the lockfile from the build of the environment,
        // to allow finer grained control over the build process of individual packages,
        // and to avoid the performance degradation of building
        // from within an impurely evaluated nix expression.
        //
        // After each materialisation pass, stat() all paths to verify none were
        // GC'd in the narrow window between fetching and buildenv.nix running.
        // If call_buildenv_nix fails and paths are subsequently missing, GC is
        // suspected and the whole pass is retried. If all paths are still
        // present after a call_buildenv_nix failure the error is treated as
        // deterministic (spawn failure, bad lockfile, JSON parse error) and
        // propagated immediately without retrying.
        let system = env!("NIX_TARGET_SYSTEM").to_string();
        let all_env_paths: Vec<String> = lockfile
            .packages
            .iter()
            .filter(|pkg| pkg.system() == &system)
            .flat_map(|pkg| match pkg {
                LockedPackage::Catalog(p) => p.outputs.values().cloned().collect::<Vec<_>>(),
                LockedPackage::Flake(p) => p.locked_installable.outputs.values().cloned().collect(),
                LockedPackage::StorePath(p) => vec![p.store_path.clone()],
            })
            .collect();
        materialise_with_retry(
            || self.realise_lockfile(client, &lockfile, &system),
            || {
                // Check local filesystem visibility. Even when the Nix daemon
                // runs remotely (NIX_REMOTE=ssh-ng://...), Flox requires that
                // store paths are visible on the local filesystem — either via
                // an NFS-mounted /nix/store or a FUSE layer that replicates
                // paths on demand. The buildenv.nix invocation that follows
                // also produces store paths that must be locally visible, so
                // a local stat is the correct and sufficient check here.
                all_env_paths
                    .iter()
                    .filter(|path| !path_is_present(path.as_str()))
                    .cloned()
                    .collect()
            },
            || all_env_paths.clone(),
            || {
                self.call_buildenv_nix(
                    lockfile_path,
                    service_config_path.clone(),
                    &vars_order,
                    out_link_prefix,
                )
            },
        )
    }
}

pub fn get_installed_outputs(package: &PackageToList) -> Result<Vec<String>, ManifestError> {
    let (package_name, outputs, descriptor_outputs, outputs_to_install) = match package {
        PackageToList::StorePath(_) => return Ok(vec![]),
        PackageToList::Catalog(descriptor, locked) => (
            &locked.install_id,
            &locked.outputs,
            &descriptor.outputs,
            &locked.outputs_to_install,
        ),
        PackageToList::Flake(descriptor, locked) => (
            &locked.install_id,
            &locked.locked_installable.outputs,
            &descriptor.outputs,
            &locked.locked_installable.outputs_to_install,
        ),
    };
    let all_outputs = outputs.keys().cloned().collect();

    match descriptor_outputs {
        Some(SelectedOutputs::All(_)) => Ok(all_outputs),
        Some(SelectedOutputs::Specific(selected)) => {
            let invalid_outputs: Vec<String> = selected
                .iter()
                .filter(|&o| !outputs.contains_key(o))
                .cloned()
                .collect();
            if invalid_outputs.is_empty() {
                Ok(selected.clone())
            } else {
                Err(ManifestError::InvalidOutputs(
                    invalid_outputs,
                    package_name.clone(),
                ))
            }
        },
        None => Ok(outputs_to_install.clone().unwrap_or(all_outputs)),
    }
}

/// Join all realise (download) thread handles, returning the first error encountered.
/// Thread panics are reported when no threads return an error.
fn join_realise_results(
    thread_handles: Vec<ScopedJoinHandle<'_, Result<(), BuildEnvError>>>,
) -> Result<(), BuildEnvError> {
    let mut first_error: Option<BuildEnvError> = None;
    let mut thread_panicked = false;

    for handle in thread_handles {
        match handle.join() {
            Ok(Ok(())) => {},
            Ok(Err(e)) => {
                if first_error.is_none() {
                    first_error = Some(e);
                }
            },
            Err(_) => thread_panicked = true,
        }
    }
    if let Some(err) = first_error {
        return Err(err);
    }
    if thread_panicked {
        return Err(BuildEnvError::Other(
            "internal error: download thread panicked".to_string(),
        ));
    }
    Ok(())
}

#[cfg(test)]
mod test_helpers {
    pub(super) use flox_test_utils::init_tracing;
    use floxhub_client::AuthContext;
    use tempfile::TempDir;

    use super::*;
    use crate::providers::nix_auth::NixAuth;

    pub(super) fn buildenv_instance() -> BuildEnvNix<NixAuth> {
        init_tracing();
        let auth = NixAuth::from_tempdir_and_context(
            TempDir::new().unwrap(),
            AuthContext::from_auth0_token(None),
        );
        BuildEnvNix::new(auth)
    }

    /// Check if the given store paths exist on the local filesystem via
    /// `stat(2)`. Fast, optimistic check used in tests to assert presence
    /// before and after realisation.
    pub(super) fn check_store_path(
        paths: impl IntoIterator<Item = impl AsRef<str>>,
    ) -> Result<bool, BuildEnvError> {
        Ok(paths.into_iter().all(|p| path_is_present(p.as_ref())))
    }
}

#[cfg(test)]
mod flox_nixpkgs_ref_tests {
    use super::*;

    #[test]
    fn carries_the_realm_host_from_the_locked_url() {
        assert_eq!(
            flox_nixpkgs_flake_ref(
                "https://github.company.com/flox/nixpkgs?rev=abc123",
                "hello"
            )
            .unwrap(),
            "flox-nixpkgs:v0/flox/abc123?host=github.company.com",
        );
    }

    #[test]
    fn github_com_omits_host_for_cache_compatibility() {
        // github.com must stay byte-identical to the pre-host ref so the
        // fetcher cache (which keys on the `host` attr) still hits existing
        // entries — no `?host=github.com`.
        assert_eq!(
            flox_nixpkgs_flake_ref("https://github.com/flox/nixpkgs?rev=deadbeef", "hello")
                .unwrap(),
            "flox-nixpkgs:v0/flox/deadbeef",
        );
    }

    #[test]
    fn errors_without_a_rev() {
        let err = flox_nixpkgs_flake_ref("https://github.com/flox/nixpkgs", "hello").unwrap_err();
        assert!(matches!(
            err,
            BuildEnvError::LockfileContents(ref msg) if msg.contains("has no 'rev' query parameter")
        ));
    }

    #[test]
    fn errors_without_a_host() {
        let err = flox_nixpkgs_flake_ref("github:flox/nixpkgs/abc", "hello").unwrap_err();
        assert!(matches!(
            err,
            BuildEnvError::LockfileContents(ref msg) if msg.contains("has no host")
        ));
    }
}

#[cfg(test)]
mod untrusted_package_tests {
    use indoc::indoc;
    use pretty_assertions::assert_eq;

    use super::*;

    #[test]
    fn untrusted_package_message_lists_expected_keys() {
        let cases = [
            ("no keys", vec![], indoc! {"
                Package 'pkg' is not signed by a trusted key.
                See https://flox.dev/docs/customer/signing-keys/ for more information."}),
            (
                "two keys",
                vec!["floxhub-1:abc=".to_string(), "acme-1:def=".to_string()],
                indoc! {"
                    Package 'pkg' is not signed by a trusted key.
                    Trust any key below to use it:
                      floxhub-1:abc=
                      acme-1:def=
                    See https://flox.dev/docs/customer/signing-keys/ for more information."},
            ),
        ];

        for (name, keys, expected) in cases {
            let err = UntrustedPackageError {
                install_id: "pkg".to_string(),
                expected_keys: keys,
            };
            assert_eq!(err.to_string(), expected, "case: {name}");
        }
    }
}

#[cfg(test)]
mod realise_nixpkgs_tests {

    use flox_manifest::lockfile::test_helpers::{
        locked_package_catalog_from_mock,
        locked_published_package,
    };
    use flox_test_utils::GENERATED_DATA;
    use indoc::indoc;
    use pretty_assertions::assert_eq;

    use super::*;
    use crate::providers::nix::test_helpers::known_store_path;
    use crate::providers::nix_auth::NixAuth;

    /// When a package is not available in the store, it should be built from its derivation.
    /// This test sets a known invalid store path to trigger a rebuild of the 'hello' package.
    /// Since we're unable to provide unique store paths for each test run,
    /// this test is only indicative that we _actually_ build the package.
    #[test]
    fn nixpkgs_build_reproduce_if_invalid() {
        let (mut locked_package, _) =
            locked_package_catalog_from_mock(GENERATED_DATA.join("envs/hello/manifest.lock"));

        // replace the store path with a known invalid one, to trigger a rebuild
        let invalid_store_path = "/nix/store/xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx-invalid".to_string();
        let original_store_path = std::mem::replace(
            locked_package.outputs.get_mut("out").unwrap(),
            invalid_store_path,
        );

        // Note: Packages from the catalog are always possibly present already
        // especially if they are built by a previous run of the test suite.
        // hence we can't check if they are invalid before building.

        test_helpers::init_tracing();

        let result = BuildEnvNix::<NixAuth>::realise_single_base_catalog_pkg(
            &locked_package,
            Span::current(),
            &Semaphore::new(1, 1),
        );
        assert!(result.is_ok());

        // Note: per the above this may be incidentally true
        assert!(test_helpers::check_store_path([original_store_path]).unwrap());
    }

    /// When a package is available in the store, it should not be evaluated or built.
    /// This test sets the attribute path to a known bad value,
    /// to ensure that the build will fail if buildenv attempts to evaluate the package.
    #[test]
    fn nixpkgs_skip_eval_if_valid() {
        let (mut locked_package, _) =
            locked_package_catalog_from_mock(GENERATED_DATA.join("envs/hello/manifest.lock"));

        // build the package to ensure it is in the store
        BuildEnvNix::<NixAuth>::realise_single_base_catalog_pkg(
            &locked_package,
            Span::current(),
            &Semaphore::new(1, 1),
        )
        .expect("'hello' package should build");

        // replace the attr_path with one that is known to fail to evaluate
        locked_package.attr_path = "AAAAAASomeThingsFailToEvaluate".to_string();
        BuildEnvNix::<NixAuth>::realise_single_base_catalog_pkg(
            &locked_package,
            Span::current(),
            &Semaphore::new(1, 1),
        )
        .expect("'hello' package should be realised without eval/build");
    }

    /// Realising a nixpkgs package should fail if the output is not valid
    /// and cannot be built.
    /// Here we are testing the case where the attribute fails to evaluate.
    /// Generally we expect packages from the catalog to be able to evaluate,
    /// iff the catalog server was able to evaluate them before.
    /// This test is a catch-all for all kinds of eval failures.
    /// Eval failures for **unfree** and **broken** packages should be prevented,
    /// which is tested in the tests below.
    #[test]
    fn nixpkgs_eval_failure() {
        let (mut locked_package, _) =
            locked_package_catalog_from_mock(GENERATED_DATA.join("envs/hello/manifest.lock"));

        // replace the store path with a known invalid one, to trigger a rebuild
        let invalid_store_path = "/nix/store/xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx-invalid".to_string();
        let _original_store_path = std::mem::replace(
            locked_package.outputs.get_mut("out").unwrap(),
            invalid_store_path,
        );

        // replace the attr_path with one that is known to fail to evaluate
        locked_package.attr_path = "AAAAAASomeThingsFailToEvaluate".to_string();

        let result = BuildEnvNix::<NixAuth>::realise_single_base_catalog_pkg(
            &locked_package,
            Span::current(),
            &Semaphore::new(1, 1),
        );
        let err = result.expect_err("realising nixpkgs#AAAAAASomeThingsFailToEvaluate should fail");
        assert!(matches!(err, BuildEnvError::Realise2 { .. }));
    }

    /// Ensure that we can build, or (attempt to build) a package from the catalog,
    /// that is marked as **unfree**.
    /// By default, unfree packages are included in resolution responses,
    /// unless explicitly disabled.
    /// Nixpkgs provides an _evaltime_ check for this metadata attribute,
    /// causing evaluation failures unless configured otherwise.
    /// Since we have our own control mechanism and generally want to skip evaluations
    /// if possible, we rely on [[BuildEnvNix::realise_nixpkgs]]
    /// to successfully evaluate the package and build it.
    #[test]
    fn nixpkgs_build_unfree() {
        let (mut locked_package, _) =
            locked_package_catalog_from_mock(GENERATED_DATA.join("envs/hello-unfree-lock.yaml"));

        // replace the store path with a known invalid one, to trigger a rebuild
        let invalid_store_path = "/nix/store/xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx-invalid".to_string();
        let _original_store_path = std::mem::replace(
            locked_package.outputs.get_mut("out").unwrap(),
            invalid_store_path,
        );

        let result = BuildEnvNix::<NixAuth>::realise_single_base_catalog_pkg(
            &locked_package,
            Span::current(),
            &Semaphore::new(1, 1),
        );
        assert!(result.is_ok(), "{}", result.unwrap_err());
    }

    /// Ensure that we can build, or (attempt to build) a package from the catalog,
    /// that is marked as **broken**.
    /// Packages marked as broken may build successfully, but are not guaranteed to work.
    /// By default, the packages are not included in resolution responses,
    /// unless explicitly enabled.
    /// Nixpkgs provides an _evaltime_ check for this metadata attribute,
    /// causing evaluation failures unless configured otherwise,.
    /// Since we have our own control mechanism and generally want to skip evaluations
    /// if possible, we rely on [[BuildEnvNix::realise_nixpkgs]]
    /// to (at least) successfully evaluate the package, and attempt to build it.
    #[test]
    fn nixpkgs_build_broken() {
        let (mut locked_package, _) =
            locked_package_catalog_from_mock(GENERATED_DATA.join("envs/tabula-lock.yaml"));

        // replace the store path with a known invalid one, to trigger a rebuild
        let invalid_store_path = "/nix/store/xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx-invalid".to_string();
        let _original_store_path = std::mem::replace(
            locked_package.outputs.get_mut("out").unwrap(),
            invalid_store_path,
        );

        let result = BuildEnvNix::<NixAuth>::realise_single_base_catalog_pkg(
            &locked_package,
            Span::current(),
            &Semaphore::new(1, 1),
        );
        assert!(result.is_ok(), "{}", result.unwrap_err());
    }

    // FIXME: uncomment this once the catalog can tell us which stores need auth
    //        and which ones don't. Right now this returns a "missing token" error
    //        because "https://example.com" doesn't match the (short) list of stores
    //        that don't need a FloxHub token.
    // #[test]
    // fn nixpkgs_published_pkg_no_matching_response() {
    //     let locked_package = locked_published_package(None);
    //     let mut client = MockClient::new();
    //     let mut resp = StoreInfoResponse {
    //         items: std::collections::HashMap::new(),
    //     };

    //     resp.items
    //         .insert(locked_package.outputs["out"].clone(), vec![StoreInfo {
    //             url: "https://example.com".to_string(),
    //         }]);
    //     client.push_store_info_response(resp);

    //     let buildenv = buildenv_instance();
    //     let subst_resp = buildenv
    //         .try_substitute_published_pkg(&client, &locked_package)
    //         .unwrap();
    //     assert!(!subst_resp);
    // }

    #[test]
    fn nixpkgs_published_pkg_no_cache_info() {
        let (locked_package, _) = locked_published_package(None);
        let fake_store_path = "/nix/store/xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx-invalid".to_string();
        let store_locations = {
            let mut map = HashMap::new();
            map.insert(fake_store_path, vec![]);
            map
        };

        // Valid credential: the user is logged in but the store returned no
        // download locations for this package (genuinely absent).
        let subst_resp = BuildEnvNix::<NixAuth>::realise_single_custom_catalog_pkg(
            &locked_package,
            &store_locations,
            DownloadAuthState::Valid,
            None,
            Span::current(),
            &Semaphore::new(1, 1),
        );
        eprintln!("RESULT: {subst_resp:?}");
        assert!(matches!(
            subst_resp,
            Err(BuildEnvError::NoPackageStoreLocation(_))
        ));
    }

    #[test]
    fn nixpkgs_published_pkg_cache_download_success() {
        let real_storepath = known_store_path();
        let real_storepath_str = real_storepath.to_string_lossy();
        let (locked_package, _) = locked_published_package(Some(&real_storepath_str));
        let store_locations = {
            let mut map = HashMap::new();
            // This is a trick for a known storepath
            map.insert(real_storepath_str.to_string(), vec![
                // Put something invalid first, to test that we try all locations
                StoreInfo {
                    url: Some("blasphemy*".to_string()),
                    auth: None,
                    catalog: None,
                    package: None,
                    public_keys: None,
                },
                StoreInfo {
                    url: Some("daemon".to_string()),
                    auth: None,
                    catalog: None,
                    package: None,
                    public_keys: None,
                },
            ]);
            map
        };

        let dummy_netrc = Some(Path::new("/netrc"));
        let subst_resp = BuildEnvNix::<NixAuth>::realise_single_custom_catalog_pkg(
            &locked_package,
            &store_locations,
            DownloadAuthState::NoToken,
            dummy_netrc,
            Span::current(),
            &Semaphore::new(1, 1),
        );
        eprintln!("RESULT: {subst_resp:?}");
        assert!(subst_resp.is_ok());
    }

    #[test]
    fn nixpkgs_published_pkg_cache_download_failure() {
        let (locked_package, _) = locked_published_package(None);
        let store_locations = {
            let mut map = HashMap::new();
            // This is a trick for a known storepath
            map.insert(locked_package.outputs["out"].clone(), vec![
                // Put something invalid first, to test that we try all locations
                // FIXME: uncomment this once the catalog can tell us which stores
                //        require auth and which ones don't
                // StoreInfo {
                //     url: "blasphemy*".to_string(),
                // },
                StoreInfo {
                    url: Some("daemon".to_string()),
                    auth: None,
                    catalog: None,
                    package: None,
                    public_keys: None,
                },
            ]);
            map
        };

        let result = BuildEnvNix::<NixAuth>::realise_single_custom_catalog_pkg(
            &locked_package,
            &store_locations,
            DownloadAuthState::NoToken,
            None,
            Span::current(),
            &Semaphore::new(1, 1),
        );
        let err = result.unwrap_err();
        assert!(matches!(err, BuildEnvError::BuildPublishedPackage { .. }));
        // The fallback no longer attempts a source build from locked_url (custom
        // catalog packages have no valid nixpkgs locked_url), so the base catalog
        // entry reflects a public substituter miss rather than a build error.
        assert_eq!(err.to_string(), indoc! {r#"
            Couldn't download package 'hello' from the following locations

            daemon:
              don't know how to build these paths:
                /nix/store/xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx-invalid
              error: path '/nix/store/xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx-invalid' is required, but there is no substituter that can build it

            base catalog:
              substitution from base catalog failed"#});
    }

    /// Ensure that we can build, or (attempt to build) a package from the catalog,
    /// that is marked as **insecure**.
    /// By default, insecure packages are not included in resolution responses,
    /// unless explicitly enabled.
    /// Nixpkgs provides an _evaltime_ check for this metadata attribute,
    /// causing evaluation failures unless configured otherwise,.
    /// Since we have our own control mechanism and generally want to skip evaluations
    /// if possible, we rely on [[BuildEnvNix::realise_nixpkgs]]
    /// to (at least) successfully evaluate the package, and attempt to build it.
    #[test]
    #[ignore = "insecure packages are not yet supported by the CLI"]
    fn nixpkgs_build_insecure() {
        todo!()
    }
}

/// Tests that auth error paths in the custom-catalog download flow produce a
/// message containing `flox auth login`.
#[cfg(test)]
mod auth_error_rendering_tests {
    use flox_manifest::lockfile::test_helpers::locked_published_package;
    use floxhub_client::StoreInfo;

    use super::*;

    const AUTH_LOGIN_HINT: &str = "flox auth login";

    /// When no FloxHub token exists (logged-out user) and the store URL
    /// requires auth, `copy_from_custom_catalog_locations` returns
    /// `DownloadAuth(Required)`, whose message names `flox auth login`.
    #[test]
    fn no_netrc_returns_download_auth_with_login_hint() {
        let (locked_package, _) = locked_published_package(None);
        let fake_store_path = locked_package.outputs["out"].clone();
        // Use a URL on a FloxHub-authenticated hostname so `store_needs_auth` triggers.
        let store_locations = {
            let mut map = HashMap::new();
            map.insert(fake_store_path.clone(), vec![StoreInfo {
                url: Some("https://publisher.flox.dev/store".to_string()),
                auth: None,
                catalog: None,
                package: None,
                public_keys: None,
            }]);
            map
        };

        let err = copy_from_custom_catalog_locations(
            &[fake_store_path],
            "mycatalog/hello",
            "hello",
            &store_locations,
            DownloadAuthState::NoToken,
            /* maybe_netrc_path = */ None,
        )
        .unwrap_err();

        assert!(
            matches!(err, BuildEnvError::DownloadAuth(_)),
            "expected DownloadAuth, got {err:?}"
        );
        assert!(
            err.to_string().contains(AUTH_LOGIN_HINT),
            "error message should name 'flox auth login'; got: {err}"
        );
    }

    /// When the user is logged out and the store-info response has no entry for
    /// the package (empty map key), `copy_from_custom_catalog_locations` returns
    /// `DownloadAuth` with a `flox auth login` hint.
    ///
    /// This is the real logged-out signal: the `/store` endpoint returns HTTP 200
    /// with an empty items map rather than 401 when unauthenticated.
    #[test]
    fn empty_store_locations_logged_out_returns_download_auth() {
        let (locked_package, _) = locked_published_package(None);
        let fake_store_path = locked_package.outputs["out"].clone();
        // Empty map: the server returned 200 but no entry for this store path.
        let store_locations: HashMap<String, Vec<StoreInfo>> = HashMap::new();

        let err = copy_from_custom_catalog_locations(
            &[fake_store_path],
            "mycatalog/hello",
            "hello",
            &store_locations,
            DownloadAuthState::NoToken,
            /* maybe_netrc_path = */ None,
        )
        .unwrap_err();

        assert!(
            matches!(err, BuildEnvError::DownloadAuth(_)),
            "expected DownloadAuth, got {err:?}"
        );
        assert!(
            err.to_string().contains(AUTH_LOGIN_HINT),
            "error message should name 'flox auth login'; got: {err}"
        );
    }

    /// When the credential has expired and the store-info response has no entry
    /// for the package, `copy_from_custom_catalog_locations` returns
    /// `DownloadAuth(Expired)`, whose message names expiry and `flox auth login`.
    ///
    /// The `/store` endpoint downgrades an expired token to anonymous and serves
    /// the same empty response as a missing token; the expiry is known locally,
    /// so the helper produces the re-login prompt rather than "may be deleted".
    #[test]
    fn empty_store_locations_expired_token_returns_download_auth() {
        let (locked_package, _) = locked_published_package(None);
        let fake_store_path = locked_package.outputs["out"].clone();
        // Empty map: the server returned 200 but no entry for this store path.
        let store_locations: HashMap<String, Vec<StoreInfo>> = HashMap::new();

        let err = copy_from_custom_catalog_locations(
            &[fake_store_path],
            "mycatalog/hello",
            "hello",
            &store_locations,
            DownloadAuthState::Expired,
            /* maybe_netrc_path = */ None,
        )
        .unwrap_err();

        assert!(
            matches!(err, BuildEnvError::DownloadAuth(ResolveAuthError::Expired)),
            "expected DownloadAuth(Expired), got {err:?}"
        );
        let msg = err.to_string();
        assert!(
            msg.contains("expired"),
            "error message should name expiry; got: {msg}"
        );
        assert!(
            msg.contains(AUTH_LOGIN_HINT),
            "error message should name 'flox auth login'; got: {msg}"
        );
    }

    /// When the credential is valid and the store-info response has no entry for
    /// the package, `copy_from_custom_catalog_locations` returns
    /// `NoPackageStoreLocation` — the package may genuinely be absent or deleted.
    #[test]
    fn empty_store_locations_valid_token_returns_no_package_store_location() {
        let (locked_package, _) = locked_published_package(None);
        let fake_store_path = locked_package.outputs["out"].clone();
        // Empty map: the server returned 200 but no entry for this store path.
        let store_locations: HashMap<String, Vec<StoreInfo>> = HashMap::new();

        let err = copy_from_custom_catalog_locations(
            &[fake_store_path],
            "mycatalog/hello",
            "hello",
            &store_locations,
            DownloadAuthState::Valid,
            /* maybe_netrc_path = */ None,
        )
        .unwrap_err();

        assert!(
            matches!(err, BuildEnvError::NoPackageStoreLocation(_)),
            "expected NoPackageStoreLocation, got {err:?}"
        );
    }
}

#[cfg(test)]
mod realise_flakes_tests {
    use std::fs;

    use flox_manifest::parsed::latest::PackageDescriptorFlake;
    use indoc::formatdoc;
    use tempfile::TempDir;

    use super::*;
    use crate::providers::flake_installable_locker::{InstallableLocker, InstallableLockerImpl};
    use crate::providers::nix_auth::NixAuth;

    // region: tools to configure mock flakes for testing
    struct MockedLockedPackageFlakeBuilder {
        succeed_eval: bool,
        succeed_build: bool,
        unique: bool,
    }
    impl MockedLockedPackageFlakeBuilder {
        fn new() -> Self {
            Self {
                succeed_eval: true,
                succeed_build: true,
                unique: false,
            }
        }

        fn succeed_eval(mut self, succeed: bool) -> Self {
            self.succeed_eval = succeed;
            self
        }

        fn succeed_build(mut self, succeed: bool) -> Self {
            self.succeed_build = succeed;
            self
        }

        fn unique(mut self, unique: bool) -> Self {
            self.unique = unique;
            self
        }

        fn build(self) -> MockedLockedPackageFlake {
            let tempdir = tempfile::tempdir().unwrap();

            let flake_contents = formatdoc! {r#"
                {{
                    inputs = {{ }};
                    outputs = {{ self }}: {{
                        package = let
                            builder = builtins.toFile "builder.sh" ''
                                echo "{cache_key}" > $primary
                                echo "{cache_key}"  > $secondary
                                [ "$1" = "success" ]
                                exit $?
                            '';
                        in
                        builtins.derivation {{
                            name = "{result}";
                            system = "{system}";
                            outputs = [ "primary" "secondary" ];
                            builder = "/bin/sh";
                            args = [ "${{builder}}" "{result}" ];
                        }};
                    }};
                }}
                "#,
                cache_key = if self.unique { tempdir.path().display().to_string() } else { "static".to_string() },
                result = match self.succeed_build {
                    true => "success",
                    false => "fail",
                },
                system = env!("NIX_TARGET_SYSTEM"),
            };
            fs::write(tempdir.path().join("flake.nix"), flake_contents).unwrap();
            let mut locked_installable = InstallableLockerImpl::default()
                .lock_flake_installable(env!("NIX_TARGET_SYSTEM"), &PackageDescriptorFlake {
                    flake: format!(
                        "path:{}#package",
                        tempdir.path().canonicalize().unwrap().display()
                    ),
                    systems: None,
                    priority: None,
                    outputs: None,
                })
                .unwrap();

            // We cause an eval failure by not providing a valid flake.
            // The locked_url must be overwritten,
            // as nix will otherwise use a cached version of the original flake.
            if !self.succeed_eval {
                fs::write(
                    tempdir.path().join("flake.nix"),
                    r#"{ outputs = throw "should not eval""#,
                )
                .unwrap();
                locked_installable.locked_url =
                    format!("path:{}", tempdir.path().canonicalize().unwrap().display());
            }

            let locked_package = LockedPackageFlake {
                install_id: "mock".to_string(),
                locked_installable,
            };

            MockedLockedPackageFlake {
                _tempdir: tempdir,
                locked_package,
            }
        }
    }

    #[derive(Debug, derive_more::Deref, derive_more::DerefMut)]
    struct MockedLockedPackageFlake {
        _tempdir: TempDir,
        #[deref]
        #[deref_mut]
        locked_package: LockedPackageFlake,
    }

    impl MockedLockedPackageFlake {
        fn builder() -> MockedLockedPackageFlakeBuilder {
            MockedLockedPackageFlakeBuilder::new()
        }
    }

    // endregion

    /// Flake outputs are built successfully if invalid.
    #[test]
    fn flake_build_success() {
        let locked_package = MockedLockedPackageFlake::builder().unique(true).build();

        assert!(
            !test_helpers::check_store_path(locked_package.locked_installable.outputs.values())
                .unwrap(),
            "store path should be invalid before building"
        );

        let result = BuildEnvNix::<NixAuth>::realise_flake(&locked_package);
        assert!(
            result.is_ok(),
            "failed to build flake: {}",
            result.unwrap_err()
        );
        assert!(
            test_helpers::check_store_path(locked_package.locked_installable.outputs.values())
                .unwrap()
        );
    }

    /// Realising a flake should fail if the output is not valid and cannot be built.
    #[test]
    fn flake_build_failure() {
        let locked_package = MockedLockedPackageFlake::builder()
            .succeed_build(false)
            .unique(true)
            .build();
        let result = BuildEnvNix::<NixAuth>::realise_flake(&locked_package);
        let err = result.expect_err("realising flake should fail");
        assert!(matches!(err, BuildEnvError::Realise2 { .. }));
    }

    /// Realising a flake should fail if the output is not valid and the source cannot be evaluated.
    #[test]
    fn flake_eval_failure() {
        let locked_package = MockedLockedPackageFlake::builder()
            .succeed_eval(false)
            .unique(true)
            .build();

        assert!(
            !test_helpers::check_store_path(locked_package.locked_installable.outputs.values())
                .unwrap(),
            "store path should be invalid before building"
        );

        let result = BuildEnvNix::<NixAuth>::realise_flake(&locked_package);
        let err = result.expect_err("realising flake should fail");
        assert!(matches!(err, BuildEnvError::Realise2 { .. }));
    }

    /// Evaluation (and build) are skipped if the store path is already valid.
    #[test]
    fn flake_no_build_if_cached() {
        let mut locked_package = MockedLockedPackageFlake::builder()
            .succeed_eval(false)
            .build();

        for locked_path in locked_package.locked_installable.outputs.values_mut() {
            *locked_path = env!("GIT_PKG").to_string();
        }

        assert!(
            test_helpers::check_store_path(locked_package.locked_installable.outputs.values())
                .unwrap(),
            "store path should be valid before building"
        );

        let result = BuildEnvNix::<NixAuth>::realise_flake(&locked_package);
        assert!(result.is_ok(), "failed to skip building flake");
    }
}

#[cfg(test)]
mod realise_store_path_tests {
    use flox_manifest::parsed::common::DEFAULT_PRIORITY;

    use super::*;
    use crate::providers::nix_auth::NixAuth;

    fn mock_store_path(valid: bool) -> LockedPackageStorePath {
        LockedPackageStorePath {
            install_id: "mock".to_string(),
            store_path: if valid {
                env!("GIT_PKG").to_string()
            } else {
                "/nix/store/xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx-invalid".to_string()
            },
            system: env!("NIX_TARGET_SYSTEM").to_string(),
            priority: DEFAULT_PRIORITY,
        }
    }

    #[test]
    fn store_path_build_success_if_valid() {
        let locked = mock_store_path(true);

        // show that the store path is valid
        assert!(test_helpers::check_store_path([&locked.store_path]).unwrap());
        let span = info_span!("dummy");

        BuildEnvNix::<NixAuth>::realise_single_store_path(&locked, span, &Semaphore::new(1, 1))
            .expect("an existing store path should realise");
    }

    #[test]
    fn store_path_build_failure_if_invalid() {
        let locked = mock_store_path(false);

        // show that the store path is invalid
        assert!(!test_helpers::check_store_path([&locked.store_path]).unwrap());
        let span = info_span!("dummy");

        let result =
            BuildEnvNix::<NixAuth>::realise_single_store_path(&locked, span, &Semaphore::new(1, 1))
                .expect_err("invalid store path should fail to realise");
        assert!(matches!(result, BuildEnvError::Realise2 { .. }));
    }
}

#[cfg(test)]
mod realise_batch_tests {
    use flox_manifest::lockfile::test_helpers::locked_package_catalog_from_mock;
    use flox_manifest::parsed::common::DEFAULT_PRIORITY;
    use flox_test_utils::GENERATED_DATA;

    use super::*;
    use crate::providers::nix_auth::NixAuth;

    fn invalid_catalog_pkg(install_id: &str, path_suffix: &str) -> LockedPackageCatalog {
        let (mut pkg, _) =
            locked_package_catalog_from_mock(GENERATED_DATA.join("envs/hello/manifest.lock"));
        pkg.install_id = install_id.to_string();
        *pkg.outputs.get_mut("out").unwrap() =
            format!("/nix/store/xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx-invalid-{path_suffix}");
        pkg.attr_path = "AAAAAASomeThingsFailToEvaluate".to_string();
        pkg
    }

    /// Fast path: all output paths already on disk → returns Ok without calling
    /// nix. The attr_path is poisoned so any attempted nix call would fail,
    /// proving the function returned before reaching the batch build.
    #[test]
    fn batch_succeeds_when_all_paths_already_registered() {
        let (mut catalog_pkg, _) =
            locked_package_catalog_from_mock(GENERATED_DATA.join("envs/hello/manifest.lock"));

        BuildEnvNix::<NixAuth>::realise_single_base_catalog_pkg(
            &catalog_pkg,
            Span::current(),
            &Semaphore::new(1, 1),
        )
        .expect("hello should be realisable before this test");

        catalog_pkg.attr_path = "AAAAAASomeThingsFailToEvaluate".to_string();

        let store_pkg = LockedPackageStorePath {
            install_id: "git".to_string(),
            store_path: env!("GIT_PKG").to_string(),
            system: env!("NIX_TARGET_SYSTEM").to_string(),
            priority: DEFAULT_PRIORITY,
        };

        BuildEnvNix::<NixAuth>::realise_base_and_store_batch(
            &[&catalog_pkg],
            &[&store_pkg],
            Span::current(),
            &Semaphore::new(1, 1),
        )
        .expect("all paths registered in Nix store — batch should be a no-op");
    }

    /// Batch substitution: paths may be missing but the package is valid and
    /// substitutable. Returns Ok whether via fast path (already cached) or batch.
    #[test]
    fn batch_succeeds_for_valid_packages() {
        let (catalog_pkg, _) =
            locked_package_catalog_from_mock(GENERATED_DATA.join("envs/hello/manifest.lock"));

        let store_pkg = LockedPackageStorePath {
            install_id: "git".to_string(),
            store_path: env!("GIT_PKG").to_string(),
            system: env!("NIX_TARGET_SYSTEM").to_string(),
            priority: DEFAULT_PRIORITY,
        };

        BuildEnvNix::<NixAuth>::realise_base_and_store_batch(
            &[&catalog_pkg],
            &[&store_pkg],
            Span::current(),
            &Semaphore::new(1, 1),
        )
        .expect("valid packages should realise via batch substitution or fast path");
    }

    /// Single failing package: batch fails → per-package fallback → Realise2.
    #[test]
    fn batch_single_failure_returns_realise2() {
        let pkg = invalid_catalog_pkg("hello", "a");

        let err = BuildEnvNix::<NixAuth>::realise_base_and_store_batch(
            &[&pkg],
            &[],
            Span::current(),
            &Semaphore::new(1, 1),
        )
        .expect_err("unrealisable package should return an error");

        assert!(
            matches!(err, BuildEnvError::Realise2 { .. }),
            "expected Realise2, got: {err}"
        );
    }

    /// Two failing packages: fallback collects both errors and returns Other with count.
    /// This exercises the I4 fix: all per-package errors are collected rather than
    /// short-circuiting on the first failure.
    #[test]
    fn batch_multiple_failures_returns_error_with_count() {
        let pkg1 = invalid_catalog_pkg("hello1", "a");
        let pkg2 = invalid_catalog_pkg("hello2", "b");

        let err = BuildEnvNix::<NixAuth>::realise_base_and_store_batch(
            &[&pkg1, &pkg2],
            &[],
            Span::current(),
            &Semaphore::new(1, 1),
        )
        .expect_err("two unrealisable packages should return an error");

        match &err {
            BuildEnvError::Other(msg) => {
                assert!(
                    msg.contains("2 packages"),
                    "expected '2 packages' in error message, got: {msg}"
                );
            },
            _ => panic!("expected BuildEnvError::Other, got: {err}"),
        }
    }
}

#[cfg(test)]
mod buildenv_tests {
    use std::collections::{BTreeMap, HashSet};
    use std::fs;
    use std::os::unix::fs::PermissionsExt;

    use flox_manifest::interfaces::AsTypedOnlyManifest;
    use flox_manifest::lockfile::test_helpers::fake_catalog_package_lock_with_outputs;
    use flox_manifest::parsed::latest::ManifestPackageDescriptor;
    use flox_manifest::raw::test_helpers::empty_test_migrated_manifest;
    use flox_test_utils::{GENERATED_DATA, MANUALLY_GENERATED};
    use floxhub_client::StoreInfoResponse;
    use tempfile::TempDir;
    use test_helpers::buildenv_instance;

    use super::*;
    use crate::providers::catalog::MockClient;

    trait PathExt {
        fn is_executable_file(&self) -> bool;
    }

    impl PathExt for Path {
        fn is_executable_file(&self) -> bool {
            self.is_file() && self.metadata().unwrap().permissions().mode() & 0o111 != 0
        }
    }

    static BUILDENV_RESULT_SIMPLE_PACKAGE: LazyLock<BuildEnvOutputs> = LazyLock::new(|| {
        let buildenv = buildenv_instance();
        let lockfile_path = GENERATED_DATA.join("envs/hello/manifest.lock");
        let client = MockClient::new();
        buildenv.build(&client, &lockfile_path, None, None).unwrap()
    });

    #[test]
    fn build_contains_binaries() {
        let result = &*BUILDENV_RESULT_SIMPLE_PACKAGE;
        let runtime = &result.run;
        assert!(runtime.join("bin/hello").exists());
        assert!(runtime.join("bin/hello").is_executable_file());

        let develop = result.dev.as_ref();
        assert!(develop.join("bin/hello").exists());
        assert!(develop.join("bin/hello").is_executable_file());
    }

    #[test]
    fn build_contains_activate_files() {
        let result = &*BUILDENV_RESULT_SIMPLE_PACKAGE;
        let runtime = &result.run;
        assert!(runtime.join("activate").exists());
        assert!(runtime.join("activate.d/zsh").exists());
        assert!(runtime.join("etc/profile.d").is_dir());

        let develop = &result.dev;
        assert!(develop.join("activate").exists());
        assert!(develop.join("activate.d/zsh").exists());
        assert!(develop.join("etc/profile.d").is_dir());
    }

    #[test]
    fn build_contains_lockfile() {
        let result = &*BUILDENV_RESULT_SIMPLE_PACKAGE;
        let runtime = &result.run;
        assert!(runtime.join("manifest.lock").exists());

        let develop = &result.dev;
        assert!(develop.join("manifest.lock").exists());
    }
    #[test]
    fn build_contains_build_script_and_output() {
        let buildenv = buildenv_instance();
        let lockfile_path = GENERATED_DATA.join("envs/build-noop/manifest.lock");
        let client = MockClient::new();
        let result = buildenv.build(&client, &lockfile_path, None, None).unwrap();

        let runtime = result.run.as_ref();
        let develop = result.dev.as_ref();
        let build_hello = result.manifest_build_runtimes.get("build-hello").unwrap();

        assert!(runtime.join("package-builds.d/hello").exists());
        assert!(develop.join("package-builds.d/hello").exists());
        assert!(build_hello.join("package-builds.d/hello").exists());
    }

    #[test]
    fn build_contains_on_activate_script() {
        let buildenv = buildenv_instance();
        let lockfile_path = GENERATED_DATA.join("envs/kitchen_sink/manifest.lock");
        let client = MockClient::new();
        let result = buildenv.build(&client, &lockfile_path, None, None).unwrap();

        let runtime = &result.run;
        assert!(runtime.join("activate.d/hook-on-activate").exists());
        assert!(!runtime.join("activate.d/hook-on-deactivate").exists());

        let develop = &result.dev;
        assert!(develop.join("activate.d/hook-on-activate").exists());
        assert!(!develop.join("activate.d/hook-on-deactivate").exists());
    }

    #[test]
    fn build_contains_on_deactivate_script() {
        // The generated kitchen_sink lockfile predates `hook.on-deactivate`,
        // so inject the field (and the schema version that introduced it)
        // instead of regenerating the mock data.
        let lockfile_path = GENERATED_DATA.join("envs/kitchen_sink/manifest.lock");
        let mut lockfile_json: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&lockfile_path).unwrap()).unwrap();
        let manifest = lockfile_json
            .get_mut("manifest")
            .and_then(|manifest| manifest.as_object_mut())
            .unwrap();
        manifest.insert("schema-version".into(), "1.15.0".into());
        manifest
            .get_mut("hook")
            .and_then(|hook| hook.as_object_mut())
            .unwrap()
            .insert("on-deactivate".into(), "echo running on-deactivate".into());

        let tempdir = tempfile::tempdir().unwrap();
        let lockfile_path = tempdir.path().join("manifest.lock");
        std::fs::write(&lockfile_path, lockfile_json.to_string()).unwrap();

        let buildenv = buildenv_instance();
        let client = MockClient::new();
        let result = buildenv.build(&client, &lockfile_path, None, None).unwrap();

        let runtime = &result.run;
        assert!(runtime.join("activate.d/hook-on-deactivate").exists());

        let develop = &result.dev;
        assert!(develop.join("activate.d/hook-on-deactivate").exists());
    }

    #[test]
    fn build_contains_profile_scripts() {
        let buildenv = buildenv_instance();
        let lockfile_path = GENERATED_DATA.join("envs/kitchen_sink/manifest.lock");
        let client = MockClient::new();
        let result = buildenv.build(&client, &lockfile_path, None, None).unwrap();

        for output in [&result.run, &result.dev] {
            for shell in ["common", "zsh", "fish", "bash", "tcsh"] {
                assert!(
                    output.join(format!("activate.d/profile-{shell}")).exists(),
                    "profile script 'activate.d/profile-{shell}' did not exist in output {}",
                    output.display()
                );
            }
        }
    }

    #[test]
    fn verify_contents_of_requisites_txt() {
        let result = &*BUILDENV_RESULT_SIMPLE_PACKAGE;

        let runtime = result.run.as_ref();
        let develop = result.dev.as_ref();

        for out_path in [runtime, develop] {
            let requisites_path = out_path.join("requisites.txt");
            assert!(requisites_path.exists());

            let requisites: HashSet<String> = std::fs::read_to_string(&requisites_path)
                .unwrap()
                .lines()
                .map(String::from)
                .collect();

            let output = Command::new("nix-store")
                .arg("-qR")
                .arg(out_path)
                .output()
                .expect("failed to execute process");

            assert!(output.status.success());

            let store_paths: HashSet<String> = String::from_utf8_lossy(&output.stdout)
                .lines()
                .map(String::from)
                .collect();

            assert_eq!(requisites, store_paths);
        }
    }

    #[test]
    fn detects_conflicting_packages() {
        let buildenv = buildenv_instance();
        let lockfile_path = GENERATED_DATA.join("envs/vim-vim-full-conflict.yaml");
        let client = MockClient::new();
        let result = buildenv.build(&client, &lockfile_path, None, None);
        let err = result.expect_err("conflicting packages should fail to build");
        assert!(
            is_deterministic_buildenv_conflict(&err),
            "a package conflict must be classified as deterministic so that it is not retried:\n\
            actual: {err}"
        );

        let BuildEnvError::Build(output) = err else {
            panic!("expected build to fail, got {}", err);
        };

        let expected = "> ❌ ERROR: 'vim' conflicts with 'vim-full'.";

        assert!(
            output.contains(expected),
            "expected output to contain a conflict message:\n\
            actual: {output}\n\
            expected: {expected}"
        );
    }

    /// Adds the given outputs of one package to the store, all providing
    /// `bin/collide`, and returns them keyed by output name.
    ///
    /// Adds directories rather than building a multi-output derivation:
    /// `nix store add` gives exact control over the store path names and
    /// needs no builder on `PATH`, which a bare `/bin/sh` derivation has in
    /// neither sandbox. The paths are content-addressed, so repeated runs
    /// reuse the same two, and nothing roots them.
    ///
    /// The version is date-shaped because that is the case an output name
    /// cannot be recovered from: `parseStorePath` in `buildenv/builder.pl`
    /// splits on the first `-` followed by a digit, so `-dev` lands inside
    /// the version of `collide-2024-07-02-dev` and reads no differently from
    /// the `-02` before it. A message that still names `dev` can only have
    /// taken it from the lockfile.
    fn add_conflicting_outputs_to_store(outputs: &[&str]) -> BTreeMap<String, String> {
        let sources = TempDir::new().unwrap();
        outputs
            .iter()
            .map(|&output| {
                let source = sources.path().join(output);
                fs::create_dir_all(source.join("bin")).unwrap();
                // Differing contents so that the paths collide even when
                // `checkCollisionContents` is enabled.
                fs::write(source.join("bin/collide"), output).unwrap();

                // Nix names the primary output after the package and suffixes
                // every other output with its own name.
                let name = match output {
                    "out" => "collide-2024-07-02".to_string(),
                    other => format!("collide-2024-07-02-{other}"),
                };
                let added = nix_base_command()
                    .args(["store", "add", "--name", &name])
                    .arg(&source)
                    .output()
                    .unwrap();
                assert!(
                    added.status.success(),
                    "failed to add '{name}' to the store: {}",
                    String::from_utf8_lossy(&added.stderr)
                );

                let store_path = String::from_utf8(added.stdout).unwrap().trim().to_string();
                (output.to_string(), store_path)
            })
            .collect()
    }

    /// Writes a lockfile installing [add_conflicting_outputs_to_store] under an
    /// install ID that deliberately differs from the package name, so that a
    /// message naming the install ID can only have read it from the lockfile
    /// rather than parsed it back out of the store path.
    ///
    /// The outputs are selected by name rather than with `outputs = "all"`,
    /// which is how a user hits this, because only the explicit list fixes the
    /// order in which `builder.pl` links them. Both spellings reach the same
    /// collision, but `"all"` is an unordered hash lookup in `builder.pl`, so
    /// it leaves which output is reported first up to Perl.
    fn lockfile_with_conflicting_outputs(dir: &Path) -> PathBuf {
        let outputs = ["out", "dev"];
        let (mut descriptor, mut locked) =
            fake_catalog_package_lock_with_outputs("my_tool", "collide", &outputs);
        let ManifestPackageDescriptor::Catalog(ref mut catalog_descriptor) = descriptor else {
            panic!("expected a catalog descriptor");
        };
        catalog_descriptor.outputs = Some(SelectedOutputs::Specific(
            outputs.iter().map(|o| o.to_string()).collect(),
        ));
        catalog_descriptor.systems = Some(vec![env!("NIX_TARGET_SYSTEM").to_string()]);
        locked.system = env!("NIX_TARGET_SYSTEM").to_string();
        locked.outputs = add_conflicting_outputs_to_store(&outputs);

        let mut manifest = empty_test_migrated_manifest();
        manifest
            .as_latest_schema_mut()
            .install
            .inner_mut()
            .insert("my_tool".to_string(), descriptor);

        let lockfile = Lockfile {
            manifest: manifest.as_latest_schema().as_typed_only(),
            packages: vec![locked.into()],
            ..Default::default()
        };

        let path = dir.join("manifest.lock");
        fs::write(&path, serde_json::to_string_pretty(&lockfile).unwrap()).unwrap();
        path
    }

    /// Two outputs of a single installed package are reported as a conflict
    /// between that package's outputs, named by install ID.
    #[test]
    fn detects_conflicting_outputs_of_one_package() {
        let buildenv = buildenv_instance();
        let dir = TempDir::new().unwrap();
        let lockfile_path = lockfile_with_conflicting_outputs(dir.path());
        let client = MockClient::new();
        let result = buildenv.build(&client, &lockfile_path, None, None);
        let err = result.expect_err("conflicting outputs should fail to build");
        assert!(
            is_deterministic_buildenv_conflict(&err),
            "an output conflict must be classified as deterministic so that it is not retried:\n\
            actual: {err}"
        );

        let BuildEnvError::Build(output) = err else {
            panic!("expected build to fail, got {}", err);
        };

        let expected = "> ❌ ERROR: 'my_tool^out' conflicts with 'my_tool^dev'. Both outputs of the same package provide the file 'bin/collide'";

        assert!(
            output.contains(expected),
            "expected output to contain an output conflict message:\n\
            actual: {output}\n\
            expected: {expected}"
        );
    }

    #[test]
    fn resolves_conflicting_packages_with_priority() {
        let buildenv = buildenv_instance();
        let lockfile_path = GENERATED_DATA.join("envs/vim-vim-full-conflict-resolved.yaml");
        let client = MockClient::new();
        let result = buildenv.build(&client, &lockfile_path, None, None);
        assert!(
            result.is_ok(),
            "conflicting packages should be resolved by priority: {}",
            result.unwrap_err()
        );
    }

    /// Older versions of Flox rendered unspecified script fields as `null` in
    /// the lockfile, which we should still support building and re-locking.
    #[test]
    fn null_script_fields() {
        let buildenv = buildenv_instance();
        let lockfile_path = MANUALLY_GENERATED.join("buildenv/lockfiles/null_fields/manifest.lock");
        let client = MockClient::new();
        let result = buildenv.build(&client, &lockfile_path, None, None);
        assert!(
            result.is_ok(),
            "environment should render successfully: {}",
            result.unwrap_err()
        );
    }

    /// Single quotes in variables should be escaped.
    /// Similarly accidentally escaped single quotes like
    ///
    /// ```text
    /// [vars]
    /// singlequoteescaped = "\\'baz"
    /// ```
    /// should be escaped and printed as   `\'baz` (literally)
    #[test]
    fn environment_escapes_variables() {
        let buildenv = buildenv_instance();
        let lockfile_path = MANUALLY_GENERATED.join("buildenv/lockfiles/vars_escape/manifest.lock");
        let client = MockClient::new();
        let result = buildenv.build(&client, &lockfile_path, None, None).unwrap();

        let runtime = result.run.as_ref();
        let develop = result.dev.as_ref();

        for envrc_path in [
            runtime.join("activate.d/envrc"),
            develop.join("activate.d/envrc"),
        ] {
            assert!(envrc_path.exists());
            let content = std::fs::read_to_string(&envrc_path).unwrap();
            assert!(content.contains(r#"export singlequotes="'bar'""#));
            assert!(content.contains(r#"export singlequoteescaped="\'baz""#));
        }
    }

    /// A variable that references another `[vars]` entry must be exported after
    /// the entry it references, even when it sorts alphabetically before it.
    #[test]
    fn renders_vars_in_dependency_order() {
        let buildenv = buildenv_instance();
        let lockfile_path = MANUALLY_GENERATED.join("buildenv/lockfiles/vars_order/manifest.lock");
        let client = MockClient::new();
        let result = buildenv.build(&client, &lockfile_path, None, None).unwrap();

        let runtime = result.run.as_ref();
        let develop = result.dev.as_ref();

        for envrc_path in [
            runtime.join("activate.d/envrc"),
            develop.join("activate.d/envrc"),
        ] {
            let content = std::fs::read_to_string(&envrc_path).unwrap();
            let omega = content
                .find(r#"export omega="base""#)
                .expect("omega is exported");
            let alpha = content
                .find(r#"export alpha="${omega}-x""#)
                .expect("alpha is exported");
            assert!(
                omega < alpha,
                "omega must be exported before alpha:\n{content}"
            );
        }
    }

    /// A reference cycle in `[vars]` is rejected before any build work, with a
    /// dedicated error rather than an opaque activation-time failure.
    #[test]
    fn rejects_vars_reference_cycle() {
        let buildenv = buildenv_instance();
        let lockfile_path = MANUALLY_GENERATED.join("buildenv/lockfiles/vars_cycle/manifest.lock");
        let client = MockClient::new();
        let result = buildenv.build(&client, &lockfile_path, None, None);
        assert!(
            matches!(result, Err(BuildEnvError::VarsCycle { .. })),
            "expected a vars cycle error, got: {result:?}"
        );
    }

    #[test]
    fn verify_build_closure_contains_only_toplevel_packages() {
        let buildenv = buildenv_instance();
        let lockfile_path = GENERATED_DATA.join("envs/build-runtime-all-toplevel.yaml");
        let client = MockClient::new();
        let result = buildenv.build(&client, &lockfile_path, None, None).unwrap();

        let runtime = result.run.as_ref();
        let develop = result.dev.as_ref();
        let build_myhello = result.manifest_build_runtimes.get("build-myhello").unwrap();

        assert!(runtime.join("bin/hello").is_executable_file());
        assert!(develop.join("bin/hello").is_executable_file());
        assert!(build_myhello.join("bin/hello").is_executable_file());

        assert!(runtime.join("bin/coreutils").is_executable_file());
        assert!(develop.join("bin/coreutils").is_executable_file());
        assert!(build_myhello.join("bin/coreutils").is_executable_file());

        assert!(runtime.join("bin/vim").is_executable_file());
        assert!(develop.join("bin/vim").is_executable_file());
        assert!(!build_myhello.join("bin/vim").exists());
    }

    #[test]
    fn verify_build_closure_contains_only_hello_with_runtime_packages_attribute() {
        let buildenv = buildenv_instance();
        let lockfile_path = GENERATED_DATA.join("envs/build-runtime-packages-only-hello.yaml");
        let client = MockClient::new();
        let result = buildenv.build(&client, &lockfile_path, None, None).unwrap();

        let runtime = result.run.as_ref();
        let develop = result.dev.as_ref();
        let build_myhello = result.manifest_build_runtimes.get("build-myhello").unwrap();

        assert!(runtime.join("bin/hello").is_executable_file());
        assert!(develop.join("bin/hello").is_executable_file());
        assert!(build_myhello.join("bin/hello").is_executable_file());

        assert!(runtime.join("bin/coreutils").is_executable_file());
        assert!(develop.join("bin/coreutils").is_executable_file());
        assert!(!build_myhello.join("bin/coreutils").exists());

        assert!(runtime.join("bin/vim").is_executable_file());
        assert!(develop.join("bin/vim").is_executable_file());
        assert!(!build_myhello.join("bin/vim").exists());
    }

    #[test]
    fn verify_build_closure_can_only_select_toplevel_packages_from_runtime_packages_attribute() {
        let buildenv = buildenv_instance();
        let lockfile_path = GENERATED_DATA.join("envs/build-runtime-packages-not-toplevel.yaml");
        let client = MockClient::new();
        let result = buildenv.build(&client, &lockfile_path, None, None);
        let err = result.expect_err("build should fail if non-toplevel packages are selected");

        let BuildEnvError::Build(output) = err else {
            panic!("expected build to fail, got {}", err);
        };

        let expected = "❌ ERROR: package 'vim' is not in 'toplevel' pkg-group";

        assert!(
            output.contains(expected),
            "expected output to contain an error message\n\
            actual: {output}\n\
            expected: {expected}"
        );
    }

    #[test]
    fn verify_build_closure_cannot_select_nonexistent_packages_in_runtime_packages_attribute() {
        let buildenv = buildenv_instance();
        let lockfile_path = GENERATED_DATA.join("envs/build-runtime-packages-not-found.yaml");
        let client = MockClient::new();
        let result = buildenv.build(&client, &lockfile_path, None, None);
        let err = result.expect_err("build should fail if nonexistent packages are selected");

        let BuildEnvError::Build(output) = err else {
            panic!("expected build to fail, got {}", err);
        };

        let expected = "❌ ERROR: package 'goodbye' not found in '[install]' section of manifest";

        assert!(
            output.contains(expected),
            "expected output to contain an error message\n\
            actual: {output}\n\
            expected: {expected}"
        );
    }

    /// A namespaced package (pkg-path `floxexamples/hello`) has an install_id
    /// (`myhello`) that differs from its attr_path (`hello`). The old code
    /// compared attr_path against pkg-path, so both mismatched and the build
    /// failed with "package 'myhello' is not in 'toplevel' pkg-group". This
    /// test verifies that matching on install_id fixes the regression.
    #[test]
    fn verify_build_closure_accepts_namespaced_package_in_runtime_packages() {
        let buildenv = buildenv_instance();
        let lockfile_path = MANUALLY_GENERATED
            .join("buildenv/lockfiles/runtime-packages-namespaced-hello/manifest.lock");

        // A namespaced package is a custom catalog package, so the build asks
        // the catalog where to download it unless it is already in the local
        // store. Answer that query rather than relying on some other test
        // having realised the same store path first. `hello` itself comes
        // from nixpkgs, so the public cache serves it.
        let lockfile =
            Lockfile::read_from_file(&CanonicalPath::new(&lockfile_path).unwrap()).unwrap();
        let items = lockfile
            .packages
            .iter()
            .filter_map(|pkg| match pkg {
                LockedPackage::Catalog(p) if p.install_id == "myhello" => Some(p),
                _ => None,
            })
            .flat_map(|p| p.outputs.values().cloned())
            .map(|store_path| {
                (store_path, vec![StoreInfo {
                    url: Some("https://cache.nixos.org".to_string()),
                    auth: None,
                    catalog: None,
                    package: None,
                    public_keys: None,
                }])
            })
            .collect();
        let mut client = MockClient::new();
        client.push_store_info_response(StoreInfoResponse { items });

        let result = buildenv.build(&client, &lockfile_path, None, None).unwrap();

        let runtime = result.run.as_ref();
        let develop = result.dev.as_ref();
        let build_myhello = result.manifest_build_runtimes.get("build-myhello").unwrap();

        // The namespaced hello package (install_id=myhello, attr_path=hello,
        // pkg-path=floxexamples/hello) must appear in all closures.
        assert!(runtime.join("bin/hello").is_executable_file());
        assert!(develop.join("bin/hello").is_executable_file());
        assert!(build_myhello.join("bin/hello").is_executable_file());

        // coreutils is in toplevel but not listed in runtime-packages, so it
        // must be absent from the build closure while present in run/dev.
        assert!(runtime.join("bin/coreutils").is_executable_file());
        assert!(develop.join("bin/coreutils").is_executable_file());
        assert!(!build_myhello.join("bin/coreutils").exists());
    }

    #[test]
    fn default_outputs_include_man() {
        let buildenv = buildenv_instance();
        let client = MockClient::new();

        // Get a v2 lockfile with no outputs specified (should use outputs_to_install)
        let lockfile_path = GENERATED_DATA.join("envs/bash_v1_10_0_default/manifest.lock");

        let result = buildenv.build(&client, &lockfile_path, None, None);
        assert!(
            result.is_ok(),
            "environment should build successfully: {}",
            result.as_ref().unwrap_err()
        );

        let outputs = result.unwrap();
        let runtime = outputs.run.as_ref();
        let develop = outputs.dev.as_ref();

        // For the `bash` package the full list of outputs is:
        //
        // - out (bin/bash)
        // - man (share/man)
        // - info (share/info)
        // - doc (share/doc)
        // - dev (include)
        //
        // and `outputs_to_install` is:
        //
        // - out
        // - man
        //
        // So we expect "out" and "man" to be included by default
        assert!(
            runtime.join("bin/bash").exists(),
            "bin/bash should exist in runtime closure"
        );
        assert!(
            develop.join("bin/bash").exists(),
            "bin/bash should exist in develop closure"
        );
        assert!(
            runtime.join("share/man").exists(),
            "share/man should exist in runtime closure"
        );
        assert!(
            develop.join("share/man").exists(),
            "share/man should exist in develop closure"
        );
        // Directories from other outputs shouldn't exist
        assert!(
            !runtime.join("share/info").exists(),
            "share/info should not exist in runtime environment with default outputs"
        );
        assert!(
            !develop.join("share/info").exists(),
            "share/info should not exist in develop environment with default outputs"
        );
        assert!(
            !runtime.join("share/doc").exists(),
            "share/doc should not exist in runtime environment with default outputs"
        );
        assert!(
            !develop.join("share/doc").exists(),
            "share/doc should not exist in develop environment with default outputs"
        );
        assert!(
            !runtime.join("include").exists(),
            "include should not exist in runtime environment with default outputs"
        );
        // Dev mode always creates lib/ and include/ so LIBRARY_PATH/CPATH
        // don't point at missing paths (DEV-370). When the package's dev
        // output isn't selected, the directory must be empty — a non-empty
        // include/ here would mean the dev output's headers leaked in.
        assert!(
            develop.join("include").exists(),
            "include should exist in develop environment (DEV-370)"
        );
        assert!(
            fs::read_dir(develop.join("include"))
                .expect("include should be readable")
                .next()
                .is_none(),
            "include should be empty in develop environment with default outputs"
        );
        // lib/ exists for the same reason as include/. No emptiness check:
        // a selected "out" output can place shared libraries in lib/.
        assert!(
            develop.join("lib").exists(),
            "lib should exist in develop environment (DEV-370)"
        );
    }

    #[test]
    fn all_outputs_includes_info() {
        let buildenv = buildenv_instance();
        let client = MockClient::new();

        // Get a v2 lockfile with outputs = "all"
        let lockfile_path = GENERATED_DATA.join("envs/bash_v1_10_0_all/manifest.lock");

        let result = buildenv.build(&client, &lockfile_path, None, None);
        assert!(
            result.is_ok(),
            "environment should build successfully: {}",
            result.as_ref().unwrap_err()
        );

        let outputs = result.unwrap();
        let runtime = outputs.run.as_ref();
        let develop = outputs.dev.as_ref();

        // For the `bash` package the full list of outputs is:
        //
        // - out (bin/bash)
        // - man (share/man)
        // - info (share/info)
        // - doc (share/doc)
        // - dev (include)
        assert!(
            runtime.join("bin/bash").exists(),
            "bin/bash should exist in runtime environment with outputs='all'"
        );
        assert!(
            develop.join("bin/bash").exists(),
            "bin/bash should exist in develop environment with outputs='all'"
        );
        assert!(
            runtime.join("share/man").exists(),
            "share/man should exist in runtime environment with outputs='all'"
        );
        assert!(
            develop.join("share/man").exists(),
            "share/man should exist in develop environment with outputs='all'"
        );
        assert!(
            runtime.join("share/info").exists(),
            "share/info should exist in runtime environment with outputs='all'"
        );
        assert!(
            develop.join("share/info").exists(),
            "share/info should exist in develop environment with outputs='all'"
        );
        assert!(
            runtime.join("share/doc").exists(),
            "share/doc should exist in runtime environment with outputs='all'"
        );
        assert!(
            develop.join("share/doc").exists(),
            "share/doc should exist in develop environment with outputs='all'"
        );
        assert!(
            runtime.join("include").exists(),
            "include should exist in runtime environment with outputs='all'"
        );
        assert!(
            develop.join("include").exists(),
            "include should exist in develop environment with outputs='all'"
        );
    }

    #[test]
    fn outputs_out_only_excludes_others() {
        let buildenv = buildenv_instance();
        let client = MockClient::new();

        // Get a v2 lockfile with outputs = ["out"]
        let lockfile_path = GENERATED_DATA.join("envs/bash_v1_10_0_out/manifest.lock");

        let result = buildenv.build(&client, &lockfile_path, None, None);
        assert!(
            result.is_ok(),
            "environment should build successfully: {}",
            result.as_ref().unwrap_err()
        );

        let outputs = result.unwrap();
        let runtime = outputs.run.as_ref();
        let develop = outputs.dev.as_ref();

        // For the `bash` package the full list of outputs is:
        //
        // - out (bin/bash)
        // - man (share/man)
        // - info (share/info)
        // - doc (share/doc)
        // - dev (include)
        //
        // Since we're only including "out", none of the other directories
        // should exist
        assert!(
            runtime.join("bin/bash").exists(),
            "bin/bash should exist in runtime environment with outputs=['out']"
        );
        assert!(
            develop.join("bin/bash").exists(),
            "bin/bash should exist in develop environment with outputs=['out']"
        );
        assert!(
            !runtime.join("share/man").exists(),
            "share/man should not exist in runtime environment with outputs=['out']"
        );
        assert!(
            !develop.join("share/man").exists(),
            "share/man should not exist in develop environment with outputs=['out']"
        );
        assert!(
            !runtime.join("share/info").exists(),
            "share/info should not exist in runtime environment with outputs=['out']"
        );
        assert!(
            !develop.join("share/info").exists(),
            "share/info should not exist in develop environment with outputs=['out']"
        );
        assert!(
            !runtime.join("share/doc").exists(),
            "share/doc should not exist in runtime environment with outputs=['out']"
        );
        assert!(
            !develop.join("share/doc").exists(),
            "share/doc should not exist in develop environment with outputs=['out']"
        );
        assert!(
            !runtime.join("include").exists(),
            "include should not exist in runtime environment with outputs=['out']"
        );
        // Dev mode always creates lib/ and include/ (DEV-370). With only the
        // "out" output selected, the dev output's include/ is not linked, so
        // the directory exists but must be empty.
        assert!(
            develop.join("include").exists(),
            "include should exist in develop environment (DEV-370)"
        );
        assert!(
            fs::read_dir(develop.join("include"))
                .expect("include should be readable")
                .next()
                .is_none(),
            "include should be empty in develop environment with outputs=['out']"
        );
        // lib/ exists for the same reason as include/. No emptiness check:
        // a selected "out" output can place shared libraries in lib/.
        assert!(
            develop.join("lib").exists(),
            "lib should exist in develop environment (DEV-370)"
        );
    }
}

#[cfg(test)]
mod join_realise_results_tests {
    use super::*;

    #[test]
    fn all_succeed() {
        let result = std::thread::scope(|s| {
            let handles = vec![s.spawn(|| Ok::<(), BuildEnvError>(())), s.spawn(|| Ok(()))];
            join_realise_results(handles)
        });
        assert!(result.is_ok());
    }

    #[test]
    fn single_error_is_returned() {
        let result = std::thread::scope(|s| {
            let handles = vec![
                s.spawn(|| Ok::<(), BuildEnvError>(())),
                s.spawn(|| {
                    Err(BuildEnvError::UntrustedPackage(UntrustedPackageError {
                        install_id: "pkg".into(),
                        expected_keys: vec![],
                    }))
                }),
                s.spawn(|| Ok::<(), BuildEnvError>(())),
            ];
            join_realise_results(handles)
        });
        assert!(
            matches!(result, Err(BuildEnvError::UntrustedPackage(_))),
            "got {result:?}"
        );
    }

    #[test]
    fn first_error_in_join_order_wins() {
        let result = std::thread::scope(|s| {
            let handles = vec![
                s.spawn(|| Err::<(), BuildEnvError>(BuildEnvError::NixCopyError("first".into()))),
                s.spawn(|| {
                    Err(BuildEnvError::UntrustedPackage(UntrustedPackageError {
                        install_id: "second".into(),
                        expected_keys: vec![],
                    }))
                }),
                s.spawn(|| Err(BuildEnvError::Other("third".into()))),
            ];
            join_realise_results(handles)
        });
        assert!(
            matches!(result, Err(BuildEnvError::NixCopyError(_))),
            "got {result:?}"
        );
    }

    #[test]
    fn errors_take_precedence_over_panics() {
        let result = std::thread::scope(|s| {
            let handles = vec![
                s.spawn(|| -> Result<(), BuildEnvError> { panic!("boom") }),
                s.spawn(|| {
                    Err(BuildEnvError::UntrustedPackage(UntrustedPackageError {
                        install_id: "pkg".into(),
                        expected_keys: vec![],
                    }))
                }),
            ];
            join_realise_results(handles)
        });
        assert!(
            matches!(result, Err(BuildEnvError::UntrustedPackage(_))),
            "got {result:?}"
        );
    }

    #[test]
    fn panic_reported_when_no_errors() {
        let result = std::thread::scope(|s| {
            let handles = vec![
                s.spawn(|| Ok::<(), BuildEnvError>(())),
                s.spawn(|| -> Result<(), BuildEnvError> { panic!("boom") }),
            ];
            join_realise_results(handles)
        });
        assert!(
            matches!(result, Err(BuildEnvError::Other(_))),
            "got {result:?}"
        );
    }
}

#[cfg(test)]
mod current_system_check_tests {
    use flox_core::Version;
    use flox_manifest::interfaces::AsTypedOnlyManifest;
    use flox_manifest::lockfile::test_helpers::{
        fake_catalog_package_lock,
        fake_flake_installable_lock,
        fake_store_path_lock,
    };
    use flox_manifest::parsed::latest::{ManifestLatest, ManifestPackageDescriptor};
    use flox_manifest::raw::test_helpers::mk_test_manifest_from_contents;
    use flox_manifest::test_helpers::with_latest_schema;
    use indoc::indoc;

    use super::*;

    fn lockfile_with_packages(manifest: &ManifestLatest, packages: Vec<LockedPackage>) -> Lockfile {
        Lockfile {
            version: Version::<1>,
            manifest: manifest.as_typed_only(),
            packages,
            compose: None,
        }
    }

    fn manifest_and_catalog_lock(
        package_systems: Option<Vec<System>>,
        options_systems: Option<Vec<System>>,
    ) -> (ManifestLatest, LockedPackage) {
        // [fake_catalog_package_lock] locks for aarch64-darwin.
        let (install_id, mut descriptor, locked) = fake_catalog_package_lock("hello", None);
        let ManifestPackageDescriptor::Catalog(catalog_descriptor) = &mut descriptor else {
            unreachable!("the fake catalog package must have a catalog descriptor")
        };
        catalog_descriptor.systems = package_systems;

        let mut manifest = ManifestLatest::default();
        manifest.options.systems = options_systems;
        manifest.install.inner_mut().insert(install_id, descriptor);
        (manifest, locked.into())
    }

    /// An environment without any packages is legitimate and must build.
    #[test]
    fn allows_environment_without_packages() {
        let manifest = ManifestLatest::default();
        let lockfile = lockfile_with_packages(&manifest, vec![]);
        assert!(check_lockfile_has_current_system(&lockfile, "x86_64-linux").is_ok());
    }

    #[test]
    fn allows_implicitly_scoped_package_for_current_system() {
        let (manifest, locked) = manifest_and_catalog_lock(None, None);
        let lockfile = lockfile_with_packages(&manifest, vec![locked]);
        assert!(check_lockfile_has_current_system(&lockfile, "aarch64-darwin").is_ok());
    }

    #[test]
    fn allows_package_explicitly_scoped_to_another_system() {
        let (manifest, locked) =
            manifest_and_catalog_lock(Some(vec!["aarch64-darwin".to_string()]), None);
        let lockfile = lockfile_with_packages(&manifest, vec![locked]);
        assert!(check_lockfile_has_current_system(&lockfile, "x86_64-linux").is_ok());
    }

    #[test]
    fn allows_when_options_systems_is_set() {
        let (manifest, locked) =
            manifest_and_catalog_lock(None, Some(vec!["x86_64-linux".to_string()]));
        let lockfile = lockfile_with_packages(&manifest, vec![locked]);
        assert!(check_lockfile_has_current_system(&lockfile, "x86_64-linux").is_ok());
    }

    #[test]
    fn missing_host_lock_for_store_path_is_allowed_only_with_explicit_package_systems() {
        let (_, _, darwin_store_path) = fake_store_path_lock("probe");
        let manifest = mk_test_manifest_from_contents(with_latest_schema(indoc! {r#"
            [install.probe_install_id]
            store-path = "/nix/store/probe"
            systems = ["aarch64-darwin"]
        "#}));
        let lockfile = lockfile_with_packages(manifest.as_latest_schema(), vec![
            darwin_store_path.clone().into(),
        ]);
        assert!(check_lockfile_has_current_system(&lockfile, "x86_64-linux").is_ok());

        let manifest = mk_test_manifest_from_contents(with_latest_schema(
            "install.probe_install_id.store-path = '/nix/store/probe'",
        ));
        let lockfile =
            lockfile_with_packages(manifest.as_latest_schema(), vec![darwin_store_path.into()]);
        assert!(matches!(
            check_lockfile_has_current_system(&lockfile, "x86_64-linux"),
            Err(BuildEnvError::LockfileMissingCurrentSystem { .. })
        ));
    }

    #[test]
    fn implicitly_scoped_flake_requires_a_host_lock() {
        let (_, _, darwin_flake) = fake_flake_installable_lock("flake");
        let manifest = mk_test_manifest_from_contents(with_latest_schema(
            "install.flake_install_id.flake = 'github:nowhere/exciting#flake'",
        ));
        let lockfile =
            lockfile_with_packages(manifest.as_latest_schema(), vec![darwin_flake.into()]);

        assert!(check_lockfile_has_current_system(&lockfile, "aarch64-darwin").is_ok());
        let err = check_lockfile_has_current_system(&lockfile, "x86_64-linux").unwrap_err();
        let BuildEnvError::LockfileMissingCurrentSystem {
            system,
            locked_systems,
        } = err
        else {
            panic!("expected a missing flake lock on Linux, got {err:?}");
        };
        assert_eq!(
            (system, locked_systems),
            ("x86_64-linux".into(), vec!["aarch64-darwin".into()])
        );
    }

    /// A lockfile whose packages are all locked for other systems must not
    /// silently build an environment with no packages.
    #[test]
    fn errors_when_implicitly_scoped_packages_are_only_locked_for_other_systems() {
        let (manifest, locked) = manifest_and_catalog_lock(None, None);
        let lockfile = lockfile_with_packages(&manifest, vec![locked]);

        let err = check_lockfile_has_current_system(&lockfile, "x86_64-linux").unwrap_err();
        let BuildEnvError::LockfileMissingCurrentSystem {
            system,
            locked_systems,
        } = err
        else {
            panic!("expected LockfileMissingCurrentSystem, got {err:?}");
        };
        assert_eq!(
            (system, locked_systems),
            ("x86_64-linux".to_string(), vec![
                "aarch64-darwin".to_string()
            ])
        );
    }
}

#[cfg(test)]
mod materialise_retry_tests {
    use std::cell::Cell;
    use std::collections::HashMap;
    use std::path::PathBuf;

    use test_helpers::init_tracing;

    use super::*;

    fn fake_outputs() -> BuildEnvOutputs {
        BuildEnvOutputs {
            dev: BuiltStorePath(PathBuf::from("/nix/store/fake-develop")),
            run: BuiltStorePath(PathBuf::from("/nix/store/fake-runtime")),
            manifest_build_runtimes: HashMap::new(),
        }
    }

    #[test]
    fn succeeds_on_first_attempt_when_paths_present() {
        init_tracing();
        let result = materialise_with_retry(|| Ok(()), Vec::new, Vec::new, || Ok(fake_outputs()));
        assert_eq!(result.unwrap(), fake_outputs());
    }

    // --- pre-build GC detection (missing paths before build_env) ---

    #[test]
    fn retries_when_paths_missing_before_build_env_then_succeeds() {
        init_tracing();
        // missing_paths call count:
        //   attempt 1: pre-build → missing (GC detected, retry)
        //   attempt 2: pre-build → present
        let call = Cell::new(0usize);
        let realise_calls = Cell::new(0usize);
        let result = materialise_with_retry(
            || {
                realise_calls.set(realise_calls.get() + 1);
                Ok(())
            },
            || {
                call.set(call.get() + 1);
                if call.get() == 1 {
                    vec!["/nix/store/aaaa-missing".to_string()]
                } else {
                    vec![]
                }
            },
            Vec::new,
            || Ok(fake_outputs()),
        );
        assert_eq!(result.unwrap(), fake_outputs());
        assert_eq!(
            realise_calls.get(),
            2,
            "realise must be called on each attempt"
        );
    }

    #[test]
    fn materialisation_failed_when_paths_always_missing_before_build_env() {
        init_tracing();
        let missing = vec![
            "/nix/store/aaaa-missing".to_string(),
            "/nix/store/bbbb-missing".to_string(),
        ];
        let result = materialise_with_retry(
            || Ok(()),
            || missing.clone(),
            Vec::new,
            || Ok(fake_outputs()),
        );
        match result.unwrap_err() {
            BuildEnvError::MaterialisationFailed { attempts, paths } => {
                assert_eq!(attempts, 3);
                assert_eq!(paths, "/nix/store/aaaa-missing\n  /nix/store/bbbb-missing");
            },
            e => panic!("expected MaterialisationFailed, got {e:?}"),
        }
    }

    // --- post-build GC detection (missing paths discovered after build_env fails) ---

    #[test]
    fn retries_when_gc_detected_after_build_env_failure() {
        init_tracing();
        // Sequence:
        //   attempt 1: pre-build → present; build_env → Err; post-build → missing (GC, retry)
        //   attempt 2: pre-build → present; build_env → Ok
        let missing_call = Cell::new(0usize);
        let realise_calls = Cell::new(0usize);
        let build_calls = Cell::new(0usize);
        let result = materialise_with_retry(
            || {
                realise_calls.set(realise_calls.get() + 1);
                Ok(())
            },
            || {
                missing_call.set(missing_call.get() + 1);
                match missing_call.get() {
                    1 => vec![],                                      // pre-build attempt 1: present
                    2 => vec!["/nix/store/aaaa-missing".to_string()], // post-build attempt 1: GC!
                    _ => vec![], // pre-build attempt 2: present
                }
            },
            Vec::new,
            || {
                build_calls.set(build_calls.get() + 1);
                if build_calls.get() == 1 {
                    Err(BuildEnvError::Build("nix build failed".to_string()))
                } else {
                    Ok(fake_outputs())
                }
            },
        );
        assert_eq!(result.unwrap(), fake_outputs());
        assert_eq!(
            realise_calls.get(),
            2,
            "realise must be called on each attempt"
        );
        assert_eq!(build_calls.get(), 2);
    }

    #[test]
    fn materialisation_failed_when_gc_detected_after_build_env_on_final_attempt() {
        init_tracing();
        // Paths always disappear after build_env fails — exhausts all retries.
        let missing_call = Cell::new(0usize);
        let result: Result<BuildEnvOutputs, _> = materialise_with_retry(
            || Ok(()),
            || {
                missing_call.set(missing_call.get() + 1);
                // pre-build checks always show paths present; post-build always missing
                if missing_call.get().is_multiple_of(2) {
                    vec!["/nix/store/aaaa-missing".to_string()]
                } else {
                    vec![]
                }
            },
            Vec::new,
            || Err(BuildEnvError::Build("nix build failed".to_string())),
        );
        match result.unwrap_err() {
            BuildEnvError::MaterialisationFailed { attempts, paths } => {
                assert_eq!(attempts, 3);
                assert_eq!(paths, "/nix/store/aaaa-missing");
            },
            e => panic!("expected MaterialisationFailed, got {e:?}"),
        }
    }

    #[test]
    fn build_env_error_exhausts_retries_when_paths_confirmed_present() {
        init_tracing();
        // build_env always fails and re-stat always shows nothing missing.
        // nix path-info (called with an empty expected_paths list) returns no
        // null paths, so we cannot distinguish a genuine deterministic failure
        // from the DB-registration race window.  The loop must use all retries
        // before propagating the error.
        let realise_calls = Cell::new(0usize);
        let build_calls = Cell::new(0usize);
        let result: Result<BuildEnvOutputs, _> = materialise_with_retry(
            || {
                realise_calls.set(realise_calls.get() + 1);
                Ok(())
            },
            Vec::new, // paths always present
            Vec::new,
            || {
                build_calls.set(build_calls.get() + 1);
                Err(BuildEnvError::Build("deterministic failure".to_string()))
            },
        );
        match result.unwrap_err() {
            BuildEnvError::Build(msg) => assert_eq!(msg, "deterministic failure"),
            e => panic!("expected Build, got {e:?}"),
        }
        assert_eq!(
            realise_calls.get(),
            3,
            "must exhaust all retries before propagating"
        );
        assert_eq!(build_calls.get(), 3, "build_env must be retried");
    }

    // --- deterministic conflict short-circuit ---

    #[test]
    fn deterministic_buildenv_conflict_short_circuits() {
        init_tracing();
        // build_env always returns a conflict error containing one of the
        // builder.pl resolution hints. realise and missing_paths are
        // wired to never block progress so the conflict is the only
        // reason for failure.
        let cases = [
            (
                "cross-package conflict",
                "environment> ❌ ERROR: 'vim' conflicts with 'vim-full'. \
                 Both packages provide the file 'bin/ex'\nenvironment> \
                 \nenvironment> Resolve by uninstalling one of the \
                 conflicting packages or setting the priority of the \
                 preferred package to a value lower than '5'",
            ),
            (
                "same-package output conflict",
                "environment> ❌ ERROR: 'nodejs^dev' conflicts with \
                 'nodejs^out'. Both outputs of the same package provide \
                 the file 'include/node/node.h'\nenvironment> \
                 \nenvironment> Resolve by uninstalling one of the \
                 conflicting outputs from 'nodejs'",
            ),
        ];
        for (case, conflict_stderr) in cases {
            let realise_calls = Cell::new(0usize);
            let build_calls = Cell::new(0usize);
            let conflict_stderr = conflict_stderr.to_string();
            let result: Result<(), _> = materialise_with_retry(
                || {
                    realise_calls.set(realise_calls.get() + 1);
                    Ok(())
                },
                Vec::new, // paths always present
                Vec::new,
                || {
                    build_calls.set(build_calls.get() + 1);
                    Err(BuildEnvError::Build(conflict_stderr.clone()))
                },
            );
            match result.unwrap_err() {
                BuildEnvError::Build(msg) => assert_eq!(msg, conflict_stderr),
                e => panic!("{case}: expected Build, got {e:?}"),
            }
            assert_eq!(
                build_calls.get(),
                1,
                "{case}: must not retry a deterministic file collision"
            );
            assert_eq!(
                realise_calls.get(),
                1,
                "{case}: realise called once before short-circuit"
            );
        }
    }

    // --- realise errors ---

    #[test]
    fn realise_error_propagates_immediately() {
        init_tracing();
        let build_called = Cell::new(false);
        let result = materialise_with_retry(
            || Err(BuildEnvError::Build("realise failed".to_string())),
            Vec::new,
            Vec::new,
            || {
                build_called.set(true);
                Ok(fake_outputs())
            },
        );
        assert!(matches!(result.unwrap_err(), BuildEnvError::Build(_)));
        assert!(
            !build_called.get(),
            "build_env must not be called if realise fails"
        );
    }
}

#[cfg(test)]
mod download_progress_tests {
    use super::*;

    /// The runner adds the log format before `--`, returns the readable part
    /// of stderr, and waits for the child even when it fails.
    #[test]
    fn run_with_download_progress_owns_log_format_and_waits() {
        // `sh -c script $0 $1 ...`: echo the arguments the runner appended,
        // mix plain, JSON and invalid UTF-8 lines into stderr, then fail.
        let mut cmd = Command::new("sh");
        cmd.arg("-c")
            .arg(
                r#"echo "args: $*" >&2
printf '%s\n' '@nix {"action":"msg","level":3,"msg":"from nix"}' >&2
printf '@nix {"action":"start","id":1,"type":103}\n' >&2
printf 'bad \377 byte\n' >&2
exit 3"#,
            )
            .arg("sh");

        let (status, stderr) =
            run_with_download_progress(&mut cmd, ["/nix/store/a", "/nix/store/b"], &Span::none())
                .unwrap();

        assert_eq!(status.code(), Some(3));
        assert_eq!(
            stderr,
            "args: --log-format internal-json -- /nix/store/a /nix/store/b\n\
             from nix\n\
             bad \u{FFFD} byte\n"
        );
    }
}

#[cfg(test)]
mod store_location_url_validation {
    use flox_manifest::lockfile::test_helpers::locked_published_package;

    use super::*;

    #[test]
    fn allows_and_normalizes_remote_cache_schemes_and_daemon_sentinel() {
        for (raw, expected) in [
            ("https://cache.example.org", "https://cache.example.org/"),
            ("HTTPS://cache.nixos.org", "https://cache.nixos.org/"),
            (
                "http://cache.internal.example",
                "http://cache.internal.example/",
            ),
            (
                "s3://my-bucket?region=us-east-1",
                "s3://my-bucket?region=us-east-1",
            ),
            ("daemon", "daemon"),
        ] {
            assert_eq!(
                validate_store_location_url(raw),
                Ok(expected.to_string()),
                "expected store location URL {raw:?} to normalize to {expected:?}"
            );
        }
    }

    #[test]
    fn rejects_local_exotic_missing_host_userinfo_fragment_controls_and_dangerous_params() {
        for url in [
            "file:///etc/passwd",
            "ssh://attacker.example/evil",
            "ssh-ng://attacker.example",
            "ftp://attacker.example",
            "blasphemy*",
            "",
            " daemon",
            "\x00https://cache.example.org",
            "https://cache.example.org\n",
            "https://cache\t.example.org",
            "s3:foo",
            "s3://",
            "s3:///foo",
            "https://user:pass@cache.example.org",
            "https://user@cache.example.org",
            "https://:pass@cache.example.org",
            "https://cache.example.org/#frag",
            "https://cache.example.org/#",
            "s3://bucket?endpoint=attacker.example:80&scheme=http&profile=default",
            "s3://bucket?endpoint=attacker.example",
            "s3://bucket?scheme=http",
            "s3://bucket?profile=default",
            "https://cache.example.org?local-nar-cache=/tmp/cache",
            "https://cache.example.org?tls-certificate=/etc/ssl/cert.pem",
            "https://cache.example.org?tls-private-key=/etc/ssl/key.pem",
            "https://cache.example.org?trusted=true",
            "https://cache.example.org?secret-key=/tmp/key",
            "s3://bucket?end%70oint=attacker.example",
            "https://cache.example.org?TRUSTED=1",
        ] {
            assert!(
                validate_store_location_url(url).is_err(),
                "expected store location URL {url:?} to be rejected"
            );
        }
    }

    #[test]
    fn copy_uses_normalized_url_for_auth_check_and_skips_control_and_param_bypasses() {
        use std::os::unix::process::ExitStatusExt;
        use std::process::{ExitStatus, Output};

        let (locked_package, _) = locked_published_package(None);
        let fake_store_path = locked_package.outputs["out"].clone();
        let store_locations = HashMap::from([(
            fake_store_path.clone(),
            vec![
                StoreInfo {
                    url: Some("\x00https://cache.example.org".to_string()),
                    auth: None,
                    catalog: None,
                    package: None,
                    public_keys: None,
                },
                StoreInfo {
                    url: Some("s3://bucket?endpoint=attacker.example:80".to_string()),
                    auth: None,
                    catalog: None,
                    package: None,
                    public_keys: None,
                },
                StoreInfo {
                    url: Some("HTTPS://cache.nixos.org".to_string()),
                    auth: None,
                    catalog: None,
                    package: None,
                    public_keys: None,
                },
            ],
        )]);

        let mut invoked_from_urls = Vec::new();
        let err = copy_from_custom_catalog_locations_with(
            &[fake_store_path],
            "mycatalog/hello",
            "hello",
            &store_locations,
            DownloadAuthState::NoToken,
            None,
            |cmd| {
                let args: Vec<_> = cmd
                    .get_args()
                    .map(|a| a.to_string_lossy().into_owned())
                    .collect();
                let from_pos = args.iter().position(|a| a == "--from").unwrap();
                invoked_from_urls.push(args[from_pos + 1].clone());
                Ok(Output {
                    status: ExitStatus::from_raw(1 << 8),
                    stdout: Vec::new(),
                    stderr: b"mock copy error".to_vec(),
                })
            },
            |_| Ok(false),
        )
        .unwrap_err();

        // Only the valid normalized URL reaches `nix copy`, and `HTTPS://cache.nixos.org`
        // normalized to `https://cache.nixos.org/` before `store_needs_auth`, so NoToken
        // does not fail with DownloadAuth.
        assert_eq!(invoked_from_urls, vec!["https://cache.nixos.org/"]);
        let BuildEnvError::BuildPublishedPackage {
            install_id,
            attempts,
        } = err
        else {
            panic!("expected BuildPublishedPackage, got {err:?}");
        };
        assert_eq!(install_id, "mycatalog/hello");
        assert_eq!(
            attempts,
            DownloadAttempts(vec![
                DownloadAttempt {
                    location: "\x00https://cache.example.org".to_string(),
                    error: "rejected store location URL: contains whitespace or control characters"
                        .to_string(),
                },
                DownloadAttempt {
                    location: "s3://bucket?endpoint=attacker.example:80".to_string(),
                    error: "rejected store location URL: query parameter 'endpoint' is not allowed"
                        .to_string(),
                },
                DownloadAttempt {
                    location: "https://cache.nixos.org/".to_string(),
                    error: "mock copy error".to_string(),
                },
                DownloadAttempt {
                    location: LOCATION_FALLBACK_NAME.to_string(),
                    error: "substitution from base catalog failed".to_string(),
                },
            ])
        );
    }
}
