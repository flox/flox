//! Upload credentials that outlive FloxHub's short STS sessions.
//!
//! `nix copy` resolves S3 credentials through an AWS profile whose
//! `credential_process` is `flox publish-credentials`. AWS's process
//! credential provider does not cache what the process returns, so the
//! helper owns caching and expiry: it serves the cached set from its
//! directory and asks FloxHub for a fresh one only when fewer than
//! [RENEWAL_MARGIN] remain.
//!
//! Once the helper's handler runs, it never fails the process. A failure in
//! the startup every `flox` command shares (an unwritable cache directory,
//! no `$USER`) exits non-zero before the handler, and nothing here guards
//! against it. A failing credential process of a named profile makes Nix
//! 2.35 (aws-c-auth) fall through to EC2 instance metadata and, on an EC2
//! runner, sign the upload with the instance role. Instead the handler
//! records why it failed in `<dir>/renewal-error` and hands out placeholder
//! credentials that S3 rejects, and `flox publish` reports the recorded
//! reason. Nix 2.31 discards the already-expired placeholder and sends the
//! request unsigned, which S3 rejects as well.

use std::fmt;
use std::fs::File;
use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;

use chrono::{DateTime, Duration, SubsecRound, Utc};
use flox_core::open_lock_file;
use serde::{Deserialize, Serialize};
use tempfile::{NamedTempFile, TempDir};
use tracing::debug;
use url::Url;

use super::PublishError;
use crate::providers::nix_auth::{CatalogAuth, catalog_auth_to_envs};

/// The AWS profile `nix copy` is pointed at.
pub const PROFILE: &str = "flox-publish";

/// The FloxHub token the helper renews with, set on `nix copy` only, so
/// the token is never written to disk.
pub const TOKEN_ENV_VAR: &str = "_FLOX_PUBLISH_FLOXHUB_TOKEN";

/// Renew when fewer than this many minutes of a session remain. A retried
/// S3 request reuses the credentials of its first attempt, so the margin
/// must cover one request plus Nix's retry backoff.
pub const RENEWAL_MARGIN: Duration = Duration::minutes(5);

/// The lifetime assumed for a session FloxHub hands out without an expiry:
/// STS's minimum, which is also FloxHub's default for ingress sessions.
const ASSUMED_SESSION_LIFETIME: Duration = Duration::seconds(900);

/// The expiry, if FloxHub ever includes one in the session's envs.
const EXPIRATION_ENV: &str = "AWS_CREDENTIAL_EXPIRATION";

/// Key id of the placeholder credentials served after a failed renewal.
const FAILED_RENEWAL_KEY_ID: &str = "FLOXRENEWALFAILED";

const AWS_CONFIG_FILE_NAME: &str = "aws-config";
const CACHE_FILE_NAME: &str = "credentials.json";
const RENEWAL_ERROR_FILE_NAME: &str = "renewal-error";
const RENEWAL_LOCK_FILE_NAME: &str = "renewal.lock";

/// How the helper authenticates to FloxHub when it renews.
#[derive(Clone, PartialEq)]
pub enum RenewalCredential {
    /// A FloxHub token, as `flox publish` used it.
    Token(String),
    /// A Kerberos ticket from the user's credential cache.
    Kerberos,
    /// No credential.
    None,
}

impl fmt::Debug for RenewalCredential {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Token(_) => f.write_str("Token(***)"),
            Self::Kerberos => f.write_str("Kerberos"),
            Self::None => f.write_str("None"),
        }
    }
}

/// What `flox publish` knows about renewing upload credentials.
#[derive(Clone, Debug, PartialEq)]
pub struct UploadRenewal {
    /// The `flox` binary that serves `publish-credentials`.
    pub flox_bin: PathBuf,
    pub floxhub_api_url: Url,
    pub credential: RenewalCredential,
    /// Where the per-publish credential directory is created: flox's
    /// runtime directory, a per-user tmpfs where the system provides one.
    pub runtime_dir: PathBuf,
}

