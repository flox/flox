use std::path::{Path, PathBuf};

use flox_core::data::environment_ref::EnvironmentOwner;
use flox_core::floxhub::{Floxhub, FloxhubError};
use thiserror::Error;
use tracing::instrument;
use url::Url;

use super::environment::ManagedPointer;
use crate::flox::Flox;
use crate::models::environment::floxmeta_branch::remote_branch_name;
use crate::providers::git::{
    GitCommandBranchHashError,
    GitCommandError,
    GitCommandOpenError,
    GitCommandOptions,
    GitCommandProvider,
    GitProvider,
    GitRemoteCommandError,
};
use crate::providers::git_auth::{GitAuthError, GitCommandOptionsExt};
use crate::utils::{HEADER_DEVICE_UUID, HEADER_INVOCATION_SOURCE, INVOCATION_SOURCES};

pub const FLOXMETA_DIR_NAME: &str = "meta";
pub const BRANCH_NAME_PATH_SEPARATOR: &str = ".";
pub const FLOXHUB_TOKEN_ENV_VAR: &str = "FLOX_FLOXHUB_TOKEN";

#[derive(Debug, Clone)]
pub struct FloxMeta {
    pub(super) git: GitCommandProvider,
}

#[derive(Error, Debug)]
pub enum FloxMetaError {
    #[error("floxmeta for {0} not found")]
    NotFound(String),
    #[error("Could not open user environment directory {0}")]
    Open(GitCommandOpenError),

    #[error("Failed to check for branch: {0}")]
    CheckForBranch(GitCommandBranchHashError),
    #[error("Failed to fetch environment: {0}")]
    FetchBranch(GitRemoteCommandError),
    #[error("Failed to clone environment: {0}")]
    CloneBranch(GitRemoteCommandError),
    #[error("Failed to list branches: {0}")]
    ListBranch(GitCommandError),
    #[error("Failed to delete branch: {0}")]
    DeleteBranch(GitCommandError),

    #[error(transparent)]
    FloxhubError(FloxhubError),
    #[error(transparent)]
    GitAuth(GitAuthError),
}

impl FloxMeta {
    /// Clone the floxmeta repository for the given user to the given path
    ///
    /// If access to a remote repository requires authentication,
    /// the FloxHub token must be set in the flox instance.
    /// The caller is responsible for ensuring that the token is present and valid.
    ///
    /// Most of the time, you want to use [`FloxmetaV2::clone`] instead.
    /// This is useful for testing and isolated remote operations.
    pub fn clone_to(
        path: impl AsRef<Path>,
        flox: &Flox,
        pointer: &ManagedPointer,
    ) -> Result<Self, FloxMetaError> {
        let floxhub = Floxhub::new(
            pointer.floxhub_base_url.to_owned(),
            None,
            pointer.floxhub_git_url_override.clone(),
        )
        .map_err(FloxMetaError::FloxhubError)?;

        let git_url = floxhub.git_url();

        let git_options =
            floxmeta_git_options(flox, git_url, &pointer.owner).map_err(FloxMetaError::GitAuth)?;
        let branch = remote_branch_name(pointer);

        let git = GitCommandProvider::clone_branch_with(
            git_options,
            format!("{}/{}/floxmeta", git_url, pointer.owner),
            path,
            branch,
            true,
        )
        .map_err(FloxMetaError::CloneBranch)?;

        Ok(FloxMeta { git })
    }

    /// Clone the floxmeta repository for the given user to the default path
    ///
    /// If access to a remote repository requires authentication,
    /// the FloxHub token must be set in the flox instance.
    /// The caller is responsible for ensuring that the token is present and valid.
    ///
    /// Like [`FloxmetaV2::clone_to`], but uses the system path for floxmeta repositories in XDG_DATA_HOME
    #[instrument(skip(flox), fields(progress = format!("Retrieving environment metadata for {}/{}", pointer.owner, pointer.name)))]
    pub fn clone(flox: &Flox, pointer: &ManagedPointer) -> Result<Self, FloxMetaError> {
        Self::clone_to(floxmeta_dir(flox, &pointer.owner), flox, pointer)
    }

