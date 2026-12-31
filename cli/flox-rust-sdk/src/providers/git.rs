use std::collections::BTreeMap;
use std::env;
use std::ffi::{OsStr, OsString};
use std::os::unix::ffi::OsStringExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::str::FromStr;
use std::sync::LazyLock;

use chrono::{DateTime, Utc};
use thiserror::Error;
use tracing::debug;

use crate::flox::FLOX_VERSION;
use crate::utils::CommandExt;

// This is the full /path/to/bin/git that we actually use.
// This is set once and prefers to use the `GIT_PKG` env variable if set,
// and falls back to the value observed at build time if it is unset.
pub static GIT_BIN: LazyLock<String> =
    LazyLock::new(|| env::var("GIT_PKG").unwrap_or(env!("GIT_PKG").to_string()) + "/bin/git");

#[derive(Error, Debug)]
pub enum EmptyError {}

pub trait GitDiscoverError {
    fn not_found(&self) -> bool;
}

#[derive(Debug)]
pub struct OriginInfo {
    pub name: String,
    pub url: String,
    /// The full upstream ref, e.g. `refs/heads/main`.
    pub reference: String,
}

impl OriginInfo {
    /// Return the short upstream branch for user-facing messages.
    /// Preserve the full ref if an `OriginInfo` was constructed without the
    /// branch prefix, so this accessor remains infallible.
    pub fn short_branch(&self) -> &str {
        self.reference
            .strip_prefix("refs/heads/")
            .unwrap_or(&self.reference)
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct BranchInfo {
    pub name: String,
    pub remote: Option<String>,
    pub rev: String,
    pub description: String,
}

#[derive(Clone, Debug, PartialEq)]
pub struct StatusInfo {
    pub ref_: Option<String>,
    pub rev: String,
    pub rev_count: u64,
    pub rev_date: DateTime<Utc>,
    pub is_dirty: bool,
}

// simple git provider for the tasks we need to provide in
// flox
pub trait GitProvider: Sized + std::fmt::Debug {
    type InitError: std::error::Error;
    type CloneError: std::error::Error;
    type CommitError: std::error::Error;
    type PushError: std::error::Error;

    type CheckoutError: std::error::Error;
    type ListBranchesError: std::error::Error;
    type RenameError: std::error::Error;

    type AddRemoteError: std::error::Error;
    type MvError: std::error::Error;
    type RmError: std::error::Error;
    type AddError: std::error::Error;
    type ShowError: std::error::Error + Send + Sync + 'static;
    type DiscoverError: std::error::Error
        + GitDiscoverError
        + Send
        + Sync
        + std::fmt::Debug
        + 'static;
    type FetchError: std::error::Error;
    type SetOriginError: std::error::Error;
    type GetOriginError: std::error::Error;
    type RevListError: std::error::Error;
    type ShowDateError: std::error::Error;
    type StatusError: std::error::Error;
    type RemoteRevError: std::error::Error;

    fn discover<P: AsRef<Path>>(path: P) -> Result<Self, Self::DiscoverError>;
    fn init<P: AsRef<Path>>(path: P, bare: bool) -> Result<Self, Self::InitError>;
    fn clone<O: AsRef<OsStr>, P: AsRef<Path>>(
        origin: O,
        path: P,
        bare: bool,
    ) -> Result<Self, Self::CloneError>;

    fn status(&self) -> Result<StatusInfo, Self::StatusError>;
    fn checkout(&self, name: &str, orphan: bool) -> Result<(), Self::CheckoutError>;
    fn list_branches(&self) -> Result<Vec<BranchInfo>, Self::ListBranchesError>;
    /// List untracked and non-ignored files under the given path.
    fn list_files_untracked(&self, path: &Path) -> Result<Vec<String>, GitCommandError>;
    fn rename_branch(&self, new_name: &str) -> Result<(), Self::RenameError>;
    fn remote_branches_containing_revision(
        &self,
        rev: &str,
    ) -> Result<Vec<String>, GitCommandError>;
    fn branch_is_from_remote(&self, branch_name: &str, remote_name: &str) -> bool {
        let parts = branch_name.split('/').collect::<Vec<_>>();
        if parts.len() < 2 {
            return false;
        }
        parts[0] == remote_name
    }
    fn rev_exists_on_remote(
        &self,
        rev: &str,
        remote_name: &str,
    ) -> Result<bool, Self::RemoteRevError>;

    fn remotes(&self) -> Result<Vec<String>, GitCommandError>;
    fn remote_url(&self, name: &str) -> Result<String, GitCommandError>;
    fn add_remote(&self, origin_name: &str, url: &str) -> Result<(), Self::AddRemoteError>;
    fn mv(&self, from: &Path, to: &Path) -> Result<(), Self::MvError>;
    fn rm(
        &self,
        paths: &[&Path],
        recursive: bool,
        force: bool,
        cached: bool,
    ) -> Result<(), Self::RmError>;
    fn add(&self, paths: &[&Path]) -> Result<(), Self::AddError>;
    fn commit(&self, message: &str) -> Result<(), Self::CommitError>;
    fn rev_count(&self, rev: &str) -> Result<u64, Self::RevListError>;
    fn rev_date(&self, rev: &str) -> Result<DateTime<Utc>, Self::ShowDateError>;

    fn show(&self, object: &str) -> Result<OsString, Self::ShowError>;

    fn fetch(&self) -> Result<(), Self::FetchError>;
    fn push(&self, remote: &str, force: bool) -> Result<(), Self::PushError>;
    fn set_origin(&self, branch: &str, origin_name: &str) -> Result<(), Self::SetOriginError>;

    /// Look up the upstream remote of `local_branch_ref` (a full local ref,
    /// e.g. `refs/heads/main`).
    fn get_current_branch_remote_info(
        &self,
        local_branch_ref: &str,
    ) -> Result<OriginInfo, Self::GetOriginError>;

    fn workdir(&self) -> Option<&Path>;
    fn path(&self) -> &Path;
}

#[derive(Error, Debug)]
pub enum GitCommandError {
    #[error("Failed to run git: {0}")]
    Command(#[from] std::io::Error),
    #[error("Git failed with: [exit code {0}]\n  stdout: {1}\n  stderr: {2}")]
    BadExit(i32, String, String),
    #[error("Git output was invalid: {0}")]
    InvalidOutput(String),
    #[error("Remote URL was invalid")]
    InvalidUrl(#[source] url::ParseError),
    #[error("remote branch '{remote}/{branch}' does not exist")]
    MissingRemoteBranch { remote: String, branch: String },
    /// The local history is truncated, so ancestry and revision counts
    /// computed from it would be unreliable.
    #[error("the repository is a shallow clone")]
    ShallowRepository,
    /// The remote branch tip is not among the local objects.
    #[error("tip of remote branch '{remote}/{branch}' is not present locally")]
    RemoteTipNotFetched { remote: String, branch: String },
}

impl GitCommandError {
    /// Whether this error indicates an authentication or permissions failure.
    pub fn is_access_denied(&self) -> bool {
        matches!(
            self,
            GitCommandError::BadExit(_, _, stderr)
                if stderr.contains("DENIED")
                    || stderr.contains("Authentication failed")
                    || stderr.contains("Permission denied")
                    || stderr.contains("terminal prompts disabled")
                    || stderr.contains("returned error: 401")
                    || stderr.contains("returned error: 403")
        )
    }
}

/// Representation of the git push status.
/// See: https://git-scm.com/docs/git-push#Documentation/git-push.txt-flag
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum PushFlag {
    /// `<space>`
    /// for a successfully pushed fast-forward
    /// https://git-scm.com/docs/git-push#Documentation/git-push.txt-space
    FastForward,
    /// `+`
    /// for a successful forced update
    /// https://git-scm.com/docs/git-push#Documentation/git-push.txt-
    ForcedUpdate,
    /// `-`
    /// for a successful forced update
    /// https://git-scm.com/docs/git-push#Documentation/git-push.txt--
    Delete,
    /// `*`
    /// for a successful forced update
    /// https://git-scm.com/docs/git-push#Documentation/git-push.txt--1
    Create,
    /// `!`
    /// for a successful forced update
    /// https://git-scm.com/docs/git-push#Documentation/git-push.txt--1-1
    Rejected,
    /// `=`
    /// for a ref that was up to date and did not need pushing
    /// https://git-scm.com/docs/git-push#Documentation/git-push.txt--1-1-1
    UptoDate,
}
impl PushFlag {
    fn from_stdout(stdout: &str) -> Result<Self, String> {
        let Some(status_line) = stdout.lines().nth(1) else {
            return Err(stdout.to_string());
        };
        let Some((status, _)) = status_line.split_once('\t') else {
            return Err(stdout.to_string());
        };
        status.parse()
    }
}

impl FromStr for PushFlag {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let flag = match s {
            " " => Self::FastForward,
            "+" => Self::ForcedUpdate,
            "-" => Self::Delete,
            "*" => Self::Create,
            "!" => Self::Rejected,
            "=" => Self::UptoDate,
            _ => return Err(s.to_string()),
        };

        Ok(flag)
    }
}

/// Configuration options for the git command
///
/// Used by [GitCommandProvider] to create commands with consistent options.
#[derive(Clone, Debug, PartialEq)]
pub struct GitCommandOptions {
    exe: String,
    config: BTreeMap<String, String>,
    envs: BTreeMap<String, String>,
    extra_http_headers: BTreeMap<String, String>,
}

impl Default for GitCommandOptions {
    /// By default, use the git binary bundled with flox
    fn default() -> Self {
        let config = BTreeMap::from([(
            "http.userAgent".to_string(),
            format!("flox-cli/{}", &*FLOX_VERSION),
        )]);
        Self {
            exe: GIT_BIN.to_string(),
            config,
            envs: Default::default(),
            extra_http_headers: Default::default(),
        }
    }
}

/// Modifying options for the git command
///
/// Custom abstractions can be added on top of this through extension traits or functions.
impl GitCommandOptions {
    /// Create a new set of options with default values using the bundled git binary
    pub fn new() -> Self {
        Self::default()
    }

    /// Set the git binary to use
    pub fn set_exe<E: AsRef<str>>(&mut self, exe: E) {
        self.exe = exe.as_ref().to_string();
    }

    /// set a git config flag that is passed to git
    pub fn add_config_flag<V: AsRef<str>>(&mut self, key: &str, value: V) {
        self.config
            .insert(key.to_string(), value.as_ref().to_string());
    }

    /// set an environment variable that is passed to git
    pub fn add_env_var<V: AsRef<str>>(&mut self, var: &str, value: V) {
        self.envs
            .insert(var.to_string(), value.as_ref().to_string());
    }

    /// Add an HTTP header to be sent with git HTTP requests.
    ///
    /// Can't be specified via `GitCommandOptions.config` because multiple
    /// `http.extraHeader` values would overwrite each other.
    pub fn add_http_header(&mut self, name: &str, value: &str) {
        self.extra_http_headers
            .insert(name.to_string(), value.to_string());
    }

    /// Create a new [Command] with the current options prepopulated
    ///
    /// For all configuration flags the arguments `-c <flag>=<value>` are added.
    /// All env vars are set on the command.
    pub fn new_command(&self) -> Command {
        let mut c = Command::new(&self.exe);

        for (flag, value) in &self.config {
            c.arg("-c");
            c.arg(format!("{}={}", flag, value));
        }

        for (name, value) in &self.extra_http_headers {
            c.arg("-c");
            c.arg(format!("http.extraHeader={name}: {value}"));
        }

        for (var, value) in &self.envs {
            c.env(var, value);
        }

        c
    }
}

/// A representation of a git repository using the `git` CLI
#[derive(Clone, Debug, PartialEq)]
pub struct GitCommandProvider {
    options: GitCommandOptions,
    workdir: Option<PathBuf>,
    path: PathBuf,
}

impl GitCommandProvider {
    /// Verify `rev` is contained in the branch as the remote advertises it now.
    ///
    /// Read-only: the tip comes from `git ls-remote` and containment is tested
    /// against local objects, so no ref, `FETCH_HEAD` or shallow file changes.
    /// A shallow repository and a tip that was never fetched are refused rather
    /// than repaired, because the caller must not mutate the checkout unasked.
    pub fn rev_is_on_remote_branch(
        &self,
        rev: &str,
        remote_name: &str,
        branch_ref: &str,
    ) -> Result<bool, GitCommandError> {
        if !branch_ref.starts_with("refs/heads/") {
            return Err(GitCommandError::InvalidOutput(format!(
                "'{branch_ref}' is not a remote branch ref"
            )));
        }
        let branch = branch_ref.trim_start_matches("refs/heads/").to_owned();

        let shallow = Self::run_command(
            self.new_command()
                .args(["rev-parse", "--is-shallow-repository"]),
        )?;
        if shallow.to_string_lossy().trim() == "true" {
            return Err(GitCommandError::ShallowRepository);
        }

        // `ls-remote` patterns match trailing path components, so keep only
        // the row for exactly this ref.
        let mut ls_remote = self.new_command();
        ls_remote.args([
            "ls-remote",
            "--exit-code",
            "--heads",
            "--",
            remote_name,
            branch_ref,
        ]);
        let advertised = match Self::run_command(&mut ls_remote) {
            Ok(out) => out,
            Err(GitCommandError::BadExit(2, _, _)) => {
                return Err(GitCommandError::MissingRemoteBranch {
                    remote: remote_name.to_owned(),
                    branch,
                });
            },
            Err(err) => return Err(err),
        };
        let tip = advertised
            .to_string_lossy()
            .lines()
            .find_map(|row| {
                let (oid, name) = row.split_once('\t')?;
                (name == branch_ref).then(|| oid.to_owned())
            })
            .ok_or_else(|| GitCommandError::MissingRemoteBranch {
                remote: remote_name.to_owned(),
                branch: branch.clone(),
            })?;

        let tip_present = Self::run_command(self.new_command().args([
            "cat-file",
            "-e",
            &format!("{tip}^{{commit}}"),
        ]));
        if let Err(GitCommandError::BadExit(..)) = tip_present {
            return Err(GitCommandError::RemoteTipNotFetched {
                remote: remote_name.to_owned(),
                branch,
            });
        }
        tip_present?;

        match Self::run_command(
            self.new_command()
                .args(["merge-base", "--is-ancestor", rev, &tip]),
        ) {
            Ok(_) => Ok(true),
            Err(GitCommandError::BadExit(1, _, _)) => Ok(false),
            Err(err) => Err(err),
        }
    }

    /// Create a new [Command] with the current [GitCommandOptions]
    /// and the current working directory set to the path of the repo.
    ///
    /// In most cases this should be used over [GitCommandProvider::new_command]
    pub fn new_command(&self) -> Command {
        let mut command = self.options.new_command();
        command.args(["-C", self.path.to_str().unwrap()]);
        command
    }

    pub(crate) fn run_command(command: &mut Command) -> Result<OsString, GitCommandError> {
        debug!("running git command: {}", command.display());
        let out = command.output()?;

        if !out.status.success() {
            let stdout = String::from_utf8_lossy(&out.stdout).trim().to_string();
            let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();

            return Err(GitCommandError::BadExit(
                out.status.code().unwrap_or(-1),
                stdout,
                stderr,
            ));
        }

        Ok(OsString::from_vec(out.stdout))
    }

    pub fn init_with<P: AsRef<Path>>(
        options: GitCommandOptions,
        path: P,
        bare: bool,
    ) -> Result<GitCommandProvider, GitCommandError> {
        let mut command = options.new_command();
        command.args(["-C", path.as_ref().to_str().unwrap()]);

        command.arg("init");
        if bare {
            command.arg("--bare");
        }

        let _out = GitCommandProvider::run_command(&mut command)?;

        Ok(GitCommandProvider {
            options,
            workdir: Some(path.as_ref().into()),
            path: path.as_ref().into(),
        })
    }

    /// Check if repo is bare. This will error if not in a git repo.
    fn is_bare_repo(path: impl AsRef<Path>) -> Result<bool, GitCommandDiscoverError> {
        let mut command = GitCommandOptions::default().new_command();
        command
            .args(["-C", path.as_ref().to_str().unwrap()])
            .arg("rev-parse")
            .arg("--is-bare-repository");

        let out_str = GitCommandProvider::run_command(&mut command)?
            .to_str()
            .ok_or(GitCommandDiscoverError::GitDirEncoding)?
            .to_string();

        let bare = out_str
            .trim()
            .parse::<bool>()
            .map_err(|_| GitCommandDiscoverError::UnexpectedOutput(out_str))?;
        Ok(bare)
    }

    /// Open a repo, erroring if `path` is not a repo or is a subdirectory of a repo
    pub fn open_with<P: AsRef<Path>>(
        options: GitCommandOptions,
        path: P,
    ) -> Result<Self, GitCommandOpenError> {
        debug!("attempting to open repo: path={}", path.as_ref().display());
        let bare = Self::is_bare_repo(&path)?;

        // resolved and canonicalized path to the git repo
        debug!("determining path to git repo");
        let resolved_path = {
            let toplevel_or_git_dir = if bare {
                let mut command = options.new_command();

                command
                    .args(["-C", path.as_ref().to_str().unwrap()])
                    .arg("rev-parse")
                    .arg("--absolute-git-dir");
                GitCommandProvider::run_command(&mut command)?
            } else {
                let mut command = options.new_command();
                command
                    .args(["-C", path.as_ref().to_str().unwrap()])
                    .arg("rev-parse")
                    .arg("--show-toplevel");
                GitCommandProvider::run_command(&mut command)?
            };

            let toplevel_or_git_dir = toplevel_or_git_dir
                .to_str()
                .ok_or(GitCommandDiscoverError::GitDirEncoding)?
                .trim();

            PathBuf::from(toplevel_or_git_dir)
                .canonicalize()
                .map_err(GitCommandOpenError::Canonicalize)?
        };
        debug!("got non-canonical path: path={}", resolved_path.display());

        let path = path
            .as_ref()
            .canonicalize()
            .map_err(GitCommandOpenError::Canonicalize)?;

        if resolved_path != path {
            return Err(GitCommandOpenError::Subdirectory);
        }
        debug!("canonicalized path: path={}", path.display());

        Ok(GitCommandProvider {
            options,
            workdir: (!bare).then(|| path.clone()),
            path,
        })
    }

    /// Open a repo with default options,
    /// erroring if `path` is not a repo or is a subdirectory of a repo
    //
    // TODO should share more code with discover?
    pub fn open<P: AsRef<Path>>(path: P) -> Result<Self, GitCommandOpenError> {
        GitCommandProvider::open_with(GitCommandOptions::default(), path)
    }

    /// Checks if the specified revision identifies a commit in the repo
    pub fn contains_commit(&self, rev: &str) -> Result<bool, GitCommandError> {
        let result = GitCommandProvider::run_command(
            self.new_command()
                .arg("rev-parse")
                .arg("--quiet")
                .arg("--verify")
                .arg(format!("{}^{{commit}}", rev)),
        );
        match result {
            Ok(_) => Ok(true),
            Err(GitCommandError::BadExit(_, stdout, stderr))
                if stdout.is_empty() && stderr.is_empty() =>
            {
                Ok(false)
            },
            Err(e) => Err(e),
        }
    }

    /// Check if commit exists and is part of the branch's history
    pub fn branch_contains_commit(
        &self,
        commit: &str,
        branch: &str,
    ) -> Result<bool, GitCommandError> {
        if !self.contains_commit(commit)? {
            return Ok(false);
        }

        let result = GitCommandProvider::run_command(
            self.new_command()
                .arg("merge-base")
                .arg("--is-ancestor")
                .arg(commit)
                .arg(branch),
        );
        match result {
            Ok(_) => Ok(true),
            Err(GitCommandError::BadExit(_, stdout, stderr))
                if stdout.is_empty() && stderr.is_empty() =>
            {
                Ok(false)
            },
            Err(e) => Err(e),
        }
    }

    /// Create branch at a specified revision
    pub fn create_branch(&self, name: &str, rev: &str) -> Result<(), GitCommandError> {
        GitCommandProvider::run_command(self.new_command().arg("branch").arg(name).arg(rev))?;
        Ok(())
    }

    /// Reset branch to rev or create it if it does not exist
    pub fn reset_branch(&self, name: &str, rev: &str) -> Result<(), GitCommandError> {
        GitCommandProvider::run_command(
            self.new_command()
                .arg("branch")
                .arg("--force")
                .arg(name)
                .arg(rev),
        )?;
        Ok(())
    }

    /// Return the hash of a branch or error if it does not exist
    pub fn branch_hash(&self, name: &str) -> Result<String, GitCommandBranchHashError> {
        let result = GitCommandProvider::run_command(
            self.new_command()
                .arg("show-ref")
                .arg("--hash")
                .arg(format!("refs/heads/{}", name)),
        );
        match result {
            Ok(hash) => hash
                .to_str()
                .ok_or(GitCommandBranchHashError::HashNotUnicode)
                .map(|hash| hash.trim().to_string()),
            // Git exits 1 with empty stdout for a missing ref. Wrappers may
            // write unrelated diagnostics to stderr.
            Err(GitCommandError::BadExit(1, stdout, _)) if stdout.is_empty() => {
                Err(GitCommandBranchHashError::DoesNotExist)
            },
            Err(e) => Err(e.into()),
        }
    }

    pub fn has_branch(&self, name: &str) -> Result<bool, GitCommandBranchHashError> {
        match self.branch_hash(name) {
            Ok(_) => Ok(true),
            Err(GitCommandBranchHashError::DoesNotExist) => Ok(false),
            Err(err) => Err(err),
        }
    }

    /// Clone a branch from a remote repository
    pub fn clone_branch_with(
        options: GitCommandOptions,
        origin: impl AsRef<OsStr>,
        path: impl AsRef<Path>,
        branch: impl AsRef<OsStr>,
        bare: bool,
    ) -> Result<GitCommandProvider, GitRemoteCommandError> {
        let mut command = options.new_command();

        command
            .arg("clone")
            .arg("--quiet")
            .arg("--single-branch")
            .arg("--no-tags")
            .arg("--branch")
            .arg(branch)
            .arg(origin)
            .arg(path.as_ref());

        if bare {
            command.arg("--bare");
        }
        GitCommandProvider::run_command(&mut command)?;

        Ok(GitCommandProvider {
            options,
            workdir: (!bare).then(|| path.as_ref().to_path_buf()),
            path: path.as_ref().into(),
        })
    }

    /// Clone a local repository into `dest` using `--shared` and check out `rev`.
    ///
    /// `--shared` means the clone's object store is backed by `source` via a
    /// `.git/objects/info/alternates` reference rather than copying or
    /// hardlinking objects.  This has two advantages over a plain local clone:
    ///
    /// * It is fast and space-efficient regardless of whether `source` and
    ///   `dest` are on the same filesystem (a plain clone falls back to
    ///   copying all objects when they are not).
    /// * Build scripts get full access to history, tags, `git describe`, and
    ///   `git ls-files` because all objects are reachable through the
    ///   alternates pointer.
    ///
    /// The alternates pointer is safe here because this clone is only used
    /// for `sandbox = "off"` manifest builds, where Nix does not apply
    /// filesystem namespace isolation.  The build process therefore has
    /// unrestricted access to the host filesystem and can always follow the
    /// alternates path back to `source`.  (For `sandbox = "pure"` builds a
    /// `git+file://` flake ref is used instead so that Nix can import the
    /// source into the store before applying its sandbox.)
    pub fn clone_shared_rev(
        source: impl AsRef<Path>,
        dest: impl AsRef<Path>,
        rev: &str,
    ) -> Result<Self, GitCommandError> {
        let options = GitCommandOptions::default();

        let mut clone_cmd = options.new_command();
        clone_cmd
            .arg("clone")
            .arg("--quiet")
            .arg("--shared")
            .arg("--no-checkout")
            .arg(source.as_ref())
            .arg(dest.as_ref());
        GitCommandProvider::run_command(&mut clone_cmd)?;

        let clone = GitCommandProvider {
            options,
            workdir: Some(dest.as_ref().to_path_buf()),
            path: dest.as_ref().to_path_buf(),
        };

        let mut checkout_cmd = clone.new_command();
        checkout_cmd.arg("checkout").arg("--quiet").arg(rev);
        GitCommandProvider::run_command(&mut checkout_cmd)?;

        Ok(clone)
    }

    /// Clone a branch from a remote repository using default options
    pub fn clone_branch(
        origin: impl AsRef<OsStr>,
        path: impl AsRef<Path>,
        branch: &str,
        bare: bool,
    ) -> Result<GitCommandProvider, GitRemoteCommandError> {
        Self::clone_branch_with(GitCommandOptions::default(), origin, path, branch, bare)
    }

    /// Fetch branch and update the corresponding local ref
    pub fn fetch_branch(
        &self,
        repository: &str,
        branch: &str,
    ) -> Result<(), GitRemoteCommandError> {
        self.fetch_ref(
            repository,
            &format!("refs/heads/{branch}:refs/heads/{branch}"),
        )
    }

    pub fn fetch_ref(&self, repository: &str, r#ref: &str) -> Result<(), GitRemoteCommandError> {
        GitCommandProvider::run_command(
            self.new_command().arg("fetch").arg(repository).arg(r#ref),
        )?;
        Ok(())
    }

    /// Like [GitCommandProvider::push] but allows to specify the refspec explicitly
    /// and returns the (push status flag)[https://git-scm.com/docs/git-push#Documentation/git-push.txt-flag]
    /// if successful.
    pub fn push_ref(
        &self,
        repository: impl AsRef<str>,
        push_spec: impl AsRef<str>,
        force: bool,
    ) -> Result<PushFlag, GitRemoteCommandError> {
        let mut command = self.new_command();
        command
            .arg("push")
            .arg("--porcelain")
            .arg(repository.as_ref())
            .arg(push_spec.as_ref());

        if force {
            command.arg("--force");
        }

        let flag = match GitCommandProvider::run_command(&mut command) {
            Ok(out) => PushFlag::from_stdout(&out.to_string_lossy())
                .expect("canonical git output should parse"),
            Err(ref err) if err.is_access_denied() => {
                debug!("Access denied: {err}");
                return Err(GitRemoteCommandError::AccessDenied);
            },
            Err(ref err @ GitCommandError::BadExit(_, ref stdout, _))
                if PushFlag::from_stdout(stdout) == Ok(PushFlag::Rejected) =>
            {
                debug!("Branches diverged: {err}");
                return Err(GitRemoteCommandError::Diverged);
            },
            Err(e) => return Err(e.into()),
        };

        Ok(flag)
    }

    /// Deletes the specified branch
    pub fn delete_branch(&self, branch: &str, force: bool) -> Result<(), GitCommandError> {
        let mut command = {
            let mut command = self.new_command();
            command.arg("branch");
            command.arg("--delete");
            if force {
                command.arg("--force");
            }
            command.arg(branch);
            command
        };
        GitCommandProvider::run_command(&mut command)?;
        Ok(())
    }

    /// Update the options used by this provider.
    ///
    /// It is preferable to set the options when creating the provider
    /// via [GitCommandProvider::open_with] or [GitCommandProvider::clone_branch_with].
    pub fn set_options(&mut self, options: GitCommandOptions) {
        self.options = options;
    }

    /// Get the options used by this provider
    ///
    /// This can be used to create a new provider with the same options
    /// or modify the options of this provider.
    pub fn get_options(&self) -> &GitCommandOptions {
        &self.options
    }

    /// Get a mutable reference to the options used by this provider
    ///
    /// This can be used to create a new provider with the same options
    /// or modify the options of this provider without cloning.
    pub fn get_options_mut(&mut self) -> &mut GitCommandOptions {
        &mut self.options
    }
}

#[derive(Error, Debug)]
pub enum GitCommandDiscoverError {
    #[error(transparent)]
    Command(#[from] GitCommandError),
    #[error("Git directory is not valid unicode")]
    GitDirEncoding,
    #[error("Git returned an unexpected output: {0}")]
    UnexpectedOutput(String),
}

#[derive(Error, Debug)]
pub enum GitCommandOpenError {
    #[error(transparent)]
    Command(#[from] GitCommandError),
    #[error(transparent)]
    Discover(#[from] GitCommandDiscoverError),
    #[error("Path is subdirectory of a git repository")]
    Subdirectory,
    #[error("Could not canonicalize path: {0}")]
    Canonicalize(std::io::Error),
}

#[derive(Error, Debug)]
pub enum GitCommandGetOriginError {
    #[error(transparent)]
    Command(GitCommandError),
    #[error("Couldn't determine upstream remote name for the current HEAD")]
    NoUpstream,
    #[error("access denied: {0}")]
    AccessDenied(GitCommandError),
    /// A tracked tag cannot serve as the publish branch.
    #[error("upstream '{upstream}' is not a branch")]
    UpstreamNotABranch { upstream: String },
    /// Multiple exact rows violate Git's unique-ref invariant; do not choose one.
    #[error("found multiple upstream rows for '{ref_}': {rows:?}")]
    AmbiguousLocalRef { ref_: String, rows: Vec<String> },
}

impl From<GitCommandError> for GitCommandGetOriginError {
    fn from(err: GitCommandError) -> Self {
        if err.is_access_denied() {
            debug!("Access denied: {err}");
            GitCommandGetOriginError::AccessDenied(err)
        } else {
            GitCommandGetOriginError::Command(err)
        }
    }
}

#[derive(Error, Debug)]
pub enum GitCommandBranchHashError {
    #[error(transparent)]
    Command(#[from] GitCommandError),
    #[error("Could not convert hash to unicode")]
    HashNotUnicode,
    #[error("Branch does not exist")]
    DoesNotExist,
}

impl GitDiscoverError for GitCommandDiscoverError {
    fn not_found(&self) -> bool {
        match self {
            // TODO: handle errors
            GitCommandDiscoverError::Command(_) => true,
            _ => false,
        }
    }
}

#[derive(Error, Debug)]
pub enum GitRemoteCommandError {
    #[error(transparent)]
    Command(GitCommandError),
    #[error("access denied")]
    AccessDenied,
    #[error("branches diverged")]
    Diverged,
    #[error("ref not found")]
    RefNotFound(String),
}

/// Failure message when _fetching_ a specific ref
const REF_NOT_FOUND_ERR_PREFIX: &str = "fatal: couldn't find remote ref ";
/// Message prefix when _fetching_ a missing branch
const REMOTE_BRANCH_NOT_FOUND_ERR_PREFIX: &str = "warning: Could not find remote branch ";
/// Message prefix when _cloning_ a missing branch of a repo
const REMOTE_BRANCH_NOT_FOUND_IN_UPSTREAM_ERR_PREFIX: &str = "fatal: Remote branch ";
/// Extract the missing ref or branch name from a git stderr line.
fn parse_ref_not_found(stderr: &str) -> Option<&str> {
    stderr.lines().find_map(|line| {
        if let Some(ref_name) = line.strip_prefix(REF_NOT_FOUND_ERR_PREFIX) {
            return Some(ref_name);
        }
        if let Some(branch_name) = line.strip_prefix(REMOTE_BRANCH_NOT_FOUND_ERR_PREFIX) {
            return Some(branch_name.strip_suffix(" to clone").unwrap_or(branch_name));
        }
        if let Some(branch_name) = line.strip_prefix(REMOTE_BRANCH_NOT_FOUND_IN_UPSTREAM_ERR_PREFIX)
        {
            return Some(
                branch_name
                    .rsplit_once(" not found in upstream ")
                    .map_or(branch_name, |(name, _)| name),
            );
        }
        None
    })
}

/// Parse one `git for-each-ref` record into a [BranchInfo], skipping symbolic refs.
fn parse_branch_info_line(line: &str) -> Result<Option<BranchInfo>, GitCommandError> {
    let mut fields = line.splitn(4, '\t');
    let (Some(refname), Some(rev), Some(symref), Some(description)) =
        (fields.next(), fields.next(), fields.next(), fields.next())
    else {
        return Err(GitCommandError::InvalidOutput(format!(
            "unexpected git for-each-ref output: {line}"
        )));
    };

    // Symbolic refs (e.g. `refs/remotes/origin/HEAD`) are aliases, not branches.
    if !symref.is_empty() {
        return Ok(None);
    }

    let (remote, name) = if let Some(local) = refname.strip_prefix("refs/heads/") {
        (None, local)
    } else if let Some((remote, branch)) = refname
        .strip_prefix("refs/remotes/")
        .and_then(|remote_ref| remote_ref.split_once('/'))
    {
        (Some(remote.to_string()), branch)
    } else {
        return Err(GitCommandError::InvalidOutput(format!(
            "unexpected refname in git for-each-ref output: {refname}"
        )));
    };

    Ok(Some(BranchInfo {
        name: name.to_string(),
        remote,
        rev: rev.to_string(),
        description: description.to_string(),
    }))
}

impl From<GitCommandError> for GitRemoteCommandError {
    fn from(err: GitCommandError) -> Self {
        if err.is_access_denied() {
            debug!("Access denied: {err}");
            return GitRemoteCommandError::AccessDenied;
        }
        if let GitCommandError::BadExit(_, ref stdout, ref stderr) = err {
            if stdout.contains("[rejected] (fetch first)") {
                debug!("Branches diverged: {err}");
                return GitRemoteCommandError::Diverged;
            }
            if let Some(ref_name) = parse_ref_not_found(stderr) {
                debug!("Ref not found: {ref_name}");
                return GitRemoteCommandError::RefNotFound(ref_name.to_string());
            }
        }
        GitRemoteCommandError::Command(err)
    }
}

/// A simple Git Provider that uses the git
/// command. This would require that git is installed.
impl GitProvider for GitCommandProvider {
    type AddError = GitCommandError;
    type AddRemoteError = GitCommandError;
    type CheckoutError = GitCommandError;
    type CloneError = GitRemoteCommandError;
    type CommitError = GitCommandError;
    type DiscoverError = GitCommandDiscoverError;
    type FetchError = GitRemoteCommandError;
    type GetOriginError = GitCommandGetOriginError;
    type InitError = GitCommandError;
    type ListBranchesError = GitCommandError;
    type MvError = GitCommandError;
    type PushError = GitRemoteCommandError;
    type RemoteRevError = GitCommandError;
    type RenameError = GitCommandError;
    type RevListError = GitCommandError;
    type RmError = GitCommandError;
    type SetOriginError = GitCommandError;
    type ShowDateError = GitCommandError;
    type ShowError = GitCommandError;
    type StatusError = GitCommandError;

    /// Discover a git repository at `path` and return a provider with default options
    ///
    /// Use DiscoverError::not_found() to check if the path is not a git repo.
    fn discover<P: AsRef<Path>>(path: P) -> Result<Self, Self::DiscoverError> {
        let options = GitCommandOptions::default();
        let bare = Self::is_bare_repo(&path)?;

        if bare {
            return Ok(GitCommandProvider {
                options: GitCommandOptions::default(),
                workdir: None,
                path: path.as_ref().to_path_buf(),
            });
        }

        let out = GitCommandProvider::run_command(
            options
                .new_command()
                .current_dir(&path)
                .arg("rev-parse")
                .arg("--show-toplevel"),
        )?;

        let out_str = out
            .to_str()
            .ok_or(GitCommandDiscoverError::GitDirEncoding)?;

        let workdir = PathBuf::from(out_str.trim());

        Ok(GitCommandProvider {
            options,
            workdir: Some(workdir.clone()),
            path: workdir,
        })
    }

    fn init<P: AsRef<Path>>(path: P, bare: bool) -> Result<GitCommandProvider, Self::InitError> {
        let options = GitCommandOptions::default();
        Self::init_with(options, path, bare)
    }

    fn clone<O: AsRef<OsStr>, P: AsRef<Path>>(
        origin: O,
        path: P,
        bare: bool,
    ) -> Result<Self, Self::CloneError> {
        let options = GitCommandOptions::default();
        let mut command = options.new_command();
        command.current_dir(&path);
        command.arg("clone");
        if bare {
            command.arg("--bare");
        }
        command.arg("--quiet");

        command.arg(origin.as_ref());
        command.arg("./");

        let _out = GitCommandProvider::run_command(&mut command)?;
        Ok(GitCommandProvider {
            options,
            workdir: (!bare).then(|| path.as_ref().to_path_buf()),
            path: path.as_ref().into(),
        })
    }

    fn status(&self) -> Result<StatusInfo, Self::StatusError> {
        let mut command = self.new_command();
        command.arg("rev-parse");
        command.arg("HEAD");
        let rev = {
            let rev_output = GitCommandProvider::run_command(&mut command)?;
            let as_str = rev_output.to_string_lossy();
            as_str.trim().to_string()
        };

        let is_dirty = {
            let mut command = self.new_command();
            command.arg("status");
            command.arg("--porcelain");
            command.arg("--untracked-files=no");

            let dirty_output = GitCommandProvider::run_command(&mut command)?;
            let as_str = dirty_output.to_string_lossy();
            !as_str.trim().is_empty()
        };

        let ref_ = {
            let mut command = self.new_command();
            command.arg("symbolic-ref");
            command.arg("--quiet");
            command.arg("HEAD");
            let ref_output_result = GitCommandProvider::run_command(&mut command);
            match ref_output_result {
                Ok(ref_) => Some(ref_.to_string_lossy().trim().to_string()),
                Err(GitCommandError::BadExit(1, _, _)) => None,
                Err(e) => Err(e)?,
            }
        };
        Ok(StatusInfo {
            rev: rev.clone(),
            rev_count: self.rev_count(&rev)?,
            rev_date: self.rev_date(&rev)?,
            ref_,
            is_dirty,
        })
    }

    fn checkout(&self, name: &str, orphan: bool) -> Result<(), Self::CheckoutError> {
        let mut command = self.new_command();
        command.arg("checkout");
        if orphan {
            command.arg("--orphan");
        }

        command.arg(name);

        let _out = GitCommandProvider::run_command(&mut command)?;
        Ok(())
    }

    fn add_remote(&self, origin_name: &str, url: &str) -> Result<(), Self::AddRemoteError> {
        let _out = GitCommandProvider::run_command(
            self.new_command()
                .arg("remote")
                .arg("add")
                .arg(origin_name)
                .arg(url),
        )?;

        Ok(())
    }

    fn rename_branch(&self, new_name: &str) -> Result<(), Self::RenameError> {
        let _out = GitCommandProvider::run_command(
            self.new_command().arg("branch").arg("-m").arg(new_name),
        )?;
        Ok(())
    }

    fn set_origin(&self, branch: &str, origin_name: &str) -> Result<(), Self::SetOriginError> {
        let _out = GitCommandProvider::run_command(
            self.new_command()
                .arg("branch")
                .arg("--set-upstream-to")
                .arg(format!("{origin_name}/{branch}")),
        )?;

        Ok(())
    }

    /// Retrieve the upstream remote of `local_branch_ref`, a full local ref
    /// (e.g. `refs/heads/main`).
    ///
    /// Require an exact ref match: `for-each-ref <pattern>` also returns
    /// deeper refs sharing its prefix. Read the remote name from Git's own
    /// field because a remote name can itself contain `/`.
    fn get_current_branch_remote_info(
        &self,
        local_branch_ref: &str,
    ) -> Result<OriginInfo, Self::GetOriginError> {
        let output = GitCommandProvider::run_command(
            self.new_command()
                .arg("for-each-ref")
                .arg("--format=%(refname)\t%(upstream:remoteref)\t%(upstream:remotename)")
                .arg(local_branch_ref),
        )?;
        let text = output.to_string_lossy();
        let rows: Vec<&str> = text
            .lines()
            .filter(|line| line.split('\t').next() == Some(local_branch_ref))
            .collect();

        let row = match rows.as_slice() {
            [] => return Err(GitCommandGetOriginError::NoUpstream),
            [row] => *row,
            _ => {
                return Err(GitCommandGetOriginError::AmbiguousLocalRef {
                    ref_: local_branch_ref.to_string(),
                    rows: rows.into_iter().map(str::to_string).collect(),
                });
            },
        };

        let mut fields = row.split('\t');
        let _refname = fields.next();
        let upstream_ref = fields.next().unwrap_or("").to_string();
        let remote_name = fields.next().unwrap_or("").to_string();

        if upstream_ref.is_empty() {
            return Err(GitCommandGetOriginError::NoUpstream);
        }
        if !upstream_ref.starts_with("refs/heads/") {
            return Err(GitCommandGetOriginError::UpstreamNotABranch {
                upstream: upstream_ref,
            });
        }

        let url = GitCommandProvider::run_command(
            self.new_command()
                .arg("remote")
                .arg("get-url")
                .arg(&remote_name),
        )?
        .to_string_lossy()
        .trim()
        .to_string();

        Ok(OriginInfo {
            name: remote_name,
            url,
            reference: upstream_ref,
        })
    }

    fn mv(&self, from: &Path, to: &Path) -> Result<(), Self::MvError> {
        let _out = GitCommandProvider::run_command(
            self.new_command()
                .arg("mv")
                .arg(format!("{}", from.as_os_str().to_string_lossy()))
                .arg(format!("{}", to.as_os_str().to_string_lossy())),
        )?;

        Ok(())
    }

    fn rm(
        &self,
        paths: &[&Path],
        recursive: bool,
        force: bool,
        cached: bool,
    ) -> Result<(), Self::MvError> {
        let mut command = self.new_command();

        command.arg("rm");

        if recursive {
            command.arg("-r");
        }
        if force {
            command.arg("--force");
        }
        if cached {
            command.arg("--cached");
        }

        for path in paths {
            command.arg(format!("{}", path.as_os_str().to_string_lossy()));
        }

        let _out = GitCommandProvider::run_command(&mut command)?;

        Ok(())
    }

    fn add(&self, paths: &[&Path]) -> Result<(), Self::MvError> {
        let mut command = self.new_command();
        command.arg("add");
        for path in paths {
            command.arg(path);
        }

        let _out = GitCommandProvider::run_command(&mut command)?;

        Ok(())
    }

    fn commit(&self, message: &str) -> Result<(), Self::CommitError> {
        let mut command = self.new_command();
        command.arg("commit");
        command.args(["-m", message]);

        let _out = GitCommandProvider::run_command(&mut command)?;
        Ok(())
    }

    fn show(&self, object: &str) -> Result<OsString, Self::ShowError> {
        let mut command = self.new_command();
        command.arg("show");
        command.arg(object);

        GitCommandProvider::run_command(&mut command)
    }

    fn list_branches(&self) -> Result<Vec<BranchInfo>, Self::ListBranchesError> {
        let mut command = self.new_command();
        command.args([
            "for-each-ref",
            "--format=%(refname)%09%(objectname)%09%(symref)%09%(contents:subject)",
            "refs/heads",
            "refs/remotes",
        ]);

        let output = GitCommandProvider::run_command(&mut command)?;
        output
            .to_string_lossy()
            .lines()
            .filter(|line| !line.is_empty())
            .filter_map(|line| parse_branch_info_line(line).transpose())
            .collect()
    }

    fn list_files_untracked(&self, path: &Path) -> Result<Vec<String>, GitCommandError> {
        let mut command = self.new_command();
        command.args(["ls-files", "--others", "--exclude-standard", "-z", "--"]);
        command.arg(path);
        let output = GitCommandProvider::run_command(&mut command)?;
        let stdout = output.to_string_lossy();
        let files = stdout
            .split('\0')
            .filter(|s| !s.is_empty())
            .map(|s| s.to_string())
            .collect();
        Ok(files)
    }

    fn fetch(&self) -> Result<(), Self::FetchError> {
        GitCommandProvider::run_command(self.new_command().arg("fetch").arg("--all"))?;
        Ok(())
    }

    fn push(&self, remote: &str, force: bool) -> Result<(), Self::PushError> {
        let mut command = self.new_command();
        command.arg("push");
        command.arg("--porcelain");
        command.arg("-u");
        command.arg(remote);
        command.arg("HEAD");

        if force {
            command.arg("--force");
        }

        let _out = GitCommandProvider::run_command(&mut command)?;
        Ok(())
    }

    fn workdir(&self) -> Option<&Path> {
        self.workdir.as_ref().map(|x| x.as_ref())
    }

    fn path(&self) -> &Path {
        self.path.as_ref()
    }

    fn rev_count(&self, rev: &str) -> Result<u64, Self::RevListError> {
        let mut command = self.new_command();
        command.arg("rev-list");
        command.arg("--count");
        command.arg(rev);

        let out = GitCommandProvider::run_command(&mut command)?;
        let output = out.to_string_lossy();
        let Ok(count) = output.trim().parse::<u64>() else {
            return Err(GitCommandError::BadExit(
                1,
                output.into_owned(),
                "Unable to parse rev-list output".to_string(),
            ));
        };
        Ok(count)
    }

    fn rev_date(&self, rev: &str) -> Result<DateTime<Utc>, Self::ShowDateError> {
        let mut command = self.new_command();
        command.arg("show");
        command.arg("-s");
        command.arg("--date=rfc");
        command.arg("--format=%cd");
        command.arg(rev);

        let out = GitCommandProvider::run_command(&mut command)?;
        let output = out.to_string_lossy();
        let Ok(date_fixed_offset) = DateTime::parse_from_rfc2822(output.trim()) else {
            return Err(GitCommandError::BadExit(
                1,
                output.into_owned(),
                "Unable to parse date in git show output".to_string(),
            ));
        };
        Ok(date_fixed_offset.with_timezone(&Utc))
    }

    /// Returns a list of remote names configured for this repo.
    fn remotes(&self) -> Result<Vec<String>, GitCommandError> {
        let mut command = self.new_command();
        command.arg("remote");
        let output = Self::run_command(&mut command)?
            .into_string()
            .map_err(|s| GitCommandError::InvalidOutput(s.to_string_lossy().to_string()))?;
        let remotes = output
            .lines()
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .collect();
        Ok(remotes)
    }

    /// Returns the URL for the provided remote name, erroring if the remote
    /// does not exist or the URL can't be parsed.
    fn remote_url(&self, name: &str) -> Result<String, GitCommandError> {
        let mut command = self.new_command();
        command.args(["remote", "get-url", name]);
        let output = Self::run_command(&mut command)?
            .into_string()
            .map(|s| s.trim().to_string())
            .map_err(|s| GitCommandError::InvalidOutput(s.to_string_lossy().trim().to_string()))?;
        Ok(output)
    }

    /// Returns the list of branches that contain the provided revision.
    fn remote_branches_containing_revision(
        &self,
        rev: &str,
    ) -> Result<Vec<String>, GitCommandError> {
        let mut command = self.new_command();
        command.args(["branch", "--remotes", "--contains", rev]);
        let output = Self::run_command(&mut command)?
            .into_string()
            .map_err(|s| GitCommandError::InvalidOutput(s.to_string_lossy().to_string()))?;
        let branches = output
            .lines()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .collect();
        Ok(branches)
    }

    fn rev_exists_on_remote(
        &self,
        rev: &str,
        remote_name: &str,
    ) -> Result<bool, Self::RemoteRevError> {
        let mut command = self.new_command();
        // This git command returns ancestor revisions that we have in common
        // with the remote.
        command.args([
            "fetch",
            "--negotiate-only",
            format!("--negotiation-tip={rev}").as_str(),
            remote_name,
        ]);
        Self::run_command(&mut command).map(|output| {
            // The command output is a revision, but it's not always
            // the revision you expect so you need to double check
            // that you got back the revision you were looking for.
            let output = output.to_string_lossy();
            rev == output.trim()
        })
    }
}

pub mod test_helpers {

    use super::*;

    /// A provider with path set to /does-not-exist for use in tests
    pub fn mock_provider() -> GitCommandProvider {
        GitCommandProvider {
            options: GitCommandOptions::default(),
            workdir: None,
            path: PathBuf::from("/does-not-exist"),
        }
    }
}

#[cfg(test)]
pub mod tests {

    use std::collections::HashMap;
    use std::fs;
    use std::io::{BufRead, BufReader, Write};
    use std::net::{SocketAddr, TcpListener, TcpStream};
    use std::os::unix::fs::PermissionsExt;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::thread;

    use pretty_assertions::assert_eq;
    use tempfile::TempDir;

    use super::*;

    pub fn test_git_options() -> GitCommandOptions {
        let mut options = GitCommandOptions::default();
        options.add_config_flag("user.name", "Test User");
        options.add_config_flag("user.email", "test@example.com");
        // Pin the initial branch so tests creating `main` do not collide on
        // git builds or user configs where `init.defaultBranch` is `main`.
        options.add_config_flag("init.defaultBranch", "master");
        options
    }

    /// Configure `options` so git ignores host config, `~/.netrc`, and terminal prompts.
    fn configure_isolated_http_options(
        options: &mut GitCommandOptions,
        home: &Path,
        credential_helper: &str,
    ) {
        options.add_env_var("HOME", home.to_string_lossy());
        options.add_env_var("GIT_CONFIG_SYSTEM", "/dev/null");
        options.add_env_var("GIT_CONFIG_GLOBAL", "/dev/null");
        options.add_env_var("GIT_TERMINAL_PROMPT", "0");
        options.add_config_flag("credential.helper", credential_helper);
    }

    /// Wrap git in `repo` with a shell script prefix that falls back to `GIT_BIN`.
    fn wrap_git_with_script(repo: &mut GitCommandProvider, tempdir: &TempDir, prefix: &str) {
        let git_wrapper = tempdir.path().join("git-wrapper");
        fs::write(
            &git_wrapper,
            format!("#!/bin/sh\n{prefix}\nexec \"{}\" \"$@\"\n", *GIT_BIN),
        )
        .unwrap();
        let mut permissions = fs::metadata(&git_wrapper).unwrap().permissions();
        permissions.set_mode(0o755);
        fs::set_permissions(&git_wrapper, permissions).unwrap();
        repo.options.set_exe(git_wrapper.to_string_lossy());
    }

    struct MockHttpServer {
        url: String,
        addr: SocketAddr,
        shutdown: Arc<AtomicBool>,
        handle: Option<thread::JoinHandle<()>>,
    }

    impl MockHttpServer {
        fn start(status_line: &'static str, extra_headers: &'static str) -> Self {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let addr = listener.local_addr().unwrap();
            let shutdown = Arc::new(AtomicBool::new(false));
            let thread_shutdown = Arc::clone(&shutdown);

            let handle = thread::spawn(move || {
                for stream in listener.incoming() {
                    if thread_shutdown.load(Ordering::SeqCst) {
                        break;
                    }
                    let Ok(mut stream) = stream else {
                        continue;
                    };
                    let mut reader = BufReader::new(stream.try_clone().unwrap());
                    let mut line = String::new();
                    while let Ok(n) = reader.read_line(&mut line) {
                        if n == 0 || line == "\r\n" || line == "\n" {
                            break;
                        }
                        line.clear();
                    }
                    let response = format!(
                        "HTTP/1.1 {status_line}\r\n{extra_headers}Content-Length: 0\r\nConnection: close\r\n\r\n"
                    );
                    let _ = stream.write_all(response.as_bytes());
                    let _ = stream.flush();
                }
            });

            Self {
                url: format!("http://{addr}/repo.git"),
                addr,
                shutdown,
                handle: Some(handle),
            }
        }
    }

    impl Drop for MockHttpServer {
        fn drop(&mut self) {
            self.shutdown.store(true, Ordering::SeqCst);
            let _ = TcpStream::connect(self.addr);
            if let Some(handle) = self.handle.take() {
                let _ = handle.join();
            }
        }
    }

    pub fn init_temp_repo(bare: bool) -> (GitCommandProvider, tempfile::TempDir) {
        let tempdir_handle = tempfile::tempdir_in(std::env::temp_dir()).unwrap();
        let git_command_provider =
            GitCommandProvider::init_with(test_git_options(), tempdir_handle.path(), bare).unwrap();
        (git_command_provider, tempdir_handle)
    }

    pub fn init_temp_repo_with_name(
        name: &str,
        bare: bool,
    ) -> (GitCommandProvider, tempfile::TempDir) {
        let tempdir_handle =
            tempfile::TempDir::with_prefix_in(format!("{name}-"), std::env::temp_dir()).unwrap();
        let git_command_provider =
            GitCommandProvider::init_with(test_git_options(), tempdir_handle.path(), bare).unwrap();
        (git_command_provider, tempdir_handle)
    }

    pub fn commit_file(repo: &GitCommandProvider, filename: &str) {
        let file = repo.path.join(filename);
        fs::write(&file, filename).unwrap();
        repo.add(&[&file]).unwrap();
        repo.commit(filename).unwrap();
    }

    pub fn repo_local_url(repo: &impl GitProvider) -> String {
        format!("file://{}", repo.path().display())
    }

    pub fn get_remote_url(remotes: &RemoteMap, name: &str) -> String {
        repo_local_url(&remotes.get(name).unwrap().0)
    }

    pub type RemoteMap = HashMap<String, (GitCommandProvider, TempDir)>;

    pub fn create_remotes(local_repo: &impl GitProvider, remote_names: &[&str]) -> RemoteMap {
        let mut remotes = HashMap::new();
        for remote_name in remote_names.iter() {
            let (repo, tempdir) = init_temp_repo_with_name(remote_name, true);
            local_repo
                .add_remote(remote_name, &repo_local_url(&repo))
                .unwrap();
            remotes.insert(remote_name.to_string(), (repo, tempdir));
        }
        remotes
    }

    #[test]
    fn discover() {
        let (_, tempdir_handle) = init_temp_repo(false);
        let path = tempdir_handle.path().canonicalize().unwrap();
        assert_eq!(
            GitCommandProvider::discover(&path).unwrap(),
            GitCommandProvider {
                options: GitCommandOptions::default(),
                workdir: Some(path.clone()),
                path
            }
        );
    }

    #[test]
    fn discover_subdirectory() {
        let (_, tempdir_handle) = init_temp_repo(false);
        let path = tempdir_handle.path().canonicalize().unwrap();
        let subdirectory = path.join("subdirectory");
        std::fs::create_dir(&subdirectory).unwrap();
        assert_eq!(
            GitCommandProvider::discover(&subdirectory).unwrap(),
            GitCommandProvider {
                options: GitCommandOptions::default(),
                workdir: Some(path.clone()),
                path
            }
        );
    }

    #[test]
    fn discover_bare() {
        let (_, tempdir_handle) = init_temp_repo(true);
        let path = tempdir_handle.path().to_path_buf();
        assert_eq!(
            GitCommandProvider::discover(&path).unwrap(),
            GitCommandProvider {
                options: GitCommandOptions::default(),
                workdir: None,
                path
            }
        );
    }

    #[test]
    fn discover_not_git_repo() {
        let tempdir_handle = tempfile::tempdir_in(std::env::temp_dir()).unwrap();
        let path = tempdir_handle.path().to_path_buf();
        assert!(
            GitCommandProvider::discover(path)
                .err()
                .unwrap()
                .not_found()
        );
    }

    #[test]
    fn test_open() {
        let (_, tempdir_handle) = init_temp_repo(false);
        let path = tempdir_handle.path().to_path_buf();
        assert_eq!(
            GitCommandProvider::open(&path).unwrap(),
            GitCommandProvider {
                options: GitCommandOptions::default(),
                workdir: Some(path.canonicalize().unwrap()),
                path: path.canonicalize().unwrap()
            }
        );
    }

    // test opening a bare repo succeeds
    #[test]
    fn test_open_bare() {
        let (_, tempdir_handle) = init_temp_repo(true);
        let path = tempdir_handle.path().to_path_buf();
        assert_eq!(
            GitCommandProvider::open(&path).unwrap(),
            GitCommandProvider {
                options: GitCommandOptions::default(),
                workdir: None,
                path: path.canonicalize().unwrap()
            }
        );
    }

    // test opening a subdirectory of a repo fails
    #[test]
    fn test_open_subdirectory() {
        let (_, tempdir_handle) = init_temp_repo(false);
        let path = tempdir_handle.path().to_path_buf();

        let subdirectory = path.join("subdirectory");
        std::fs::create_dir(&subdirectory).unwrap();

        assert!(matches!(
            GitCommandProvider::open(subdirectory),
            Err(GitCommandOpenError::Subdirectory),
        ));
    }

    // test opening a subdirectory of a bare repo fails
    #[test]
    fn test_open_subdirectory_bare() {
        let (_, tempdir_handle) = init_temp_repo(true);

        // Consider the existence of the "hooks" subdirectory as confirmation
        // of having successfully created a bare repository. We previously
        // tested for the existence of "branches", but that directory stopped
        // being created in a recent update of the GitCommandProvider.
        assert!(matches!(
            GitCommandProvider::open(tempdir_handle.path().join("hooks")),
            Err(GitCommandOpenError::Subdirectory),
        ));
    }

    #[test]
    fn test_open_nonexistent() {
        let a = GitCommandProvider::open(PathBuf::from("/does-not-exist"));
        println!("{:?}", a);
        assert!(matches!(
            GitCommandProvider::open(PathBuf::from("/does-not-exist")),
            Err(GitCommandOpenError::Discover(
                GitCommandDiscoverError::Command(GitCommandError::BadExit(128, _, _))
            )),
        ));
    }

    #[test]
    fn test_branch_contains_commit() {
        let (repo, _tempdir_handle) = init_temp_repo(false);
        repo.checkout("branch_1", true).unwrap();
        commit_file(&repo, "dummy");
        let hash_1 = repo.branch_hash("branch_1").unwrap();
        commit_file(&repo, "dummy_2");
        let hash_2 = repo.branch_hash("branch_1").unwrap();

        assert_ne!(repo.branch_hash("branch_1").unwrap(), hash_1);
        assert!(repo.branch_contains_commit(&hash_1, "branch_1").unwrap());
        assert!(repo.branch_contains_commit(&hash_2, "branch_1").unwrap());
    }

    #[test]
    fn test_commit_not_on_branch() {
        let (repo, _tempdir_handle) = init_temp_repo(false);
        repo.checkout("branch_1", true).unwrap();
        commit_file(&repo, "dummy");
        let hash_1 = repo.branch_hash("branch_1").unwrap();

        repo.checkout("branch_2", true).unwrap();
        commit_file(&repo, "dummy_2");

        assert!(!repo.branch_contains_commit(&hash_1, "branch_2").unwrap());
    }

    #[test]
    fn test_commit_not_on_any_branch() {
        let (repo, _tempdir_handle) = init_temp_repo(false);
        repo.checkout("branch_1", true).unwrap();
        commit_file(&repo, "dummy");

        assert!(!repo.branch_contains_commit("XXX", "branch_1").unwrap());
    }

    #[test]
    fn test_status_no_head() {
        let (repo, _tempdir_handle) = init_temp_repo(false);
        repo.checkout("branch_1", true).unwrap();
        let status = repo.status();
        assert!(status.is_err());
    }

    #[test]
    fn test_status() {
        let (repo, _tempdir_handle) = init_temp_repo(false);
        repo.checkout("branch_1", true).unwrap();

        let new_filename = "dummy";
        commit_file(&repo, new_filename);
        let hash_1 = repo.branch_hash("branch_1").unwrap();
        let ct = repo.rev_count("HEAD").unwrap();
        let date = repo.rev_date("HEAD").unwrap();

        let expected = StatusInfo {
            ref_: Some("refs/heads/branch_1".to_string()),
            rev: hash_1,
            rev_count: ct,
            rev_date: date,
            is_dirty: false,
        };

        let status = repo.status().unwrap();
        assert_eq!(status, expected);

        // touch a file
        let new_file_path = repo.path.join(new_filename);
        fs::write(&new_file_path, "new content").unwrap();

        let status = repo.status().unwrap();
        assert_eq!(status, StatusInfo {
            is_dirty: true,
            ..expected
        });
    }

    #[test]
    fn status_on_detached_head_has_no_branch_ref() {
        let (repo, _tempdir_handle) = init_temp_repo(false);
        repo.checkout("main", true).unwrap();
        commit_file(&repo, "init.txt");
        let current = repo.status().unwrap();

        GitCommandProvider::run_command(repo.new_command().args(["tag", "v1"])).unwrap();
        GitCommandProvider::run_command(repo.new_command().args(["checkout", "--detach", "v1"]))
            .unwrap();
        assert_eq!(repo.status().unwrap(), StatusInfo {
            ref_: None,
            ..current.clone()
        });

        repo.checkout("main", false).unwrap();
        GitCommandProvider::run_command(repo.new_command().args(["checkout", "--detach", "HEAD"]))
            .unwrap();

        assert_eq!(repo.status().unwrap(), StatusInfo {
            ref_: None,
            ..current
        });
    }

    #[test]
    fn test_rev_count() {
        let (repo, _tempdir_handle) = init_temp_repo(false);
        repo.checkout("branch_1", true).unwrap();
        let ct = repo.rev_count("HEAD");
        assert!(ct.is_err());

        commit_file(&repo, "dummy");
        let hash_1 = repo.branch_hash("branch_1").unwrap();
        let ct = repo.rev_count("HEAD").unwrap();
        assert_eq!(ct, 1);

        commit_file(&repo, "dummy2");
        let ct = repo.rev_count("HEAD").unwrap();
        assert_eq!(ct, 2);

        let ct = repo.rev_count(&hash_1).unwrap();
        assert_eq!(ct, 1);
    }

    #[test]
    fn test_rev_date() {
        let (repo, _tempdir_handle) = init_temp_repo(false);
        repo.checkout("branch_1", true).unwrap();
        let date = repo.rev_date("HEAD");
        assert!(date.is_err());

        commit_file(&repo, "dummy");
        let hash_1 = repo.branch_hash("branch_1").unwrap();
        let date = repo.rev_date(&hash_1).unwrap();
        assert!(Utc::now().signed_duration_since(date) < chrono::Duration::seconds(5));
    }

    #[test]
    fn test_branch_hash() {
        let (repo, _tempdir_handle) = init_temp_repo(false);
        repo.checkout("branch_1", true).unwrap();

        commit_file(&repo, "dummy");

        assert!(repo.branch_hash("branch_1").unwrap().len() == 40);
    }

    #[test]
    fn test_branch_does_not_exist() {
        let (repo, _tempdir_handle) = init_temp_repo(false);

        assert!(!repo.has_branch("branch_1").unwrap());
    }

    #[test]
    fn missing_branch_with_git_wrapper_stderr_returns_does_not_exist() {
        let (mut repo, tempdir_handle) = init_temp_repo(false);
        wrap_git_with_script(
            &mut repo,
            &tempdir_handle,
            "printf '%s\\n' 'wrapper diagnostic' >&2",
        );

        match repo.branch_hash("branch_1") {
            Err(GitCommandBranchHashError::DoesNotExist) => {},
            result => panic!("expected DoesNotExist, got {result:?}"),
        }
    }

    #[test]
    fn test_create_branch() {
        let (repo, _tempdir_handle) = init_temp_repo(false);
        repo.checkout("branch_1", true).unwrap();
        commit_file(&repo, "dummy");
        let hash = repo.branch_hash("branch_1").unwrap();

        repo.create_branch("test", &hash).unwrap();
        assert_eq!(repo.branch_hash("test").unwrap(), hash)
    }

    // test that clone_branch only clones the specified branch
    #[test]
    fn test_clone_branch() {
        // create two branches in repo: branch_1 and branch_2
        let (repo, _tempdir_handle) = init_temp_repo(false);
        repo.checkout("branch_1", true).unwrap();
        commit_file(&repo, "dummy");
        let hash_branch_1 = repo.branch_hash("branch_1").unwrap();

        repo.checkout("branch_2", true).unwrap();
        commit_file(&repo, "dummy_2");
        let hash_branch_2 = repo.branch_hash("branch_2").unwrap();

        // clone only branch_1 branch to repo_2
        let tempdir_handle_2 = tempfile::tempdir_in(std::env::temp_dir()).unwrap();
        // Specify file:// so that extra commits aren't copied
        // "If you specify file://, Git fires up the processes that it normally
        // uses to transfer data over a network"
        // https://git-scm.com/book/en/v2/Git-on-the-Server-The-Protocols
        let repo_2 = GitCommandProvider::clone_branch(
            format!("file://{}", &repo.path.to_str().unwrap()),
            tempdir_handle_2.path(),
            "branch_1",
            true,
        )
        .unwrap();

        // assert repo_2 has branch_1 branch with the correct hash, but does not have
        // branch_2 or the commit on branch_2
        assert_eq!(repo_2.branch_hash("branch_1").unwrap(), hash_branch_1);
        assert!(!repo_2.has_branch("branch_2").unwrap());
        assert!(!repo_2.contains_commit(&hash_branch_2).unwrap());
    }

    #[test]
    fn test_fetch_branch() {
        // create three branches in repo: branch_1, branch_2, and branch_3
        let (repo, _tempdir_handle) = init_temp_repo(false);
        repo.checkout("branch_1", true).unwrap();
        commit_file(&repo, "dummy");
        let hash_branch_1 = repo.branch_hash("branch_1").unwrap();

        repo.checkout("branch_2", true).unwrap();
        commit_file(&repo, "dummy_2");
        let hash_branch_2 = repo.branch_hash("branch_2").unwrap();

        repo.checkout("branch_3", true).unwrap();
        commit_file(&repo, "dummy_3");
        let hash_branch_3 = repo.branch_hash("branch_3").unwrap();

        // clone only branch_1 branch to repo_2
        let tempdir_handle_2 = tempfile::tempdir_in(std::env::temp_dir()).unwrap();
        // Specify file:// so that extra commits aren't copied
        let repo_2 = GitCommandProvider::clone_branch(
            format!("file://{}", &repo.path.to_str().unwrap()),
            tempdir_handle_2.path(),
            "branch_1",
            false,
        )
        .unwrap();

        // repo_2 has branch_1 but not the commit on branch_2
        assert_eq!(repo_2.branch_hash("branch_1").unwrap(), hash_branch_1);
        assert!(!repo_2.contains_commit(&hash_branch_2).unwrap());

        // fetch branch_2
        repo_2.fetch_branch("origin", "branch_2").unwrap();
        assert_eq!(repo_2.branch_hash("branch_2").unwrap(), hash_branch_2);
        // repo_2 has branch_2 but not the commit on branch_3
        assert_eq!(repo_2.branch_hash("branch_2").unwrap(), hash_branch_2);
        assert!(!repo_2.contains_commit(&hash_branch_3).unwrap());
    }

    #[test]
    fn test_fetch_ref() {
        // create three branches in repo: branch_1, branch_2, and branch_3
        let (repo, _tempdir_handle) = init_temp_repo(false);
        repo.checkout("branch_1", true).unwrap();
        commit_file(&repo, "dummy");

        repo.checkout("branch_2", true).unwrap();
        commit_file(&repo, "dummy_2");
        let hash_branch_2 = repo.branch_hash("branch_2").unwrap();

        repo.checkout("branch_3", true).unwrap();
        commit_file(&repo, "dummy_3");
        let hash_branch_3 = repo.branch_hash("branch_3").unwrap();

        // clone only branch_1 to repo_2
        let tempdir_handle_2 = tempfile::tempdir_in(std::env::temp_dir()).unwrap();
        // Specify file:// so that extra commits aren't copied
        let repo_2 = GitCommandProvider::clone_branch(
            format!("file://{}", &repo.path.to_str().unwrap()),
            tempdir_handle_2.path(),
            "branch_1",
            false,
        )
        .unwrap();

        assert!(!repo_2.contains_commit(&hash_branch_2).unwrap());
        repo_2.fetch_ref("origin", &hash_branch_2).unwrap();
        assert!(repo_2.contains_commit(&hash_branch_2).unwrap());
        assert!(!repo_2.contains_commit(&hash_branch_3).unwrap());
    }

    #[test]
    fn test_fetch_bad_ref() {
        let (repo, _tempdir_handle) = init_temp_repo(false);
        repo.checkout("branch_1", true).unwrap();
        commit_file(&repo, "dummy");

        let tempdir_handle_2 = tempfile::tempdir_in(std::env::temp_dir()).unwrap();
        let repo_2 =
            GitCommandProvider::clone_branch(&repo.path, tempdir_handle_2.path(), "branch_1", true)
                .unwrap();

        assert!(matches!(
            repo_2.fetch_ref("origin", "does-not-exist"),
            Err(GitRemoteCommandError::RefNotFound(_))
        ));
    }

    #[test]
    fn test_reset_branch_existing() {
        // create two branches in repo: branch_1 and branch_2
        let (repo, _tempdir_handle) = init_temp_repo(false);
        repo.checkout("branch_1", true).unwrap();
        commit_file(&repo, "dummy");

        repo.checkout("branch_2", true).unwrap();
        commit_file(&repo, "dummy_2");
        let hash_branch_2 = repo.branch_hash("branch_2").unwrap();

        // reset branch_1 to branch_2
        assert_ne!(repo.branch_hash("branch_1").unwrap(), hash_branch_2);
        repo.reset_branch("branch_1", &hash_branch_2).unwrap();
        assert_eq!(repo.branch_hash("branch_1").unwrap(), hash_branch_2)
    }

    #[test]
    fn test_reset_branch_new() {
        // create two branches in repo: branch_1 and branch_2
        let (repo, _tempdir_handle) = init_temp_repo(false);
        repo.checkout("branch_1", true).unwrap();
        commit_file(&repo, "dummy");

        repo.checkout("branch_2", true).unwrap();
        commit_file(&repo, "dummy_2");
        let hash_branch_2 = repo.branch_hash("branch_2").unwrap();

        // reset branch_1 to branch_2
        repo.reset_branch("branch_3", &hash_branch_2).unwrap();
        assert_eq!(repo.branch_hash("branch_3").unwrap(), hash_branch_2)
    }

    /// Test that we pushing to a read only repo fails with [GitRemoteCommandError::AccessDenied]
    #[test]
    fn test_push_access_denied() {
        let (mut repo, _tempdir_handle) = init_temp_repo(false);
        let fake_home = tempfile::tempdir().unwrap();
        repo.add_remote("origin", "https://github.com/torvalds/linux")
            .unwrap();

        {
            let options = repo.get_options_mut();
            configure_isolated_http_options(
                options,
                fake_home.path(),
                r#"!f(){ echo "username="; echo "password="; }; f"#,
            );
            options.add_config_flag("user.name", "testuser");
            options.add_config_flag("user.email", "testuser@localhost");
        }

        repo.checkout("branch_1", true).unwrap();
        commit_file(&repo, "dummy");
        let err = repo.push("origin", false).unwrap_err();
        assert!(matches!(dbg!(err), GitRemoteCommandError::AccessDenied));
    }

    /// Test that we pushing to a read only repo fails with [GitRemoteCommandError::AccessDenied]
    #[test]
    fn test_fetch_access_denied() {
        let (mut repo, _tempdir_handle) = init_temp_repo(false);
        let fake_home = tempfile::tempdir().unwrap();
        repo.add_remote("origin", "https://github.com/flox/flox-private")
            .unwrap();

        configure_isolated_http_options(
            repo.get_options_mut(),
            fake_home.path(),
            r#"!f(){ echo "username="; echo "password="; }; f"#,
        );

        let err = repo.fetch().unwrap_err();

        assert!(matches!(dbg!(err), GitRemoteCommandError::AccessDenied));
    }

    /// Test that we pushing to a read only repo fails with [GitRemoteCommandError::AccessDenied]
    #[test]
    fn test_clone_access_denied() {
        let tempdir = tempfile::tempdir().unwrap();
        let fake_home = tempfile::tempdir().unwrap();
        let mut options = GitCommandOptions::default();

        configure_isolated_http_options(
            &mut options,
            fake_home.path(),
            r#"!f(){ echo "username="; echo "password="; }; f"#,
        );

        let err: GitRemoteCommandError = GitCommandProvider::clone_branch_with(
            options,
            "https://github.com/flox/flox-private",
            tempdir,
            "main",
            false,
        )
        .unwrap_err();

        assert!(matches!(dbg!(err), GitRemoteCommandError::AccessDenied));
    }

    #[test]
    fn list_files_untracked_returns_untracked_and_excludes_gitignored() {
        let (repo, _tempdir_handle) = init_temp_repo(false);
        repo.checkout("branch_1", true).unwrap();

        let subdir = repo.path.join("subdir");
        fs::create_dir(&subdir).unwrap();
        commit_file(&repo, "subdir/tracked");
        fs::write(subdir.join("untracked"), "u").unwrap();
        fs::write(subdir.join("ignored"), "i").unwrap();
        fs::write(subdir.join(".gitignore"), "ignored\n").unwrap();

        let mut result = repo.list_files_untracked(&subdir).unwrap();
        result.sort();
        assert_eq!(result, vec![
            "subdir/.gitignore".to_string(),
            "subdir/untracked".to_string(),
        ]);
    }

    #[test]
    fn list_files_untracked_empty_when_all_tracked() {
        let (repo, _tempdir_handle) = init_temp_repo(false);
        repo.checkout("branch_1", true).unwrap();

        let subdir = repo.path.join("subdir");
        fs::create_dir(&subdir).unwrap();
        let tracked = subdir.join("tracked");
        fs::write(&tracked, "t").unwrap();
        repo.add(&[&tracked]).unwrap();
        repo.commit("add tracked").unwrap();

        let result = repo.list_files_untracked(&subdir).unwrap();
        assert_eq!(result, Vec::<String>::new());
    }

    #[test]
    fn identifies_local_commit_on_remote() {
        let branch_name = "some_branch";
        let (build_repo, _tempdir) = init_temp_repo(false);
        commit_file(&build_repo, "foo");
        let status = build_repo.status().unwrap();
        build_repo.create_branch(branch_name, &status.rev).unwrap();
        let _remotes = create_remotes(&build_repo, &["some_remote"]);
        build_repo
            .push_ref("some_remote", branch_name, false)
            .unwrap();
        assert!(
            build_repo
                .rev_exists_on_remote(&status.rev, "some_remote")
                .unwrap()
        );
    }

    #[test]
    fn identifies_local_commit_not_on_remote() {
        let branch_name = "some_branch";
        let (build_repo, _tempdir) = init_temp_repo(false);
        commit_file(&build_repo, "foo");
        let status = build_repo.status().unwrap();
        build_repo.create_branch(branch_name, &status.rev).unwrap();
        let _remotes = create_remotes(&build_repo, &["some_remote"]);
        build_repo
            .push_ref("some_remote", branch_name, false)
            .unwrap();
        commit_file(&build_repo, "bar");
        let status = build_repo.status().unwrap();
        assert!(
            !build_repo
                .rev_exists_on_remote(&status.rev, "some_remote")
                .unwrap()
        );
    }

    #[test]
    fn verifies_containment_on_the_advertised_branch_instead_of_any_remote_ref() {
        let (repo, _repo_dir) = init_temp_repo(false);
        let _remotes = create_remotes(&repo, &["origin"]);
        commit_file(&repo, "base");
        let base = repo.status().unwrap().rev;
        repo.create_branch("main", &base).unwrap();
        repo.checkout("main", false).unwrap();
        commit_file(&repo, "main_tip");
        repo.push_ref("origin", "main", false).unwrap();

        repo.create_branch("sibling", &base).unwrap();
        repo.checkout("sibling", false).unwrap();
        commit_file(&repo, "sibling_tip");
        let sibling = repo.status().unwrap().rev;
        repo.push_ref("origin", "sibling", false).unwrap();
        let before = mutable_git_state(&repo);

        assert!(
            repo.rev_is_on_remote_branch(&base, "origin", "refs/heads/main")
                .unwrap()
        );
        assert!(
            !repo
                .rev_is_on_remote_branch(&sibling, "origin", "refs/heads/main")
                .unwrap()
        );
        assert!(
            repo.rev_is_on_remote_branch(&sibling, "origin", "refs/heads/sibling")
                .unwrap()
        );
        assert_eq!(mutable_git_state(&repo), before);

        // Deliberately poison the cached tracking ref: the tip advertised by
        // the remote must still decide, not the cached one.
        GitCommandProvider::run_command(repo.new_command().args([
            "update-ref",
            "refs/remotes/origin/main",
            &sibling,
        ]))
        .unwrap();
        assert!(
            repo.rev_is_on_remote_branch(&base, "origin", "refs/heads/main")
                .unwrap()
        );
        assert!(
            !repo
                .rev_is_on_remote_branch(&sibling, "origin", "refs/heads/main")
                .unwrap()
        );
    }

    /// Clone `remote_url` into a fresh directory with the given extra flags.
    fn clone_remote(remote_url: &str, flags: &[&str]) -> (GitCommandProvider, tempfile::TempDir) {
        let clone_dir = tempfile::tempdir().unwrap();
        GitCommandProvider::run_command(
            test_git_options()
                .new_command()
                .arg("clone")
                .args(flags)
                .args([
                    "--branch",
                    "main",
                    remote_url,
                    clone_dir.path().to_str().unwrap(),
                ]),
        )
        .unwrap();
        (
            GitCommandProvider::open(clone_dir.path()).unwrap(),
            clone_dir,
        )
    }

    /// The Git state a read-only check must leave untouched: every ref, the
    /// contents of `FETCH_HEAD` (if any) and of the `shallow` file (if any).
    fn mutable_git_state(repo: &GitCommandProvider) -> (String, Option<String>, Option<String>) {
        let refs = GitCommandProvider::run_command(
            repo.new_command()
                .args(["for-each-ref", "--format=%(refname) %(objectname)"]),
        )
        .unwrap()
        .to_string_lossy()
        .into_owned();
        let git_dir = repo.path().join(".git");
        (
            refs,
            std::fs::read_to_string(git_dir.join("FETCH_HEAD")).ok(),
            std::fs::read_to_string(git_dir.join("shallow")).ok(),
        )
    }

    /// A local repository whose remote `origin` has `main` holding `base`
    /// then `tip`. The returned guards keep the temp directories alive.
    struct RemoteFixture {
        origin: GitCommandProvider,
        base: String,
        tip: String,
        url: String,
        _guards: (tempfile::TempDir, RemoteMap),
    }

    fn remote_with_base_and_tip() -> RemoteFixture {
        let (repo, repo_dir) = init_temp_repo(false);
        let remotes = create_remotes(&repo, &["origin"]);
        commit_file(&repo, "base");
        let base = repo.status().unwrap().rev;
        repo.create_branch("main", &base).unwrap();
        repo.checkout("main", false).unwrap();
        commit_file(&repo, "tip");
        let tip = repo.status().unwrap().rev;
        repo.push_ref("origin", "main", false).unwrap();
        RemoteFixture {
            url: get_remote_url(&remotes, "origin"),
            origin: repo,
            base,
            tip,
            _guards: (repo_dir, remotes),
        }
    }

    #[test]
    fn refuses_a_shallow_repository_and_leaves_it_shallow() {
        let RemoteFixture { base, tip, url, .. } = &remote_with_base_and_tip();
        let (shallow, _dir) = clone_remote(url, &["--depth", "1"]);
        let before = mutable_git_state(&shallow);
        assert!(before.2.is_some(), "fixture must be shallow");

        // Both a revision inside the truncated history and one outside it.
        for rev in [tip, base] {
            assert!(matches!(
                shallow.rev_is_on_remote_branch(rev, "origin", "refs/heads/main"),
                Err(GitCommandError::ShallowRepository)
            ));
        }
        assert_eq!(mutable_git_state(&shallow), before);
    }

    #[test]
    fn full_clone_is_verified_without_changing_git_state() {
        let RemoteFixture { base, tip, url, .. } = &remote_with_base_and_tip();
        let (clone, _dir) = clone_remote(url, &[]);
        let before = mutable_git_state(&clone);
        // A fresh clone has no FETCH_HEAD; a fetch would create one.
        assert_eq!(before.1, None);

        assert!(
            clone
                .rev_is_on_remote_branch(base, "origin", "refs/heads/main")
                .unwrap()
        );
        assert!(
            clone
                .rev_is_on_remote_branch(tip, "origin", "refs/heads/main")
                .unwrap()
        );
        assert_eq!(mutable_git_state(&clone), before);
    }

    #[test]
    fn refuses_an_advertised_tip_that_is_missing_locally() {
        let fixture = remote_with_base_and_tip();
        let (clone, _dir) = clone_remote(&fixture.url, &[]);
        let local = clone.status().unwrap().rev;

        // The remote advances after the clone, so its tip is not fetched here.
        commit_file(&fixture.origin, "newer");
        fixture.origin.push_ref("origin", "main", false).unwrap();
        let before = mutable_git_state(&clone);

        assert!(matches!(
            clone.rev_is_on_remote_branch(&local, "origin", "refs/heads/main"),
            Err(GitCommandError::RemoteTipNotFetched { .. })
        ));
        assert_eq!(mutable_git_state(&clone), before);
    }

    #[test]
    fn deleted_remote_branch_is_classified_without_changing_git_state() {
        let (repo, _repo_dir) = init_temp_repo(false);
        let _remotes = create_remotes(&repo, &["origin"]);
        commit_file(&repo, "base");
        let rev = repo.status().unwrap().rev;
        let before = mutable_git_state(&repo);
        assert!(matches!(
            repo.rev_is_on_remote_branch(&rev, "origin", "refs/heads/deleted"),
            Err(GitCommandError::MissingRemoteBranch { .. })
        ));
        assert_eq!(mutable_git_state(&repo), before);
    }

    #[test]
    fn is_access_denied() {
        let denied = GitCommandError::BadExit(
            128,
            String::new(),
            "ERROR: Repository not found. DENIED".to_string(),
        );
        assert!(denied.is_access_denied());

        let auth_failed = GitCommandError::BadExit(
            128,
            String::new(),
            "Authentication failed for 'https://github.com/foo/bar'".to_string(),
        );
        assert!(auth_failed.is_access_denied());

        let permission = GitCommandError::BadExit(
            128,
            String::new(),
            "Permission denied (publickey)".to_string(),
        );
        assert!(permission.is_access_denied());

        let other =
            GitCommandError::BadExit(1, String::new(), "fatal: not a git repository".to_string());
        assert!(!other.is_access_denied());
    }

    #[test]
    fn remote_named_with_a_slash_is_not_mis_split() {
        let (remote, _remote_tempdir) = init_temp_repo(true);
        let (git, _tempdir) = init_temp_repo(false);
        git.checkout("main", true).unwrap();
        commit_file(&git, "init.txt");
        git.add_remote("a/b", &repo_local_url(&remote)).unwrap();
        git.push_ref("a/b", "main", false).unwrap();
        GitCommandProvider::run_command(
            git.new_command()
                .args(["branch", "--set-upstream-to=a/b/main"]),
        )
        .unwrap();

        let info = git
            .get_current_branch_remote_info("refs/heads/main")
            .expect("upstream is configured");
        assert_eq!(info.name, "a/b");
        assert_eq!(info.reference, "refs/heads/main");
        assert_eq!(info.short_branch(), "main");
    }

    #[test]
    fn branch_name_with_slashes_reports_the_full_ref() {
        let (remote, _remote_tempdir) = init_temp_repo(true);
        let (git, _tempdir) = init_temp_repo(false);
        git.checkout("feature/foo", true).unwrap();
        commit_file(&git, "init.txt");
        git.add_remote("origin", &repo_local_url(&remote)).unwrap();
        git.push_ref("origin", "feature/foo", false).unwrap();
        GitCommandProvider::run_command(
            git.new_command()
                .args(["branch", "--set-upstream-to=origin/feature/foo"]),
        )
        .unwrap();

        let info = git
            .get_current_branch_remote_info("refs/heads/feature/foo")
            .expect("upstream is configured");
        assert_eq!(info.name, "origin");
        assert_eq!(info.reference, "refs/heads/feature/foo");
        assert_eq!(info.short_branch(), "feature/foo");
    }

    #[test]
    fn local_and_upstream_branch_names_may_differ() {
        let (remote, _remote_tempdir) = init_temp_repo(true);
        let (git, _tempdir) = init_temp_repo(false);
        git.checkout("local-name", true).unwrap();
        commit_file(&git, "init.txt");
        git.add_remote("origin", &repo_local_url(&remote)).unwrap();
        git.push_ref("origin", "local-name:remote-name", false)
            .unwrap();
        GitCommandProvider::run_command(
            git.new_command()
                .args(["branch", "--set-upstream-to=origin/remote-name"]),
        )
        .unwrap();

        let info = git
            .get_current_branch_remote_info("refs/heads/local-name")
            .expect("upstream is configured");
        assert_eq!(info.reference, "refs/heads/remote-name");
    }

    #[test]
    fn no_upstream_configured_errors() {
        let (git, _tempdir) = init_temp_repo(false);
        git.checkout("main", true).unwrap();
        commit_file(&git, "init.txt");

        let err = git
            .get_current_branch_remote_info("refs/heads/main")
            .expect_err("no upstream is configured");
        assert!(matches!(err, GitCommandGetOriginError::NoUpstream));
    }

    /// An absent ref can still match a deeper ref in `for-each-ref`'s prefix search.
    #[test]
    fn a_query_for_an_absent_ref_does_not_match_a_deeper_namesake() {
        let (remote, _remote_tempdir) = init_temp_repo(true);
        let (git, _tempdir) = init_temp_repo(false);
        git.checkout("main", true).unwrap();
        commit_file(&git, "init.txt");
        let status = git.status().unwrap();
        git.create_branch("release/1.0", &status.rev).unwrap();
        git.add_remote("origin", &repo_local_url(&remote)).unwrap();
        git.push_ref("origin", "release/1.0", false).unwrap();
        GitCommandProvider::run_command(git.new_command().args([
            "branch",
            "--set-upstream-to=origin/release/1.0",
            "release/1.0",
        ]))
        .unwrap();

        let err = git
            .get_current_branch_remote_info("refs/heads/release")
            .expect_err("refs/heads/release does not exist as its own ref");
        assert!(matches!(err, GitCommandGetOriginError::NoUpstream));
    }

    #[test]
    fn list_branches_handles_empty_commit_subject() {
        let (repo, _tempdir) = init_temp_repo(false);
        let file = repo.path.join("empty-msg");
        fs::write(&file, "content").unwrap();
        repo.add(&[&file]).unwrap();
        GitCommandProvider::run_command(repo.new_command().args([
            "commit",
            "--allow-empty-message",
            "-m",
            "",
        ]))
        .unwrap();

        let rev = repo.branch_hash("master").unwrap();
        assert_eq!(repo.list_branches().unwrap(), vec![BranchInfo {
            name: "master".to_string(),
            remote: None,
            rev,
            description: String::new(),
        }]);
    }

    #[test]
    fn list_branches_skips_detached_head_and_remote_symref() {
        let (remote, _remote_dir) = init_temp_repo(false);
        remote.checkout("main", true).unwrap();
        commit_file(&remote, "init");
        let main_rev = remote.branch_hash("main").unwrap();

        let clone_dir = tempfile::tempdir().unwrap();
        let mut repo = <GitCommandProvider as GitProvider>::clone(
            repo_local_url(&remote),
            clone_dir.path(),
            false,
        )
        .unwrap();
        repo.set_options(test_git_options());

        // Add a local branch with `/` and an empty subject, then detach HEAD.
        repo.checkout("feature/empty", true).unwrap();
        let file = repo.path.join("empty-msg");
        fs::write(&file, "content").unwrap();
        repo.add(&[&file]).unwrap();
        GitCommandProvider::run_command(repo.new_command().args([
            "commit",
            "--allow-empty-message",
            "-m",
            "",
        ]))
        .unwrap();
        let feature_rev = repo.branch_hash("feature/empty").unwrap();
        GitCommandProvider::run_command(repo.new_command().args(["checkout", "--detach", "HEAD"]))
            .unwrap();

        assert_eq!(repo.list_branches().unwrap(), vec![
            BranchInfo {
                name: "feature/empty".to_string(),
                remote: None,
                rev: feature_rev,
                description: String::new(),
            },
            BranchInfo {
                name: "main".to_string(),
                remote: None,
                rev: main_rev.clone(),
                description: "init".to_string(),
            },
            BranchInfo {
                name: "main".to_string(),
                remote: Some("origin".to_string()),
                rev: main_rev,
                description: "init".to_string(),
            },
        ]);
    }

    #[test]
    fn list_branches_empty_repo_returns_empty_vec() {
        let (repo, _tempdir) = init_temp_repo(false);
        assert_eq!(repo.list_branches().unwrap(), vec![]);
    }

    #[test]
    fn rev_count_returns_error_on_non_utf8_output() {
        let (mut repo, tempdir) = init_temp_repo(false);
        commit_file(&repo, "init");
        wrap_git_with_script(
            &mut repo,
            &tempdir,
            "for arg in \"$@\"; do\n\
             \tcase \"$arg\" in rev-list) printf '\\377\\376'; exit 0 ;; esac\n\
             done",
        );

        let err = repo.rev_count("HEAD").unwrap_err();
        assert!(matches!(
            err,
            GitCommandError::BadExit(1, ref out, _) if out == "\u{FFFD}\u{FFFD}"
        ));
    }

    #[test]
    fn rev_date_returns_error_on_non_utf8_output() {
        let (mut repo, tempdir) = init_temp_repo(false);
        commit_file(&repo, "init");
        wrap_git_with_script(
            &mut repo,
            &tempdir,
            "for arg in \"$@\"; do\n\
             \tcase \"$arg\" in show) printf '\\377\\376'; exit 0 ;; esac\n\
             done",
        );

        let err = repo.rev_date("HEAD").unwrap_err();
        assert!(matches!(
            err,
            GitCommandError::BadExit(1, ref out, _) if out == "\u{FFFD}\u{FFFD}"
        ));
    }

    #[test]
    fn remotes_returns_empty_vec_when_none_configured() {
        let (repo, _tempdir) = init_temp_repo(false);
        assert_eq!(repo.remotes().unwrap(), Vec::<String>::new());

        repo.add_remote("origin", "https://example.invalid/repo.git")
            .unwrap();
        assert_eq!(repo.remotes().unwrap(), vec!["origin".to_string()]);
    }

    #[test]
    fn remote_branches_containing_revision_returns_empty_vec_when_none_match() {
        let (remote, _remote_dir) = init_temp_repo(true);
        let (repo, _tempdir) = init_temp_repo(false);
        repo.checkout("main", true).unwrap();
        commit_file(&repo, "pushed");
        let pushed_rev = repo.status().unwrap().rev;
        repo.add_remote("origin", &repo_local_url(&remote)).unwrap();
        repo.push_ref("origin", "main", false).unwrap();
        repo.fetch().unwrap();

        assert_eq!(
            repo.remote_branches_containing_revision(&pushed_rev)
                .unwrap(),
            vec!["origin/main".to_string()]
        );

        commit_file(&repo, "unpushed");
        let unpushed_rev = repo.status().unwrap().rev;
        assert_eq!(
            repo.remote_branches_containing_revision(&unpushed_rev)
                .unwrap(),
            Vec::<String>::new()
        );
    }

    #[test]
    fn is_access_denied_matches_http_401_and_403_variants() {
        for stderr in [
            "fatal: could not read Username for 'http://127.0.0.1:8080': terminal prompts disabled",
            "fatal: unable to access 'http://127.0.0.1:8080/repo.git/': The requested URL returned error: 401",
            "fatal: unable to access 'http://127.0.0.1:8080/repo.git/': The requested URL returned error: 403",
            "remote: Permission to torvalds/linux.git denied to user.\nfatal: unable to access 'https://github.com/torvalds/linux/': The requested URL returned error: 403",
        ] {
            let err = GitCommandError::BadExit(128, String::new(), stderr.to_string());
            assert!(
                err.is_access_denied(),
                "expected access denied for: {stderr}"
            );
            assert!(matches!(
                GitRemoteCommandError::from(err),
                GitRemoteCommandError::AccessDenied
            ));
        }
    }

    #[test]
    fn remote_error_matches_ref_not_found_after_banner_lines() {
        for (stderr, expected) in [
            (
                "remote: Welcome to server\nfatal: couldn't find remote ref refs/heads/missing\nfatal: trailing",
                "refs/heads/missing",
            ),
            (
                "remote: Welcome to server\nwarning: Could not find remote branch missing to clone",
                "missing",
            ),
            (
                "Cloning into '/tmp/repo'...\nfatal: Remote branch missing not found in upstream origin",
                "missing",
            ),
        ] {
            let err = GitCommandError::BadExit(128, String::new(), stderr.to_string());
            match GitRemoteCommandError::from(err) {
                GitRemoteCommandError::RefNotFound(found) => assert_eq!(found, expected),
                other => panic!("expected RefNotFound({expected:?}), got {other:?}"),
            }
        }
    }

    #[test]
    fn local_http_401_and_403_return_access_denied_for_clone_fetch_and_push_ref() {
        let cases = [
            (
                "401 Unauthorized",
                "WWW-Authenticate: Basic realm=\"git\"\r\n",
                "",
            ),
            (
                "401 Unauthorized",
                "WWW-Authenticate: Basic realm=\"git\"\r\n",
                r#"!f(){ echo "username="; echo "password="; }; f"#,
            ),
            ("403 Forbidden", "", ""),
        ];

        for (status_line, extra_headers, helper) in cases {
            let server = MockHttpServer::start(status_line, extra_headers);
            let fake_home = tempfile::tempdir().unwrap();

            // `clone_branch_with`
            let clone_dir = tempfile::tempdir().unwrap();
            let mut clone_opts = test_git_options();
            configure_isolated_http_options(&mut clone_opts, fake_home.path(), helper);
            let clone_err = GitCommandProvider::clone_branch_with(
                clone_opts,
                &server.url,
                clone_dir.path(),
                "main",
                false,
            )
            .unwrap_err();
            assert!(
                matches!(clone_err, GitRemoteCommandError::AccessDenied),
                "clone {status_line} ({helper}) returned {clone_err:?}"
            );

            // `fetch` and `push_ref`
            let (mut repo, _repo_dir) = init_temp_repo(false);
            configure_isolated_http_options(repo.get_options_mut(), fake_home.path(), helper);
            repo.add_remote("origin", &server.url).unwrap();
            commit_file(&repo, "init");

            let fetch_err = repo.fetch().unwrap_err();
            assert!(
                matches!(fetch_err, GitRemoteCommandError::AccessDenied),
                "fetch {status_line} ({helper}) returned {fetch_err:?}"
            );

            let push_err = repo.push_ref("origin", "HEAD", false).unwrap_err();
            assert!(
                matches!(push_err, GitRemoteCommandError::AccessDenied),
                "push_ref {status_line} ({helper}) returned {push_err:?}"
            );
        }
    }
}