/// Renewal of one upload session, for one catalog and package.
#[derive(Clone, Debug, PartialEq)]
pub struct SessionRenewal {
    pub renewal: UploadRenewal,
    pub catalog: String,
    pub package: String,
    /// When FloxHub handed out the session being renewed.
    pub issued_at: DateTime<Utc>,
}

/// Why the helper could not renew the upload session.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", content = "reason", rename_all = "snake_case")]
pub enum RenewalFailure {
    /// FloxHub rejected the login the helper renewed with.
    LoginRejected(String),
    /// Anything else: FloxHub unreachable, a bad answer, a local error.
    Failed(String),
}

impl RenewalFailure {
    /// The error `flox publish` reports, with what `nix copy` said, since a
    /// recorded failure need not be what failed the upload.
    pub fn into_publish_error(self, nix_stderr: &str) -> PublishError {
        let nix_stderr = nix_stderr.trim_end().to_string();
        match self {
            Self::LoginRejected(reason) => {
                PublishError::RenewUploadLoginRejected { reason, nix_stderr }
            },
            Self::Failed(reason) => PublishError::RenewUploadCredentials { reason, nix_stderr },
        }
    }
}

/// The `credential_process` output format.
#[derive(Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct ProcessCredentials {
    pub version: u8,
    pub access_key_id: String,
    pub secret_access_key: String,
    pub session_token: String,
    pub expiration: DateTime<Utc>,
}

impl fmt::Debug for ProcessCredentials {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ProcessCredentials")
            .field("version", &self.version)
            .field("access_key_id", &self.access_key_id)
            .field("secret_access_key", &"***")
            .field("session_token", &"***")
            .field("expiration", &self.expiration)
            .finish()
    }
}

impl ProcessCredentials {
    /// Read a FloxHub `aws-s3` session, received at `issued_at`.
    fn from_catalog_auth(
        auth: &CatalogAuth,
        issued_at: DateTime<Utc>,
    ) -> Result<(Self, Option<String>), String> {
        let envs = catalog_auth_to_envs(auth).map_err(|e| e.to_string())?;
        let get = |name: &str| {
            envs.get(name)
                .cloned()
                .ok_or_else(|| format!("FloxHub sent upload credentials without {name}"))
        };
        let expiration = match envs.get(EXPIRATION_ENV) {
            Some(value) => DateTime::parse_from_rfc3339(value)
                .map_err(|e| format!("invalid {EXPIRATION_ENV} '{value}': {e}"))?
                .with_timezone(&Utc),
            None => issued_at + ASSUMED_SESSION_LIFETIME,
        };
        let credentials = Self {
            version: 1,
            access_key_id: get("AWS_ACCESS_KEY_ID")?,
            secret_access_key: get("AWS_SECRET_ACCESS_KEY")?,
            session_token: get("AWS_SESSION_TOKEN")?,
            expiration: expiration.trunc_subsecs(0),
        };
        Ok((credentials, envs.get("AWS_REGION").cloned()))
    }

    /// Credentials S3 rejects, served after a failed renewal so that Nix's
    /// credential chain stops at the profile instead of trying EC2 metadata.
    pub fn placeholder(now: DateTime<Utc>) -> Self {
        Self {
            version: 1,
            access_key_id: FAILED_RENEWAL_KEY_ID.to_string(),
            secret_access_key: "renewal-failed".to_string(),
            session_token: "renewal-failed".to_string(),
            expiration: now.trunc_subsecs(0),
        }
    }

    /// The placeholder as `credential_process` JSON, written out by hand
    /// for the helper's last resort, where nothing else may fail.
    pub fn placeholder_json(now: DateTime<Utc>) -> String {
        format!(
            r#"{{"Version":1,"AccessKeyId":"{FAILED_RENEWAL_KEY_ID}","SecretAccessKey":"renewal-failed","SessionToken":"renewal-failed","Expiration":"{}"}}"#,
            now.format("%Y-%m-%dT%H:%M:%SZ")
        )
    }
}

/// The per-publish directory holding the AWS profile and the credential
/// cache. Removed when dropped.
#[derive(Debug)]
pub struct UploadCredentials {
    dir: TempDir,
    region: Option<String>,
    credential: RenewalCredential,
}