    /// Open a floxmeta repository at a given path
    /// and ensure a branch exists for a given environment.
    ///
    /// This is useful for testing and isolated remote operations.
    /// Branch name, token and host are however still derived from the environment pointer
    /// and metadata provided by the flox reference.
    /// Ideally, these could be passed as parameters.
    ///
    /// If access to a remote repository requires authentication,
    /// the FloxHub token must be set in the flox instance.
    /// The caller is responsible for ensuring that the token is present and valid.
    ///
    /// In most cases, you want to use [`FloxmetaV2::open`] instead which provides the flox defaults.
    pub fn open_at(
        user_floxmeta_dir: impl AsRef<Path>,
        flox: &Flox,
        pointer: &ManagedPointer,
    ) -> Result<Self, FloxMetaError> {
        let floxhub = Floxhub::new(
            pointer.floxhub_base_url.to_owned(),
            None,
            pointer.floxhub_git_url_override.clone(),
        )
        .map_err(FloxMetaError::FloxhubError)?;
        let git_options = floxmeta_git_options(flox, floxhub.git_url(), &pointer.owner)
            .map_err(FloxMetaError::GitAuth)?;

        let git = Self::open_git(user_floxmeta_dir, git_options, pointer)?;
        let branch: String = remote_branch_name(pointer);
        if !git
            .has_branch(&branch)
            .map_err(FloxMetaError::CheckForBranch)?
        {
            git.fetch_branch("dynamicorigin", &branch)
                .map_err(FloxMetaError::FetchBranch)?;
        }

        Ok(FloxMeta { git })
    }

    /// Open the git repository backing a user's floxmeta.
    ///
    /// This performs no remote interaction and does not guarantee that a
    /// branch exists for the environment identified by `pointer`.
    fn open_git(
        user_floxmeta_dir: impl AsRef<Path>,
        git_options: GitCommandOptions,
        pointer: &ManagedPointer,
    ) -> Result<GitCommandProvider, FloxMetaError> {
        if !user_floxmeta_dir.as_ref().exists() {
            Err(FloxMetaError::NotFound(pointer.owner.to_string()))?
        }

        GitCommandProvider::open_with(git_options, user_floxmeta_dir).map_err(FloxMetaError::Open)
    }

    /// Open a floxmeta repository for a given user
    ///
    /// Like [`FloxmetaV2::open_at`], but uses the system path for floxmeta repositories in XDG_DATA_HOME.
    #[instrument(skip(flox), fields(progress = format!("Updating environment metadata for {}/{}", pointer.owner, pointer.name)))]
    pub fn open(flox: &Flox, pointer: &ManagedPointer) -> Result<Self, FloxMetaError> {
        let user_floxmeta_dir = floxmeta_dir(flox, &pointer.owner);
        Self::open_at(user_floxmeta_dir, flox, pointer)
    }

    /// Open a floxmeta repository for a given user without contacting FloxHub.
    ///
    /// Unlike [`FloxMeta::open`], the environment's branch is not fetched
    /// when it is absent locally. Use this for operations that only need
    /// local state, such as pruning branches during garbage collection.
    pub fn open_local(flox: &Flox, pointer: &ManagedPointer) -> Result<Self, FloxMetaError> {
        let user_floxmeta_dir = floxmeta_dir(flox, &pointer.owner);
        // Pruning contacts no remote and has to work for an environment from
        // any FloxHub, so it does not use `floxmeta_git_options`, which is
        // specific to the environment's FloxHub.
        let git = Self::open_git(user_floxmeta_dir, floxmeta_local_git_options(), pointer)?;
        Ok(FloxMeta { git })
    }

    pub fn new_in(
        user_floxmeta_dir: impl AsRef<Path>,
        flox: &Flox,
        pointer: &ManagedPointer,
    ) -> Result<Self, FloxMetaError> {
        let floxhub = Floxhub::new(
            pointer.floxhub_base_url.to_owned(),
            None,
            pointer.floxhub_git_url_override.clone(),
        )
        .map_err(FloxMetaError::FloxhubError)?;

        let git_url = floxhub.git_url();

        let git_options =
            floxmeta_git_options(flox, git_url, &pointer.owner).map_err(FloxMetaError::GitAuth)?;

        let git = GitCommandProvider::init_with(git_options, user_floxmeta_dir, false).unwrap();
        git.rename_branch(&remote_branch_name(pointer)).unwrap();

        Ok(FloxMeta { git })
    }
}

/// Returns the git options for operating on a local floxmeta repository
/// without contacting FloxHub
///
/// * Disable global and system config
///   to avoid user config interfering with flox operations
/// * Set required user config (name and email)
/// * Keep generation checkouts from creating symlinks even if the remote
///   doesn't enforce FloxHub's file restrictions
fn floxmeta_local_git_options() -> GitCommandOptions {
    let mut options = GitCommandOptions::default();
    options.add_config_flag("core.symlinks", "false");

    // set the user config
    // todo: eventually use the user's name and email once integrated with FloxHub
    options.add_config_flag("user.name", "Flox User");
    options.add_config_flag("user.email", "floxuser@example.invalid");

    // unset the global and system config
    options.add_env_var("GIT_CONFIG_GLOBAL", "/dev/null");
    options.add_env_var("GIT_CONFIG_SYSTEM", "/dev/null");

    options
}

/// Returns the git options for interacting with floxmeta repositories
/// on the FloxHub whose git endpoint is `floxhub_git_url`
///
/// * Everything that [floxmeta_local_git_options] sets
/// * Configure a dynamic origin for the FloxHub repository
///   to allow cloning and fetching from different FloxHub hosts per user.
///   The FloxHub host is derived from the FloxHub url in the environment pointer.
/// * Set authentication with the credential of `flox`,
///   which fails for a `floxhub_git_url`
///   that [GitCommandOptionsExt::authenticate] refuses.
pub fn floxmeta_git_options(
    flox: &Flox,
    floxhub_git_url: &Url,
    floxhub_owner: &str,
) -> Result<GitCommandOptions, GitAuthError> {
    let mut options = floxmeta_local_git_options();

    // provides a "dynamic" remote "dynamicorigin".
    //
    // either the FloxHub url from the environment pointer
    // or the default FloxHub url if the current operation does not operate on a managed environment.
    //
    // Local floxmeta repositories may contain environments from different FloxHub hosts.
    // The dynamic origin allows to fetch from different FloxHub hosts per environment
    // and reduces the amount of state stored in the local floxmeta repository.
    options.add_config_flag(
        "remote.dynamicorigin.url",
        format!("{floxhub_git_url}/{floxhub_owner}/floxmeta"),
    );

    options.authenticate(flox, floxhub_git_url)?;

    if let Some(uuid) = flox.metrics_device_uuid.as_ref() {
        options.add_http_header(HEADER_DEVICE_UUID, &uuid.to_string());
    }

    if !INVOCATION_SOURCES.is_empty() {
        options.add_http_header(HEADER_INVOCATION_SOURCE, &INVOCATION_SOURCES.join(","));
    }

    Ok(options)
}

pub(super) fn floxmeta_dir(flox: &Flox, owner: &EnvironmentOwner) -> PathBuf {
    flox.data_dir
        .join(FLOXMETA_DIR_NAME)
        .join(owner.to_string())
}

#[cfg(test)]
mod header_tests {
    use httpmock::MockServer;
    use tempfile::TempDir;
    use url::Url;
    use uuid::Uuid;

    use super::*;
    use crate::flox::FLOX_VERSION;
    use crate::flox::test_helpers::flox_instance;

    /// A logged-out [Flox] configured for a FloxHub whose git endpoint is
    /// `git_url`.
    fn flox_configured_for(git_url: &Url, metrics_device_uuid: Option<Uuid>) -> (Flox, TempDir) {
        let (mut flox, tempdir) = flox_instance();
        flox.floxhub =
            Floxhub::new(flox.floxhub.base_url().clone(), None, Some(git_url.clone())).unwrap();
        flox.metrics_device_uuid = metrics_device_uuid;
        (flox, tempdir)
    }

    /// Issue a git clone against the mock server using the given options.
    /// The mock returns 403, so git stops after one request. We assert the
    /// clone fails to prove the mock was actually hit.
    fn clone_against_mock(server: &MockServer, owner: &str, options: GitCommandOptions) {
        let result = GitCommandProvider::clone_branch_with(
            options,
            format!("{}/{owner}/floxmeta", server.base_url()),
            tempfile::tempdir().unwrap().path(),
            "main",
            true,
        );
        assert!(
            matches!(result, Err(GitRemoteCommandError::AccessDenied)),
            "Expected clone to fail with access denied, got: {result:?}"
        );
    }