impl UploadCredentials {
    /// Write the AWS profile and the first credential set, both private to
    /// the user, in a new directory under the runtime directory.
    pub fn prepare(initial: &CatalogAuth, session: &SessionRenewal) -> Result<Self, PublishError> {
        let SessionRenewal {
            renewal, issued_at, ..
        } = session;
        let io_err = |e: std::io::Error| {
            PublishError::Catchall(format!("failed to prepare upload credentials: {e}"))
        };
        let (credentials, region) = ProcessCredentials::from_catalog_auth(initial, *issued_at)
            .map_err(PublishError::Catchall)?;
        std::fs::create_dir_all(&renewal.runtime_dir).map_err(io_err)?;
        let dir = tempfile::Builder::new()
            .prefix("publish-credentials-")
            .permissions(std::fs::Permissions::from_mode(0o700))
            .tempdir_in(&renewal.runtime_dir)
            .map_err(io_err)?;

        let words = credential_process_words(session, dir.path());
        let command = words
            .iter()
            .map(|word| quote(word))
            .collect::<Vec<_>>()
            .join(" ");
        let config = format!("[profile {PROFILE}]\ncredential_process = {command}\n");
        write_private(&dir.path().join(AWS_CONFIG_FILE_NAME), config.as_bytes()).map_err(io_err)?;
        write_json(&dir.path().join(CACHE_FILE_NAME), &credentials).map_err(io_err)?;

        Ok(Self {
            dir,
            region,
            credential: renewal.credential.clone(),
        })
    }

    /// The directory the helper serves from.
    pub fn dir(&self) -> &Path {
        self.dir.path()
    }

    /// The AWS profile to name in the store URL.
    pub fn profile(&self) -> &str {
        PROFILE
    }

    /// Point `cmd` at the per-publish profile, and away from any AWS
    /// identity the user has: every inherited `AWS_*` variable is removed.
    /// The FloxHub token reaches the helper through `cmd`'s environment.
    pub fn apply(&self, cmd: &mut Command) {
        for (name, _) in std::env::vars_os() {
            if name.to_string_lossy().starts_with("AWS_") {
                cmd.env_remove(name);
            }
        }
        cmd.env("AWS_CONFIG_FILE", self.dir().join(AWS_CONFIG_FILE_NAME));
        cmd.env("AWS_SHARED_CREDENTIALS_FILE", "/dev/null");
        if let Some(region) = &self.region {
            cmd.env("AWS_REGION", region);
        }
        match &self.credential {
            RenewalCredential::Token(token) => cmd.env(TOKEN_ENV_VAR, token),
            RenewalCredential::Kerberos | RenewalCredential::None => cmd.env_remove(TOKEN_ENV_VAR),
        };
    }

    /// Why the helper last failed to renew, if it did.
    pub fn renewal_failure(&self) -> Option<RenewalFailure> {
        read_json(&self.dir().join(RENEWAL_ERROR_FILE_NAME))
    }
}

/// The words of the `credential_process` command: the `flox` binary and
/// the arguments of its `publish-credentials` command, which the CLI parses
/// into the same fields.
pub fn credential_process_words(session: &SessionRenewal, dir: &Path) -> Vec<String> {
    let SessionRenewal {
        renewal,
        catalog,
        package,
        issued_at: _,
    } = session;
    let mut words = vec![
        renewal.flox_bin.to_string_lossy().into_owned(),
        "publish-credentials".to_string(),
        "--dir".to_string(),
        dir.to_string_lossy().into_owned(),
        "--catalog".to_string(),
        catalog.clone(),
        "--package".to_string(),
        package.clone(),
        "--floxhub-api-url".to_string(),
        renewal.floxhub_api_url.to_string(),
    ];
    if renewal.credential == RenewalCredential::Kerberos {
        words.push("--kerberos".to_string());
    }
    words
}