    #[test]
    fn git_request_includes_telemetry_headers() {
        let source = "test.mock-source";
        temp_env::with_var("FLOX_INVOCATION_SOURCE", Some(source), || {
            let server = MockServer::start();
            let uuid = Uuid::nil();

            let mock = server.mock(|when, then| {
                when.header(HEADER_DEVICE_UUID, uuid.to_string())
                    .header_includes(HEADER_INVOCATION_SOURCE, source)
                    .header("user-agent", format!("flox-cli/{}", &*FLOX_VERSION));
                then.status(403);
            });

            let owner = "testowner";
            let server_url = Url::parse(&server.base_url()).unwrap();
            let (flox, _tempdir) = flox_configured_for(&server_url, Some(uuid));
            let options = floxmeta_git_options(&flox, &server_url, owner).unwrap();
            clone_against_mock(&server, owner, options);
            mock.assert();
        });
    }

    #[test]
    fn git_request_includes_telemetry_headers_without_device_uuid() {
        let source = "test.mock-source";
        temp_env::with_var("FLOX_INVOCATION_SOURCE", Some(source), || {
            let server = MockServer::start();

            let mock = server.mock(|when, then| {
                when.header_missing(HEADER_DEVICE_UUID)
                    .header_includes(HEADER_INVOCATION_SOURCE, source)
                    .header("user-agent", format!("flox-cli/{}", &*FLOX_VERSION));
                then.status(403);
            });

            let owner = "testowner";
            let server_url = Url::parse(&server.base_url()).unwrap();
            let (flox, _tempdir) = flox_configured_for(&server_url, None);
            let options = floxmeta_git_options(&flox, &server_url, owner).unwrap();
            clone_against_mock(&server, owner, options);
            mock.assert();
        });
    }
}

#[cfg(test)]
#[cfg(feature = "impure-unit-tests")]
mod tests {
    use std::fs;

    use flox_core::floxhub::DEFAULT_FLOXHUB_URL;

    use super::*;
    use crate::flox::test_helpers::flox_instance;
    use crate::providers::git::GitProvider;

    /// Create an upstream floxmeta repository with an environment under a given base path
    fn create_fake_floxmeta(
        floxhub_base_path: &Path,
        _flox: &Flox,
        pointer: &ManagedPointer,
    ) -> GitCommandProvider {
        let floxmeta_path = floxhub_base_path.join(format!("{}/floxmeta", pointer.owner));
        fs::create_dir_all(&floxmeta_path).unwrap();
        let git = GitCommandProvider::init(floxmeta_path, false).unwrap();
        GitCommandProvider::run_command(git.new_command().args([
            "config",
            "--local",
            "user.name",
            "Test User",
        ]))
        .unwrap();
        GitCommandProvider::run_command(git.new_command().args([
            "config",
            "--local",
            "user.email",
            "test@example.com",
        ]))
        .unwrap();
        git.rename_branch(&remote_branch_name(pointer)).unwrap();
        fs::write(git.path().join("test.txt"), "test").unwrap();
        git.add(&[Path::new("test.txt")]).unwrap();
        git.commit("test").unwrap();
        git
    }

    /// Test whether a floxmeta repository can be successfully cloned
    /// from a given FloxHub host (here a git file:// url pointing to a fake floxmeta repo)
    /// and opened from an existing clone.
    #[test]
    fn clone_repo() {
        let (mut flox, tempdir) = flox_instance();
        let source_path = tempdir.path().join("source");

        flox.floxhub = Floxhub::new(
            DEFAULT_FLOXHUB_URL.clone(),
            None,
            Some(Url::from_directory_path(&source_path).unwrap()),
        )
        .unwrap();

        let pointer = ManagedPointer::new(
            "floxtest".parse().unwrap(),
            "test".parse().unwrap(),
            &flox.floxhub,
        );

        create_fake_floxmeta(&source_path, &flox, &pointer);

        FloxMeta::clone_to(tempdir.path().join("dest"), &flox, &pointer)
            .expect("Cloning a floxmeta repo should succeed");
        FloxMeta::open_at(tempdir.path().join("dest"), &flox, &pointer)
            .expect("Opening a floxmeta repo should succeed");
    }
}