/// Answer one `credential_process` call from `dir`: the cached set while
/// more than [RENEWAL_MARGIN] of it remains, otherwise a fresh set from
/// `renew`, which is cached for the calls after it.
///
/// Renewal holds a lock in `dir`, so of the helpers Nix runs for parallel
/// requests only one asks FloxHub; the others wait and serve what it
/// cached.
///
/// On failure the reason is recorded for `flox publish` and placeholder
/// credentials are returned; see the module docs. The upload has failed by
/// then, so later calls return the placeholder without asking FloxHub again.
pub async fn serve(
    dir: &Path,
    now: DateTime<Utc>,
    renew: impl AsyncFnOnce() -> Result<CatalogAuth, RenewalFailure>,
) -> ProcessCredentials {
    if let Some(cached) = fresh_cache(dir, now) {
        return cached;
    }

    let _lock = match lock(dir) {
        Ok(lock) => lock,
        Err(err) => {
            let failure =
                RenewalFailure::Failed(format!("could not lock {}: {err}", dir.display()));
            record_failure(dir, &failure);
            return ProcessCredentials::placeholder(now);
        },
    };
    // Another helper may have renewed while this one waited for the lock.
    if let Some(cached) = fresh_cache(dir, now) {
        return cached;
    }
    if dir.join(RENEWAL_ERROR_FILE_NAME).exists() {
        return ProcessCredentials::placeholder(now);
    }

    let result = async {
        let auth = renew().await?;
        let (credentials, _region) =
            ProcessCredentials::from_catalog_auth(&auth, now).map_err(RenewalFailure::Failed)?;
        write_json(&dir.join(CACHE_FILE_NAME), &credentials).map_err(|e| {
            RenewalFailure::Failed(format!("failed to cache upload credentials: {e}"))
        })?;
        Ok::<_, RenewalFailure>(credentials)
    }
    .await;

    result.unwrap_or_else(|failure| {
        record_failure(dir, &failure);
        ProcessCredentials::placeholder(now)
    })
}

/// Record why the helper failed, for `flox publish` to report.
pub fn record_failure(dir: &Path, failure: &RenewalFailure) {
    debug!(?failure, "failed to renew upload credentials");
    let _ = write_json(&dir.join(RENEWAL_ERROR_FILE_NAME), failure);
}

/// The cached credentials, if more than [RENEWAL_MARGIN] of them remain.
fn fresh_cache(dir: &Path, now: DateTime<Utc>) -> Option<ProcessCredentials> {
    read_json::<ProcessCredentials>(&dir.join(CACHE_FILE_NAME))
        .filter(|cached| cached.expiration - now > RENEWAL_MARGIN)
}

/// Take the renewal lock, waiting for another helper to release it.
fn lock(dir: &Path) -> std::io::Result<File> {
    let lock = open_lock_file(dir.join(RENEWAL_LOCK_FILE_NAME))?;
    lock.lock()?;
    Ok(lock)
}

/// Quote one word of the `credential_process` command in double quotes, as
/// AWS documents for paths with spaces. Nix's AWS libraries run the command
/// through `sh -c`, so the characters the shell still expands inside double
/// quotes are escaped.
fn quote(word: &str) -> String {
    let mut quoted = String::with_capacity(word.len() + 2);
    quoted.push('"');
    for c in word.chars() {
        if matches!(c, '"' | '\\' | '$' | '`') {
            quoted.push('\\');
        }
        quoted.push(c);
    }
    quoted.push('"');
    quoted
}

fn read_json<T: for<'de> Deserialize<'de>>(path: &Path) -> Option<T> {
    let contents = std::fs::read(path).ok()?;
    serde_json::from_slice(&contents).ok()
}

fn write_json(path: &Path, value: &impl Serialize) -> std::io::Result<()> {
    write_private(path, &serde_json::to_vec(value)?)
}

/// Replace `path` atomically with a file only the user can read; a helper
/// serving from the cache may read it at any time.
fn write_private(path: &Path, contents: &[u8]) -> std::io::Result<()> {
    let parent = path.parent().unwrap_or(Path::new("."));
    // NamedTempFile is created with mode 0600.
    let mut file = NamedTempFile::new_in(parent)?;
    file.write_all(contents)?;
    file.flush()?;
    file.persist(path).map_err(|e| e.error)?;
    Ok(())
}

/// The environment `cmd` will set or remove, for tests.
#[cfg(test)]
fn command_envs(cmd: &Command) -> std::collections::BTreeMap<String, Option<String>> {
    cmd.get_envs()
        .map(|(name, value)| {
            (
                name.to_string_lossy().into_owned(),
                value.map(|v| v.to_string_lossy().into_owned()),
            )
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use pretty_assertions::assert_eq;
    use serde_json::json;
    use tempfile::tempdir;

    use super::*;

    fn session(key: &str) -> CatalogAuth {
        json!({
            "aws-s3": {
                "envs": {
                    "AWS_ACCESS_KEY_ID": key,
                    "AWS_SECRET_ACCESS_KEY": format!("{key}-secret"),
                    "AWS_SESSION_TOKEN": format!("{key}-token"),
                    "AWS_REGION": "us-east-1",
                }
            }
        })
        .as_object()
        .unwrap()
        .clone()
    }

    fn session_renewal(runtime_dir: &Path, credential: RenewalCredential) -> SessionRenewal {
        SessionRenewal {
            renewal: UploadRenewal {
                flox_bin: PathBuf::from("/opt/flox dir/bin/flox"),
                floxhub_api_url: Url::parse("https://api.flox.dev").unwrap(),
                credential,
                runtime_dir: runtime_dir.to_path_buf(),
            },
            catalog: "myorg".to_string(),
            package: "model".to_string(),
            issued_at: t0(),
        }
    }

    fn t0() -> DateTime<Utc> {
        DateTime::parse_from_rfc3339("2026-11-26T20:00:00Z")
            .unwrap()
            .with_timezone(&Utc)
    }

    fn prepare(runtime_dir: &Path) -> UploadCredentials {
        let token = RenewalCredential::Token("floxhub-token".to_string());
        UploadCredentials::prepare(&session("FIRST"), &session_renewal(runtime_dir, token)).unwrap()
    }

    fn credentials(key: &str, expiration: DateTime<Utc>) -> ProcessCredentials {
        ProcessCredentials {
            version: 1,
            access_key_id: key.to_string(),
            secret_access_key: format!("{key}-secret"),
            session_token: format!("{key}-token"),
            expiration,
        }
    }

    fn file_mode(path: &Path) -> u32 {
        std::fs::metadata(path).unwrap().permissions().mode() & 0o777
    }

    #[test]
    fn prepare_writes_private_config_without_the_token() {
        let runtime_dir = tempdir().unwrap();
        let creds = prepare(&runtime_dir.path().join("flox"));
        let mut files = std::fs::read_dir(creds.dir())
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect::<Vec<_>>();
        files.sort();
        let contents = files
            .iter()
            .map(|name| std::fs::read_to_string(creds.dir().join(name)).unwrap())
            .collect::<String>();
        assert_eq!(
            (
                creds.dir().parent().unwrap().to_path_buf(),
                std::fs::read_to_string(creds.dir().join(AWS_CONFIG_FILE_NAME)).unwrap(),
                files
                    .iter()
                    .map(|name| file_mode(&creds.dir().join(name)))
                    .collect::<Vec<_>>(),
                file_mode(creds.dir()),
                contents.contains("floxhub-token"),
            ),
            (
                runtime_dir.path().join("flox"),
                format!(
                    "[profile flox-publish]\ncredential_process = \"/opt/flox dir/bin/flox\" \"publish-credentials\" \"--dir\" \"{}\" \"--catalog\" \"myorg\" \"--package\" \"model\" \"--floxhub-api-url\" \"https://api.flox.dev/\"\n",
                    creds.dir().display()
                ),
                vec![0o600, 0o600],
                0o700,
                false,
            )
        );
    }

    #[test]
    fn prepare_passes_kerberos_as_a_flag() {
        let runtime_dir = tempdir().unwrap();
        let creds = UploadCredentials::prepare(
            &session("FIRST"),
            &session_renewal(runtime_dir.path(), RenewalCredential::Kerberos),
        )
        .unwrap();
        let config = std::fs::read_to_string(creds.dir().join(AWS_CONFIG_FILE_NAME)).unwrap();
        assert_eq!(
            config.trim_end().rsplit_once(' ').map(|(_, last)| last),
            Some("\"--kerberos\"")
        );
    }

    #[test]
    fn quote_survives_sh() {
        let words = [
            "/opt/flox dir/bin/flox",
            "a\"b",
            "back\\slash",
            "$HOME",
            "`id`",
            "it's",
        ];
        let command = words
            .iter()
            .map(|word| quote(word))
            .collect::<Vec<_>>()
            .join(" ");
        let output = Command::new("sh")
            .arg("-c")
            .arg(format!("printf '%s\\n' {command}"))
            .output()
            .unwrap();
        assert_eq!(
            String::from_utf8(output.stdout)
                .unwrap()
                .lines()
                .collect::<Vec<_>>(),
            words
        );
    }

    #[test]
    fn nix_copy_env_has_no_user_aws_and_carries_the_token() {
        let runtime_dir = tempdir().unwrap();
        let creds = prepare(runtime_dir.path());
        // Unset whatever AWS_* the developer running the test has, then set
        // a user's identity.
        let mut vars: Vec<(String, Option<String>)> = std::env::vars()
            .filter(|(name, _)| name.starts_with("AWS_"))
            .map(|(name, _)| (name, None))
            .collect();
        vars.extend([
            ("AWS_PROFILE".to_string(), Some("personal".to_string())),
            (
                "AWS_ACCESS_KEY_ID".to_string(),
                Some("AKIAUSER".to_string()),
            ),
            (
                "AWS_CONFIG_FILE".to_string(),
                Some("/home/u/.aws/config".to_string()),
            ),
        ]);
        let envs = temp_env::with_vars(vars, || {
            let mut cmd = Command::new("nix");
            creds.apply(&mut cmd);
            command_envs(&cmd)
        });
        assert_eq!(
            envs,
            BTreeMap::from([
                ("AWS_ACCESS_KEY_ID".to_string(), None),
                (
                    "AWS_CONFIG_FILE".to_string(),
                    Some(creds.dir().join("aws-config").display().to_string())
                ),
                ("AWS_PROFILE".to_string(), None),
                ("AWS_REGION".to_string(), Some("us-east-1".to_string())),
                (
                    "AWS_SHARED_CREDENTIALS_FILE".to_string(),
                    Some("/dev/null".to_string())
                ),
                (TOKEN_ENV_VAR.to_string(), Some("floxhub-token".to_string())),
            ])
        );
    }

    #[tokio::test]
    async fn helper_serves_cached_until_margin() {
        let runtime_dir = tempdir().unwrap();
        let creds = prepare(runtime_dir.path());
        // 15-minute session from t0; still 5 min 1 s left at t0 + 9:59.
        let now = t0() + Duration::seconds(599);
        let served = serve(creds.dir(), now, async || {
            Err(RenewalFailure::Failed(
                "must not renew while the cache is fresh".to_string(),
            ))
        })
        .await;
        assert_eq!(
            (served, creds.renewal_failure()),
            (credentials("FIRST", t0() + Duration::minutes(15)), None)
        );
    }

    #[tokio::test]
    async fn helper_renews_under_margin() {
        let runtime_dir = tempdir().unwrap();
        let creds = prepare(runtime_dir.path());
        let now = t0() + Duration::minutes(11);
        let served = serve(creds.dir(), now, async || Ok(session("SECOND"))).await;
        // The next call is served from the renewed cache.
        let later = serve(creds.dir(), now + Duration::minutes(1), async || {
            Err(RenewalFailure::Failed("must not renew again".to_string()))
        })
        .await;
        let expected = credentials("SECOND", now + Duration::minutes(15));
        assert_eq!((served, later), (expected.clone(), expected));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn parallel_helpers_renew_once() {
        let runtime_dir = tempdir().unwrap();
        let creds = prepare(runtime_dir.path());
        let dir = creds.dir().to_path_buf();
        let now = t0() + Duration::minutes(11);
        let renewals = Arc::new(AtomicUsize::new(0));
        let helpers = (0..8).map(|_| {
            let dir = dir.clone();
            let renewals = renewals.clone();
            // Each helper is its own process in practice; a blocking thread
            // each keeps the lock waits from sharing one runtime thread.
            tokio::task::spawn_blocking(move || {
                tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .unwrap()
                    .block_on(serve(&dir, now, async || {
                        renewals.fetch_add(1, Ordering::SeqCst);
                        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
                        Ok(session("SECOND"))
                    }))
            })
        });
        let served = futures::future::join_all(helpers)
            .await
            .into_iter()
            .map(Result::unwrap)
            .collect::<Vec<_>>();
        let expected = credentials("SECOND", now + Duration::minutes(15));
        assert_eq!(
            (served, renewals.load(Ordering::SeqCst)),
            (vec![expected; 8], 1)
        );
    }

    #[tokio::test]
    async fn helper_renew_failure_is_reported() {
        let runtime_dir = tempdir().unwrap();
        let creds = prepare(runtime_dir.path());
        let now = t0() + Duration::minutes(11);
        let served = serve(creds.dir(), now, async || {
            Err(RenewalFailure::Failed(
                "FloxHub returned 503 Service Unavailable".to_string(),
            ))
        })
        .await;
        // Later calls fail without asking FloxHub again.
        let again = serve(creds.dir(), now + Duration::seconds(1), async || {
            Ok(session("MUST-NOT-BE-ASKED"))
        })
        .await;
        let reported = creds.renewal_failure().map(|failure| {
            failure
                .into_publish_error("error: AWS error uploading 'nar/x.nar.zst'\n")
                .to_string()
        });
        assert_eq!(
            (served, again, reported),
            (
                ProcessCredentials::placeholder(now),
                ProcessCredentials::placeholder(now + Duration::seconds(1)),
                Some(indoc::indoc! {"
                    Failed to upload to cache: could not renew upload credentials: FloxHub returned 503 Service Unavailable
                    error: AWS error uploading 'nar/x.nar.zst'
                    Run 'flox publish' again to start the upload over."}
                .to_string())
            )
        );
    }

    #[tokio::test]
    async fn rejected_login_says_to_log_in() {
        let runtime_dir = tempdir().unwrap();
        let creds = prepare(runtime_dir.path());
        let now = t0() + Duration::minutes(11);
        serve(creds.dir(), now, async || {
            Err(RenewalFailure::LoginRejected(
                "401 Unauthorized: token expired".to_string(),
            ))
        })
        .await;
        let reported = creds.renewal_failure().map(|failure| {
            failure
                .into_publish_error("error: AWS error uploading 'nar/x.nar.zst'")
                .to_string()
        });
        assert_eq!(
            reported,
            Some(indoc::indoc! {"
                Failed to upload to cache: FloxHub rejected the login while renewing upload credentials: 401 Unauthorized: token expired
                error: AWS error uploading 'nar/x.nar.zst'
                Run 'flox auth login', then 'flox publish' again."}
            .to_string())
        );
    }

    #[test]
    fn helper_output_is_credential_process_json() {
        let placeholder_json: serde_json::Value =
            serde_json::from_str(&ProcessCredentials::placeholder_json(t0())).unwrap();
        assert_eq!(
            (
                serde_json::to_value(credentials("KEY", t0())).unwrap(),
                placeholder_json,
            ),
            (
                json!({
                    "Version": 1,
                    "AccessKeyId": "KEY",
                    "SecretAccessKey": "KEY-secret",
                    "SessionToken": "KEY-token",
                    "Expiration": "2026-11-26T20:00:00Z",
                }),
                serde_json::to_value(ProcessCredentials::placeholder(t0())).unwrap(),
            )
        );
    }

    #[test]
    fn debug_redacts_secrets() {
        let printed = format!(
            "{:?} {:?}",
            credentials("KEY", t0()),
            RenewalCredential::Token("floxhub-token".to_string())
        );
        assert_eq!(
            ["KEY-secret", "KEY-token", "floxhub-token"].map(|secret| printed.contains(secret)),
            [false; 3]
        );
    }
}
