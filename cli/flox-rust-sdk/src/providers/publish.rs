use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus, Stdio};
use std::str::FromStr;

use chrono::{DateTime, Utc};
use flox_manifest::lockfile::Lockfile;
use flox_manifest::parsed::latest::BuildSandbox;
use floxhub_client::{
    BaseCatalogUrl,
    BaseCatalogUrlError,
    BuildCoordinate,
    BuildType,
    CatalogClientTrait,
    CatalogFlakeFetcher,
    CatalogStoreConfig,
    CatalogStoreConfigNixCopy,
    DeepOverridesItemItem,
    FloxhubClientError,
    LockedBaseCatalogUrl,
    NarInfos,
    PackageOutput,
    PackageOutputs,
    PackageSystem,
    PublishReceipt,
    PublishResponse,
    PublishWarning,
    RegisteredSource,
    SourceLineageChange,
    UserBuildPublish,
    UserDerivationInfo,
};
use git_url_parse::GitUrl;
use indexmap::IndexSet;
use indoc::{formatdoc, indoc};
use itertools::Itertools;
use nef_lock_catalog::{NixFlakeref, PackageClosure, deep_override_attr_paths_in};
use thiserror::Error;
use tracing::{debug, instrument};
use url::Url;

use super::build::{
    BuildResult,
    FloxBuildMk,
    ManifestBuilder,
    ManifestBuilderError,
    PackageTarget,
    PackageTargetError,
    PackageTargetKind,
    find_toplevel_group_nixpkgs,
    nix_expression_dir_in,
};
use super::buildenv::BuildEnvOutputs;
use super::git::{GitCommandError, GitCommandGetOriginError, GitCommandProvider, StatusInfo};
use super::nix_auth::{AuthError, AuthProvider, CatalogAuth, NixCopyAuth};
use crate::data::CanonicalPath;
use crate::flox::Flox;
use crate::models::environment::{
    CACHE_DIR_NAME,
    DOT_FLOX,
    Environment,
    EnvironmentError,
    open_path,
};
use crate::providers::git::GitProvider;
use crate::providers::nix::nix_base_command;
use crate::providers::nix_auth::catalog_auth_to_envs;
use crate::utils::CommandExt;

pub mod upload_credentials;

use self::upload_credentials::{SessionRenewal, UploadCredentials, UploadRenewal};

#[derive(Debug, Error)]
pub enum PublishError {
    #[error("The outputs from the build do not exist: {0}")]
    NonexistentOutputs(String),

    #[error("The environment is in an unsupported state for publishing: {0}")]
    UnsupportedEnvironmentState(String),

    #[error(transparent)]
    PackageTargetError(#[from] PackageTargetError),

    #[error(transparent)]
    ManifestBuildError(#[from] ManifestBuilderError),

    #[error(transparent)]
    CatalogError(FloxhubClientError),

    /// The catalog requires a non-empty base catalog url on publish.
    #[error("nixpkgs base url is empty")]
    EmptyBaseCatalogUrl,

    #[error("invalid nixpkgs base url")]
    InvalidNixpkgsBaseUrl(
        #[source]
        #[from]
        BaseCatalogUrlError,
    ),

    #[error("build of package(s) failed ({status})")]
    PackageBuildError { status: ExitStatus },

    #[error("Could not identify user from authentication info")]
    Unauthenticated,

    #[error("Failed to upload to cache: {0}")]
    CacheUploadError(String),

    #[error("Failed to get additional artifact metadata: {0}")]
    GetNarInfo(String),

    #[error("Failed to parse artifact metadata")]
    ParseNarInfo(#[source] serde_json::Error),

    #[error(transparent)]
    Environment(#[from] EnvironmentError),

    #[error("{0}")]
    Catchall(String),

    #[error(transparent)]
    Git(#[from] GitCommandError),

    #[error(transparent)]
    Auth(#[from] AuthError),

    #[error("Timed out waiting for publish completion")]
    PublishTimeout,

    /// The user declined to replace the package's registered source.
    #[error("Publish canceled. The registered source was not changed.")]
    LineageChangeDeclined,

    /// The registration a publish was bound to changed during the build.
    #[error(
        "The registered source changed while the package built. Run 'flox publish' again to review the new source."
    )]
    LineageChangedDuringBuild,

    /// A deep override attribute name failed the catalog's non-empty-name
    /// constraint. `deep_override_attr_paths_in` scans real directory and
    /// file names, which are never empty, so this should not occur in
    /// practice.
    #[error("deep override attribute name is empty: {0:?}")]
    InvalidDeepOverrideName(String),

    /// The `publish-credentials` helper could not get a fresh upload
    /// session from FloxHub while `nix copy` was running.
    #[error(
        "Failed to upload to cache: could not renew upload credentials: {reason}\n{nix_stderr}\nRun 'flox publish' again to start the upload over."
    )]
    RenewUploadCredentials { reason: String, nix_stderr: String },

    /// FloxHub rejected the login the `publish-credentials` helper renewed
    /// the upload session with. The helper cannot prompt for a new one.
    #[error(
        "Failed to upload to cache: FloxHub rejected the login while renewing upload credentials: {reason}\n{nix_stderr}\nRun 'flox auth login', then 'flox publish' again."
    )]
    RenewUploadLoginRejected { reason: String, nix_stderr: String },
}

/// Whether a publish may replace the package's registered source.
#[derive(Debug, Clone, PartialEq)]
pub enum LineageOverride {
    /// Refuse a change to the registered source.
    Refuse,
    /// Replace whichever source is registered.
    Unbound,
    /// Replace the registered source only while it is still this one.
    Expected(RegisteredSource),
}

impl LineageOverride {
    fn apply(&self, build_info: &mut UserBuildPublish) {
        (
            build_info.allow_lineage_change,
            build_info.expected_registered_source,
        ) = match self {
            LineageOverride::Refuse => (false, None),
            LineageOverride::Unbound => (true, None),
            LineageOverride::Expected(source) => (true, Some(source.clone())),
        };
    }
}

/// Publish outcome that lets the command show warnings before polling.
#[derive(Debug, Clone, PartialEq)]
pub struct PublishOutcome {
    /// `true` when the caller should wait for an external publisher to
    /// confirm completion (Publisher mode); `false` when the CLI has
    /// already populated the catalog directly and no wait is needed
    /// (NixCopy and MetadataOnly modes).
    pub needs_publisher_wait: bool,
    /// Non-fatal server diagnostics to display before completion polling.
    pub warnings: Vec<PublishWarning>,
    /// Identifies the build the server recorded, which may be one that was
    /// already published.
    pub build_coordinate: BuildCoordinate,
    /// Whether the build's source is its base catalog.
    pub source_is_base_catalog: bool,
}

/// The `Publish` trait describes the high level behavior of publishing a package to a catalog.
/// Authentication, upload, builds etc, are implementation details of the specific provider.
/// Modeling the behavior as a trait allows us to swap out the provider, e.g. a mock for testing.
#[allow(async_fn_in_trait)]
pub trait Publisher {
    async fn create_package_and_possibly_user_catalog(
        &self,
        client: &impl CatalogClientTrait,
        catalog_name: &str,
    ) -> Result<PackageCreatedGuard, PublishError>;
    /// Publish a built package.
    ///
    /// `closure` is this package's selected roots and transitive closure,
    /// projected from the project catalog lock at publish time; empty for
    /// builds that resolve no catalog inputs.
    ///
    /// `factory_run_token` is forwarded, uninterpreted, from the caller's
    /// process environment; this trait does not read the environment
    /// itself.
    ///
    /// `lineage_override` authorizes a source change, unconditionally or
    /// only while the registration is the one the user confirmed. With
    /// [`LineageOverride::Refuse`], `confirm_lineage_change` is called only
    /// after a lineage refusal, before
    /// retrying the metadata submission once. Returning `Ok(false)` preserves the
    /// refusal when confirmation is unavailable. Returning
    /// `Err(PublishError::LineageChangeDeclined)` signals an explicit decline
    /// or cancellation.
    #[allow(clippy::too_many_arguments)]
    async fn publish(
        &self,
        client: &impl CatalogClientTrait,
        catalog_name: &str,
        package_created: PackageCreatedGuard,
        build_metadata: &CheckedBuildMetadata,
        closure: &PackageClosure,
        key_file: Option<PathBuf>,
        metadata_only: bool,
        factory_run_token: Option<&str>,
        lineage_override: LineageOverride,
        confirm_lineage_change: impl AsyncFnOnce(&SourceLineageChange) -> Result<bool, PublishError>,
    ) -> Result<PublishOutcome, PublishError>;
    async fn wait_for_publish_completion(
        &self,
        client: &impl CatalogClientTrait,
        build_metadata: &CheckedBuildMetadata,
        poll_interval_millis: u64,
        timeout_millis: u64,
    ) -> Result<(), PublishError>;
}

/// Retry only the metadata submission: artifacts have already been uploaded.
async fn publish_build_with_confirmation(
    client: &impl CatalogClientTrait,
    catalog_name: &str,
    package_name: &str,
    mut build_info: UserBuildPublish,
    lineage_override: LineageOverride,
    confirm: impl AsyncFnOnce(&SourceLineageChange) -> Result<bool, PublishError>,
) -> Result<PublishReceipt, PublishError> {
    lineage_override.apply(&mut build_info);
    tracing::debug!(?build_info, "Publishing build in catalog...");
    let result = client
        .publish_build(catalog_name, package_name, &build_info)
        .await;
    if let Err(FloxhubClientError::SourceLineageChange(_)) = &result
        && lineage_override != LineageOverride::Refuse
    {
        return Err(PublishError::LineageChangedDuringBuild);
    }
    if let Err(FloxhubClientError::SourceLineageChange(change)) = &result
        && lineage_override == LineageOverride::Refuse
        && confirm(change).await?
    {
        LineageOverride::Unbound.apply(&mut build_info);
        tracing::debug!("Retrying build publish with confirmed lineage change...");
        return client
            .publish_build(catalog_name, package_name, &build_info)
            .await
            .map_err(PublishError::CatalogError);
    }
    result.map_err(PublishError::CatalogError)
}

/// Simple struct to hold the information of a locked URL.
///
/// Built only by `gather_build_repo_meta`, so `url` has already been through
/// `parse_publishable_remote_url`.
#[allow(clippy::manual_non_exhaustive)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteBuildRepoMetadata {
    pub url: Url,
    pub ref_: String,
    pub rev: String,
    pub rev_count: u64,
    pub rev_date: DateTime<Utc>,
    _private: (),
}

/// Ensures that the required metadata for publishing is consistent from the environment
#[allow(clippy::manual_non_exhaustive)]
#[derive(Debug, Clone, PartialEq)]
pub struct CheckedEnvironmentMetadata {
    pub lockfile: Lockfile,
    /// The local path of the root of the repo containing the environment.
    pub repo_root_path: PathBuf,

    /// The path to the parent of .flox for the build environment relative to the `repo_root_path`.
    pub rel_project_path: PathBuf,

    /// The path to the directory containing expression builds in
    /// `pkgs/` and locked catalogs in `nix-builds.lock`, typically `.../.flox`.
    ///  Paths are relative to the `repo_root_path`.
    pub rel_expression_build_base_dir: PathBuf,

    /// Metadata about the remote source of the repository.
    /// Used to fill in lock information on publish to allow reproduction,
    /// and accessing recipes through NEF.
    pub build_repo_meta: RemoteBuildRepoMetadata,

    /// A locked Nixpkgs reference for the `toplevel` package group, which
    /// may be absent when the user has no packages installed.
    pub toplevel_catalog_ref: Option<BaseCatalogUrl>,

    // This field isn't "pub", so no one outside this module can construct this struct. That helps
    // ensure that we can only make this struct as a result of doing the "right thing."
    _private: (),
}

/// Ensures that the required metadata for publishing is consistent from the build process
#[allow(clippy::manual_non_exhaustive)]
#[derive(Debug, Clone, PartialEq)]
pub struct CheckedBuildMetadata {
    // Define metadata coming from the build, e.g. outpaths
    pub name: String,
    pub pname: String,
    pub outputs: PackageOutputs,
    pub outputs_to_install: Option<Vec<String>>,
    pub drv_path: String,
    pub system: PackageSystem,

    pub description: Option<String>,
    pub license: Option<String>,
    pub broken: Option<bool>,
    pub insecure: Option<bool>,
    pub unfree: Option<bool>,

    pub version: Option<String>,

    // This field isn't "pub", so no one outside this module can construct this struct. That helps
    // ensure that we can only make this struct as a result of doing the "right thing."
    _private: (),
}

#[allow(clippy::manual_non_exhaustive)]
#[derive(Debug, Clone, PartialEq)]
pub struct PackageMetadata {
    pub base_catalog_ref: BaseCatalogUrl,

    // These are collected from the environment manifest
    pub package: PackageTarget,

    // This field isn't "pub", so no one outside this module can construct this struct. That helps
    // ensure that we can only make this struct as a result of doing the "right thing."
    _private: (),
}

/// Ensures that a package has been created (or rather registered) before
/// attempting to publish the build.
#[derive(Debug)]
pub struct PackageCreatedGuard {
    // This field isn't "pub", so no one outside this module can construct this struct. That helps
    // ensure that we can only make this struct as a result of doing the "right thing."
    _private: (),
}

/// Configuration for uploading to or downloading from a catalog store.
#[allow(clippy::large_enum_variant)] // TODO: Remove after implementing `Publisher`.
#[derive(Debug, Clone, PartialEq)]
pub enum ClientSideCatalogStoreConfig {
    /// A `nix copy`-compatible Catalog Store (typically an S3 bucket).
    NixCopy {
        /// Where signed artifacts are uploaded to.
        ingress_uri: Url,
        /// Where artifacts are downloaded from.
        egress_uri: Url,
        /// The path to the key used to sign artifacts before uploading them.
        signing_private_key_path: PathBuf,
        /// Authentication file used when interacting with the store.
        auth_netrc_path: PathBuf,
    },
    /// A Catalog Store which only accepts metadata uploads.
    MetadataOnly,
    /// A Catalog with no Catalog Store configured.
    Null,
    /// A Catalog Store that doesn't require a signing key from the user doing
    /// the upload.
    Publisher {
        /// Where signed artifacts are uploaded to.
        ingress_uri: Url,
        /// The path to the key used to sign artifacts before uploading them.  Optional here.
        signing_private_key_path: Option<PathBuf>,
        /// Authentication provided by the catalog
        ingress_auth: Option<CatalogAuth>,
    },
}

/// 64 MiB parts: a 20 GB NAR is ~300 parts rather than ~4,000 at the
/// 5 MiB minimum.
const MULTIPART_CHUNK_SIZE: u64 = 64 * 1024 * 1024;

impl ClientSideCatalogStoreConfig {
    /// Returns the URL to which a client would upload new artifacts.
    pub fn upload_url(&self) -> Option<Url> {
        match self {
            ClientSideCatalogStoreConfig::NixCopy { ingress_uri, .. } => Some(ingress_uri.clone()),
            ClientSideCatalogStoreConfig::MetadataOnly => None,
            ClientSideCatalogStoreConfig::Null => None,
            ClientSideCatalogStoreConfig::Publisher { ingress_uri, .. } => {
                Some(ingress_uri.clone())
            },
        }
    }

    /// Returns the URL from which a client would download artifacts.
    pub fn download_url(&self) -> Option<Url> {
        match self {
            ClientSideCatalogStoreConfig::NixCopy { egress_uri, .. } => Some(egress_uri.clone()),
            ClientSideCatalogStoreConfig::MetadataOnly => None,
            ClientSideCatalogStoreConfig::Null => None,
            ClientSideCatalogStoreConfig::Publisher { .. } => None,
        }
    }

    /// Returns the path of the local signing key if one is configured.
    pub fn local_signing_key_path(&self) -> Option<PathBuf> {
        if let ClientSideCatalogStoreConfig::NixCopy {
            signing_private_key_path,
            ..
        } = self
        {
            Some(signing_private_key_path.clone())
        } else if let ClientSideCatalogStoreConfig::Publisher {
            signing_private_key_path,
            ..
        } = self
        {
            signing_private_key_path.clone()
        } else {
            None
        }
    }

    /// Depending on whether the catalog store is configured to accept uploaded artifacts,
    /// upload the build outputs and their NAR infos or skip the upload entirely.
    ///
    /// Returns the narinfos and the URL string identifying where the narinfos
    /// were collected from, or `None` when no narinfos are available.
    ///
    /// With `renewal`, upload credentials provided by the catalog are renewed
    /// while the upload runs; see [upload_credentials].
    pub fn maybe_upload_artifacts(
        &self,
        build_outputs: &[PackageOutput],
        renewal: Option<&SessionRenewal>,
    ) -> Result<Option<(NarInfos, String)>, PublishError> {
        if build_outputs.is_empty() {
            debug!(reason = "no build outputs", "skipping artifact upload");
            return Ok(None);
        }

        match self {
            ClientSideCatalogStoreConfig::NixCopy {
                ingress_uri,
                egress_uri,
                signing_private_key_path,
                auth_netrc_path,
            } => {
                debug!(
                    reason = "nix-copy catalog store",
                    ?ingress_uri,
                    "uploading artifacts to cache"
                );
                Self::upload_build_outputs(
                    ingress_uri,
                    Some(signing_private_key_path.as_path()),
                    &Some(NixCopyAuth::Netrc(auth_netrc_path.clone())),
                    None,
                    build_outputs,
                )?;
                let nar_infos = Self::get_build_output_nar_infos(
                    Some(egress_uri.as_str()),
                    Some(auth_netrc_path.as_path()),
                    build_outputs,
                )?;
                Ok(Some((nar_infos, egress_uri.to_string())))
            },
            ClientSideCatalogStoreConfig::MetadataOnly => {
                debug!(
                    reason = "metadata-only catalog store",
                    "collecting narinfo from local store (no artifact upload)"
                );
                // MetadataOnly populates the catalog directly from the local
                // daemon store. If narinfo collection fails, the publish would
                // silently submit without NAR info, leaving the catalog entry
                // incomplete. Propagate the error so the user sees a clear
                // failure instead of a silent no-op.
                // Pass None so nix honors NIX_REMOTE / its own store config
                // rather than being forced to use a local daemon socket that
                // may not exist (e.g. environments using a remote SSH-NG store).
                let nar_infos = Self::get_build_output_nar_infos(None, None, build_outputs)?;
                Ok(Some((nar_infos, "daemon://".to_string())))
            },
            ClientSideCatalogStoreConfig::Null => {
                debug!(reason = "null catalog store", "skipping artifact upload");
                Ok(None)
            },
            ClientSideCatalogStoreConfig::Publisher {
                ingress_uri,
                signing_private_key_path,
                ingress_auth,
            } => {
                debug!(
                    reason = "publisher catalog store",
                    ?ingress_uri,
                    "uploading artifacts to cache"
                );
                let upload_credentials = match (ingress_auth, renewal) {
                    (Some(auth), Some(renewal)) => Some(UploadCredentials::prepare(auth, renewal)?),
                    _ => None,
                };
                Self::upload_build_outputs(
                    ingress_uri,
                    signing_private_key_path.as_deref(),
                    &ingress_auth.to_owned().map(NixCopyAuth::CatalogProvided),
                    upload_credentials.as_ref(),
                    build_outputs,
                )?;
                // No narinfos for publisher type
                Ok(None)
            },
        }
    }

    /// Uploads the store paths corresponding to each build output. Note that
    /// NAR info is uploaded in a different method.
    fn upload_build_outputs(
        destination_url: &Url,
        signing_key_path: Option<&Path>,
        nix_copy_auth: &Option<NixCopyAuth>,
        upload_credentials: Option<&UploadCredentials>,
        build_outputs: &[PackageOutput],
    ) -> Result<(), PublishError> {
        for output in build_outputs.iter() {
            debug!(
                ?output,
                %destination_url,
                "Uploading output...",
            );
            Self::upload_store_path(
                destination_url,
                signing_key_path,
                nix_copy_auth,
                upload_credentials,
                &output.store_path,
            )?;
        }
        Ok(())
    }

    /// The store URL `nix copy` uploads a store path to.
    fn nix_copy_url(
        destination_url: &Url,
        signing_key_path: Option<&Path>,
        upload_credentials: Option<&UploadCredentials>,
    ) -> Url {
        let mut url_with_query = destination_url.clone();
        let mut query = url_with_query.query_pairs_mut();
        if let Some(key_path) = signing_key_path {
            // If the signing key is None, we don't want to add it to the URL.
            query.append_pair("secret-key", key_path.to_string_lossy().as_ref());
        }
        query.append_pair("compression", "zstd");
        query.append_pair("write-nar-listing", "true");
        if destination_url.scheme() == "s3" {
            // https://nix.dev/manual/nix/2.24/command-ref/new-cli/nix3-help-stores#store-s3-binary-cache-store-ls-compression
            query.append_pair("ls-compression", "zstd");
            // S3 refuses a single PUT over 5 GB, and each NAR is one object.
            // Nix 2.33+ uploads S3 objects through curl and can combine
            // multipart with the `.ls` compression above.
            // https://nix.dev/manual/nix/2.36/store/types/s3-binary-cache-store
            query.append_pair("multipart-upload", "true");
            query.append_pair("multipart-chunk-size", &MULTIPART_CHUNK_SIZE.to_string());
        }
        if let Some(credentials) = upload_credentials {
            query.append_pair("profile", credentials.profile());
        }
        drop(query);
        url_with_query
    }

    /// Upload a single store path to a Catalog Store.
    #[instrument(skip_all, fields(
        progress = format!("Uploading '{store_path}'"),
        print_when_non_interactive = true))]
    fn upload_store_path(
        destination_url: &Url,
        signing_key_path: Option<&Path>,
        nix_copy_auth: &Option<NixCopyAuth>,
        upload_credentials: Option<&UploadCredentials>,
        store_path: &str,
    ) -> Result<(), PublishError> {
        let url_with_query =
            Self::nix_copy_url(destination_url, signing_key_path, upload_credentials);

        let mut copy_command = nix_base_command();
        match nix_copy_auth {
            Some(NixCopyAuth::Netrc(path)) => {
                copy_command.arg("--netrc-file").arg(path);
            },
            Some(NixCopyAuth::CatalogProvided(_)) if let Some(credentials) = upload_credentials => {
                credentials.apply(&mut copy_command);
            },
            Some(NixCopyAuth::CatalogProvided(auth)) => {
                copy_command.envs(catalog_auth_to_envs(auth)?);
            },
            // A publisher might not provide auth for a public store
            _ => {},
        }
        copy_command
            .arg("copy")
            .arg("--to")
            .arg(url_with_query.to_string())
            .arg(store_path);

        debug!(
            %store_path,
            %url_with_query,
            cmd = %copy_command.display(),
            "Uploading store path to cache"
        );

        let output = copy_command
            .output()
            .map_err(|e| PublishError::CacheUploadError(e.to_string()))?;
        if output.status.success() {
            return Ok(());
        }
        let stderr = String::from_utf8_lossy(&output.stderr);
        // A failed renewal surfaces in Nix only as an S3 403.
        if let Some(failure) = upload_credentials.and_then(UploadCredentials::renewal_failure) {
            return Err(failure.into_publish_error(&stderr));
        }
        Err(PublishError::CacheUploadError(stderr.to_string()))
    }

    /// Constructs a `nix path-info` command that will get the NAR info for a
    /// store path from the specified store, including the optional information
    /// about the closure size of the store path.
    ///
    /// Uses `--recursive` to collect narinfo for the full closure (the store
    /// path and all its transitive dependencies), matching the behavior of
    /// the catalog-publisher.
    fn nar_info_cmd(
        store_url: Option<&str>,
        store_path: &str,
        auth_netrc_path: Option<&Path>,
    ) -> Command {
        let mut cmd = nix_base_command();
        cmd.stdout(Stdio::piped());
        cmd.stderr(Stdio::piped());
        if let Some(netrc) = auth_netrc_path {
            cmd.arg("--netrc-file").arg(netrc);
        }
        cmd.args([
            "path-info",
            "--recursive",
            "--closure-size",
            "--json",
            "--json-format",
            "1",
        ]);
        // Only pass --store when an explicit store URL is provided. Omitting it
        // lets nix honor NIX_REMOTE (or its own config), which is required for
        // environments that use a remote store rather than a local daemon.
        if let Some(url) = store_url {
            cmd.args(["--store", url]);
        }
        cmd.arg(store_path);
        cmd
    }

    /// Gets the NAR info for **the closure** of a store path from the given store.
    #[instrument(skip_all, fields(progress = format!("Collecting extra build metadata for '{store_path}'")))]
    fn get_nar_info(
        source_url: Option<&str>,
        store_path: &str,
        auth_netrc_path: Option<&Path>,
    ) -> Result<NarInfos, PublishError> {
        let mut cmd = Self::nar_info_cmd(source_url, store_path, auth_netrc_path);
        debug!(cmd = %cmd.display(), "running nix path-info command");
        let output = cmd.output().map_err(|e| {
            PublishError::Catchall(format!("failed to execute NAR info command: {e}"))
        })?;
        if !output.status.success() {
            return Err(PublishError::GetNarInfo(
                String::from_utf8_lossy(&output.stderr).to_string(),
            ));
        }
        let narinfos = serde_json::from_slice::<NarInfos>(&output.stdout)
            .map_err(PublishError::ParseNarInfo)?;
        // `nix path-info --json` reports a path it cannot describe as null and
        // exits zero, so a null value means the store lacks that path. Report
        // the lowest one, since HashMap iteration order varies between runs.
        if let Some(missing) = narinfos
            .iter()
            .filter(|(_, info)| info.is_none())
            .map(|(path, _)| path)
            .min()
        {
            return Err(PublishError::GetNarInfo(formatdoc! {
                "NAR info missing for store path '{missing}' in the closure of '{store_path}'."
            }));
        }
        if !narinfos.contains_key(store_path) {
            return Err(PublishError::GetNarInfo(formatdoc! {
                "NAR info for store path '{store_path}' not found in response: {narinfos:?}"
            }));
        }
        Ok(narinfos)
    }

    /// Retrieves and merges the [NarInfos] closures of the provided
    /// build outputs from the given store.
    fn get_build_output_nar_infos(
        source_url: Option<&str>,
        auth_netrc_path: Option<&Path>,
        build_outputs: &[PackageOutput],
    ) -> Result<NarInfos, PublishError> {
        let mut nar_infos = HashMap::new();
        for output in build_outputs.iter() {
            debug!(
                output = output.name,
                store_path = output.store_path,
                store = source_url.unwrap_or("local"),
                "querying NAR info for build output"
            );
            let output_nar_infos =
                Self::get_nar_info(source_url, &output.store_path, auth_netrc_path)?;
            nar_infos.extend(output_nar_infos.0);
        }
        Ok(nar_infos.into())
    }
}

/// The `PublishProvider` is a concrete implementation of the `Publish` trait.
/// It is responsible for the actual implementation of the `Publish` trait,
/// i.e. the actual publishing of a package to a catalog.
///
/// The `PublishProvider` is a generic struct, parameterized by a `Builder` type,
/// to build packages before publishing.
pub struct PublishProvider<A> {
    pub env_metadata: CheckedEnvironmentMetadata,
    pub package_metadata: PackageMetadata,
    auth: A,
    upload_renewal: Option<UploadRenewal>,
}

impl<A> PublishProvider<A> {
    pub fn new(
        env_metadata: CheckedEnvironmentMetadata,
        package_metadata: PackageMetadata,
        auth: A,
    ) -> Self {
        Self {
            env_metadata,
            package_metadata,
            auth,
            upload_renewal: None,
        }
    }

    /// Renew upload credentials provided by the catalog while uploading.
    pub fn with_upload_renewal(mut self, upload_renewal: UploadRenewal) -> Self {
        self.upload_renewal = Some(upload_renewal);
        self
    }
}

/// (default) implementation of the `Publish` trait, i.e. the publish interface to publish.
impl<A> Publisher for PublishProvider<A>
where
    A: AuthProvider,
{
    /// Ensure that a package is created and, by proxy, that the user has
    /// permission to publish it.
    async fn create_package_and_possibly_user_catalog(
        &self,
        client: &impl CatalogClientTrait,
        catalog_name: &str,
    ) -> Result<PackageCreatedGuard, PublishError> {
        // Step 1 hit /packages
        // The create package service call will create the user's own catalog
        // if not already created, and then create (or return) the package noted
        // returning either a 200 or 201.  Either is ok here, as long as it's not an error.
        // "Creating a package" is just registering a "attr_path" with the catalog, nothing more.
        tracing::debug!("Creating package in catalog...");
        client
            .create_package(
                &catalog_name,
                self.package_metadata.package.name().as_ref(),
                self.env_metadata.build_repo_meta.url.as_str(),
            )
            .await
            .map_err(PublishError::CatalogError)?;

        Ok(PackageCreatedGuard { _private: () })
    }

    /// Publish a built package.
    ///
    /// [PackageCreatedGuard] must be obtained from [Self::create_package].
    #[allow(clippy::too_many_arguments)]
    async fn publish(
        &self,
        client: &impl CatalogClientTrait,
        catalog_name: &str,
        _package_created: PackageCreatedGuard,
        build_metadata: &CheckedBuildMetadata,
        closure: &PackageClosure,
        key_file: Option<PathBuf>,
        metadata_only: bool,
        factory_run_token: Option<&str>,
        lineage_override: LineageOverride,
        confirm_lineage_change: impl AsyncFnOnce(&SourceLineageChange) -> Result<bool, PublishError>,
    ) -> Result<PublishOutcome, PublishError> {
        // Step 2 hit /publish
        // Catalogs are configured with their "store".
        // We must request upload information for _this_ catalog to know where
        // to upload store paths.
        // For now calling publish just gets information about cache,
        // but in the future this will also provide access tokens and other info
        // needed.
        tracing::debug!("Beginning publish of package...");
        let locked_base_catalog_url =
            LockedBaseCatalogUrl::try_from(self.package_metadata.base_catalog_ref.to_string())
                .map_err(|_| PublishError::EmptyBaseCatalogUrl)?;

        let publish_response = client
            .publish_info(catalog_name, self.package_metadata.package.name().as_ref())
            .await
            .map_err(PublishError::CatalogError)?;
        let session_renewal = self.upload_renewal.clone().map(|renewal| SessionRenewal {
            renewal,
            catalog: catalog_name.to_string(),
            package: self.package_metadata.package.name().to_string(),
            issued_at: Utc::now(),
        });

        let catalog_store_config = get_client_side_catalog_store_config(
            metadata_only,
            key_file,
            &self.auth,
            publish_response,
        )?;
        // Only the Publisher mode requires the caller to poll for confirmation.
        // NixCopy and MetadataOnly populate the catalog directly, so no wait needed.
        let needs_publisher_wait = matches!(
            catalog_store_config,
            ClientSideCatalogStoreConfig::Publisher { .. }
        );
        let upload_result = catalog_store_config
            .maybe_upload_artifacts(&build_metadata.outputs, session_renewal.as_ref())?;
        let (narinfos, narinfos_source_url) = match upload_result {
            Some((nar_infos, source_url)) => (Some(nar_infos), Some(source_url)),
            None => (None, None),
        };

        let build_info = UserBuildPublish {
            derivation: UserDerivationInfo {
                description: build_metadata.description.clone(),
                drv_path: build_metadata.drv_path.clone(),
                license: build_metadata.license.clone(),
                // TODO: populate licenses
                licenses: None,
                name: build_metadata.name.clone(),
                outputs: build_metadata.outputs.clone(),
                outputs_to_install: build_metadata.outputs_to_install.clone(),
                pname: Some(build_metadata.pname.clone()),
                system: build_metadata.system,
                broken: build_metadata.broken,
                unfree: build_metadata.unfree,
                version: build_metadata.version.clone(),
            },
            locked_base_catalog_url,
            // Send empty roots too: the server uses their presence to select v2.
            locked_inputs: Some(closure.locked_inputs.clone().into_iter().collect()),
            direct_inputs: Some(closure.direct_inputs.clone()),
            url: self.env_metadata.build_repo_meta.url.to_string(),
            rev: self.env_metadata.build_repo_meta.rev.clone(),
            rev_count: self.env_metadata.build_repo_meta.rev_count as i64,
            rev_date: self.env_metadata.build_repo_meta.rev_date,
            ref_: Some(self.env_metadata.build_repo_meta.ref_.clone()),
            cache_uri: catalog_store_config.upload_url().map(|url| url.to_string()),
            narinfos,
            narinfos_source_url,
            // This is the version of the narinfo being submitted.  Until we
            // define changes, we'll use the service defaults.
            narinfos_source_version: None,
            build_type: match self.package_metadata.package.kind() {
                PackageTargetKind::ExpressionBuild(_) => BuildType::Nef,
                PackageTargetKind::ManifestBuild { .. } => BuildType::Manifest,
            }
            .into(),
            dot_flox_dir: self
                .env_metadata
                .rel_expression_build_base_dir
                .to_string_lossy()
                .into_owned(),
            allow_lineage_change: false,
            expected_registered_source: None,
            factory_run_token: factory_run_token.map(str::to_string),
            // Always sent, mirroring `locked_inputs` above: an empty list
            // states that the repository declares no overrides, rather
            // than leaving the field unstated for the server to guess at.
            deep_overrides: Some(deep_overrides_for_wire(deep_override_attr_paths_in(
                nix_expression_dir_in(
                    self.env_metadata
                        .repo_root_path
                        .join(&self.env_metadata.rel_expression_build_base_dir),
                ),
            ))?),
        };

        tracing::debug!(
            build_info = ?build_info,
            "Publishing build in catalog...",
        );
        let receipt = publish_build_with_confirmation(
            client,
            catalog_name,
            self.package_metadata.package.name().as_ref(),
            build_info,
            lineage_override,
            confirm_lineage_change,
        )
        .await?;

        Ok(PublishOutcome {
            needs_publisher_wait,
            warnings: receipt.warnings,
            build_coordinate: receipt.build_coordinate,
            source_is_base_catalog: receipt.source_is_base_catalog,
        })
    }

    /// Waits until the narinfos for all store paths are present in the catalog,
    /// or errors on timeout.
    async fn wait_for_publish_completion(
        &self,
        client: &impl CatalogClientTrait,
        build_metadata: &CheckedBuildMetadata,
        poll_interval_millis: u64,
        timeout_millis: u64,
    ) -> Result<(), PublishError> {
        let store_paths = build_metadata
            .outputs
            .0
            .iter()
            .map(|output| output.store_path.clone())
            .collect::<Vec<_>>();
        let loop_poll_and_wait = async {
            let start = tokio::time::Instant::now();
            let wait_duration = tokio::time::Duration::from_millis(poll_interval_millis);
            loop {
                let now = tokio::time::Instant::now();
                let elapsed = now.duration_since(start);
                debug!(
                    elapsed_millis = elapsed.as_millis(),
                    "polling publish completion"
                );
                if client
                    .is_publish_complete(&store_paths)
                    .await
                    .map_err(PublishError::CatalogError)?
                {
                    break;
                }
                debug!("not complete, sleeping");
                tokio::time::sleep(wait_duration).await;
            }
            let now = tokio::time::Instant::now();
            let elapsed = now.duration_since(start);
            debug!(elapsed_millis = elapsed.as_millis(), "publish complete");
            Ok::<_, PublishError>(())
        };
        let timeout = tokio::time::Duration::from_millis(timeout_millis);
        tokio::time::timeout(timeout, loop_poll_and_wait)
            .await
            .map_err(|_| PublishError::PublishTimeout)??;
        Ok(())
    }
}

/// Get the complete configuration for client-side interactions with the provided
/// Catalog Store.
fn get_client_side_catalog_store_config(
    metadata_only: bool,
    key_file: Option<PathBuf>,
    auth: &dyn AuthProvider,
    publish_response: PublishResponse,
) -> Result<ClientSideCatalogStoreConfig, PublishError> {
    if metadata_only {
        return Ok(ClientSideCatalogStoreConfig::MetadataOnly);
    }
    let config = match publish_response.catalog_store_config {
        CatalogStoreConfig::Null => ClientSideCatalogStoreConfig::Null,
        CatalogStoreConfig::MetaOnly => ClientSideCatalogStoreConfig::MetadataOnly,
        CatalogStoreConfig::NixCopy(nix_copy_config) => {
            let CatalogStoreConfigNixCopy {
                ingress_uri,
                egress_uri,
                ..
            } = nix_copy_config;
            if let Some(path) = key_file {
                let netrc = auth.create_netrc().map_err(PublishError::Auth)?;
                ClientSideCatalogStoreConfig::NixCopy {
                    ingress_uri: Url::parse(&ingress_uri).map_err(|e| {
                        PublishError::Catchall(format!("failed to parse ingress URI: {e}"))
                    })?,
                    egress_uri: Url::parse(&egress_uri).map_err(|e| {
                        PublishError::Catchall(format!("failed to parse egress URI: {e}"))
                    })?,
                    signing_private_key_path: path,
                    auth_netrc_path: netrc.to_path_buf(),
                }
            } else {
                return Err(PublishError::Catchall(
                    indoc! { "
                       A signing key is required to upload artifacts.

                       You can supply a signing key by either:
                       - Providing a path to a key with the '--signing-private-key' option.
                       - Setting it in the config via 'flox config --set publish.signing_private_key <path>'

                       Or you can publish without uploading artifacts via the '--metadata-only' option.
                    "}
                    .to_string(),
                ));
            }
        },
        CatalogStoreConfig::Publisher(_) => ClientSideCatalogStoreConfig::Publisher {
            ingress_uri: Url::parse(
                publish_response
                    .ingress_uri
                    .as_deref()
                    .ok_or_else(|| PublishError::Catchall("ingress URI is missing".to_string()))?,
            )
            .map_err(|e| PublishError::Catchall(format!("failed to parse ingress URI: {e}")))?,
            signing_private_key_path: key_file,
            ingress_auth: publish_response.ingress_auth,
        },
    };
    Ok(config)
}

/// Convert scanned deep override attribute paths to the wire type.
///
/// Each component must satisfy the catalog's non-empty-name constraint on
/// [DeepOverridesItemItem]. No component this function has ever seen fails
/// that constraint in practice, but a failure is reported as a publish
/// error rather than silently dropping the entry.
fn deep_overrides_for_wire(
    paths: Vec<Vec<String>>,
) -> Result<Vec<Vec<DeepOverridesItemItem>>, PublishError> {
    paths
        .into_iter()
        .map(|path| {
            path.into_iter()
                .map(|name| {
                    DeepOverridesItemItem::try_from(name.as_str())
                        .map_err(|_| PublishError::InvalidDeepOverrideName(name))
                })
                .collect()
        })
        .collect()
}

/// Convert a [BuildResult] into a form that can more easily fill the publish api request.
///
/// Note: This function is an implementation detail of [check_build_metadata].
/// In almost any case [check_build_metadata] should be used to obtain [CheckedBuildMetadata]!
fn convert_build_result_to_build_metadata(
    build_result: &BuildResult,
) -> Result<CheckedBuildMetadata, PublishError> {
    let outputs = build_result
        .outputs
        .clone()
        .into_iter()
        .map(|(output_name, output_path)| PackageOutput {
            name: output_name,
            store_path: output_path.to_string_lossy().to_string(),
        })
        .collect::<Vec<_>>()
        .into();

    // Get outputs to install from the build result, or default to all outputs.
    let outputs_to_install = build_result.meta.outputs_to_install.clone();

    // Wrapping `outputs_to_install` in an option to satisfy the API.
    // In practice outputs_to_install are required / must be always `Some`
    // so a future change will update the API to reflect that.
    let outputs_to_install = Some(outputs_to_install);

    let license = match &build_result.meta.license {
        Some(lic) => Some(lic.to_catalog_license()?),
        None => None,
    };

    Ok(CheckedBuildMetadata {
        drv_path: build_result.drv_path.clone(),
        name: build_result.name.clone(),
        pname: build_result.pname.clone(),

        description: build_result.meta.description.clone(),
        license,
        broken: build_result.meta.broken,
        insecure: build_result.meta.insecure,
        unfree: build_result.meta.unfree,

        outputs,
        outputs_to_install,
        system: PackageSystem::from_str(build_result.system.as_str()).map_err(|_e| {
            PublishError::UnsupportedEnvironmentState("Invalid system".to_string())
        })?,
        version: Some(build_result.version.clone()),
        _private: (),
    })
}

/// Collect metadata needed for publishing that is obtained from the build output.
///
/// Notably, [CheckedBuildMetadata] obtained from this function testifies:
/// * That the package can be built
///
/// A `git+file://` flake ref pinned to the committed revision is always used as
/// the Nix source reference.  Nix's git fetcher imports only the files returned
/// by `git ls-files` — never the `.git` directory — so source copies in the
/// store never contain git metadata.
///
/// The build working directory differs by sandbox mode:
///
/// * `sandbox = "off"` (or unset): an ephemeral `git clone --shared` provides
///   a clean working tree (only tracked files, no extraneous workspace state).
///   `--shared` is safe here because `sandbox = "off"` builds run without Nix
///   filesystem namespace isolation, so the alternates pointer back to the
///   source repository is always reachable.
///
/// * `sandbox = "pure"` or any expression build: the original local checkout is
///   used as the build working directory.
pub fn check_build_metadata(
    flox: &Flox,
    base_nixpkgs_url: &BaseCatalogUrl,
    fetcher: CatalogFlakeFetcher,
    system_override: Option<String>,
    env_metadata: &CheckedEnvironmentMetadata,
    pkg: &PackageTarget,
    catalog_lockfile: Option<&Path>,
) -> Result<CheckedBuildMetadata, PublishError> {
    let workdir = if sandbox_is_local(pkg) {
        BuildWorkdir::SharedClone
    } else {
        BuildWorkdir::OriginalCheckout
    };
    let (expression_ref, base_dir, built_environments) = build_source(flox, env_metadata, workdir)?;

    // The build may run in a shared clone rather than the original checkout,
    // so the environment cache is derived from the build working directory
    // instead of the environment's own cache path.
    let flox_env_cache = base_dir.join(DOT_FLOX).join(CACHE_DIR_NAME);
    let builder = FloxBuildMk::new(
        flox,
        &base_dir,
        &expression_ref,
        &built_environments,
        &flox_env_cache,
    );

    let build_results = builder.build(
        Some(&base_nixpkgs_url.as_flake_ref(fetcher)?),
        &built_environments.dev,
        &[pkg.name()],
        // The catalog lock the CLI created for this publish; its subset is
        // what gets submitted, so the build consumes the same inputs.
        catalog_lockfile,
        Some(false),
        system_override,
    )?;

    if build_results.len() != 1 {
        return Err(PublishError::NonexistentOutputs(
            "No results returned from build command.".to_string(),
        ));
    }
    convert_build_result_to_build_metadata(&build_results[0])
}

/// Returns `true` when `pkg` is a manifest build that runs locally, in situ:
/// sandbox `off` (or unset, which defaults to off), `warn`, or `enforce`. Only
/// `pure` builds hermetically from a clean checkout, so it is the sole mode
/// that returns `false`.
fn sandbox_is_local(pkg: &PackageTarget) -> bool {
    matches!(pkg.kind(), PackageTargetKind::ManifestBuild {
        sandbox: None | Some(BuildSandbox::Off | BuildSandbox::Warn | BuildSandbox::Enforce)
    })
}

/// Whether the manifest build working directory should be an ephemeral shared
/// clone or the original local checkout.
#[derive(Debug, Clone)]
enum BuildWorkdir {
    /// `sandbox = "off"` (or unset): clone the repo so the build runs in a
    /// clean working tree free of extraneous files.  `--shared` is safe here
    /// because sandbox-off builds run without Nix filesystem namespace
    /// isolation, so the alternates pointer back to the source repository is
    /// always reachable.
    SharedClone,
    /// `sandbox = "pure"` or any expression build: use the original checkout
    /// directly.  Nix's git fetcher (driven by the `git+file://` expression
    /// ref) handles source isolation.
    OriginalCheckout,
}

/// Set up the build source for manifest and expression builds.
///
/// Constructs a `git+file://` flake ref pinned to the committed revision for
/// use as the Nix source reference in all cases.  Nix's git fetcher imports
/// only the files returned by `git ls-files` — never the `.git` directory —
/// so a source copy in the store never contains git metadata.
///
/// The build working directory differs by `workdir`:
/// * [`BuildWorkdir::SharedClone`]: an ephemeral `git clone --shared` of the
///   repository at the target revision provides a clean working tree.
/// * [`BuildWorkdir::OriginalCheckout`]: the original local checkout is used
///   directly; Nix's sandbox handles source isolation for expression builds
///   and `sandbox = "pure"` manifest builds.
fn build_source(
    flox: &Flox,
    env_metadata: &CheckedEnvironmentMetadata,
    workdir: BuildWorkdir,
) -> Result<(NixFlakeref, PathBuf, BuildEnvOutputs), PublishError> {
    let dir = (!env_metadata
        .rel_expression_build_base_dir
        .as_os_str()
        .is_empty())
    .then_some(env_metadata.rel_expression_build_base_dir.as_path());

    let expression_ref = NixFlakeref::from_local_git(
        &env_metadata.repo_root_path,
        &env_metadata.build_repo_meta.rev,
        dir,
    )
    .map_err(|e| PublishError::Catchall(e.to_string()))?;

    let project_root = match workdir {
        BuildWorkdir::SharedClone => {
            let repo_name = env_metadata.repo_root_path.file_name().ok_or_else(|| {
                PublishError::Catchall("repo root path has no directory name".to_string())
            })?;
            let parent = tempfile::tempdir_in(&flox.temp_dir)
                .map_err(|err| PublishError::Catchall(format!("could not create tempdir: {err}")))?
                .keep();
            let clone_dir = parent.join(repo_name);
            GitCommandProvider::clone_shared_rev(
                &env_metadata.repo_root_path,
                &clone_dir,
                &env_metadata.build_repo_meta.rev,
            )?;
            clone_dir
        },
        BuildWorkdir::OriginalCheckout => env_metadata.repo_root_path.clone(),
    };

    let not_found_msg = match workdir {
        BuildWorkdir::SharedClone => {
            "Flox project not found in clean checkout, is it tracked in the repository?"
        },
        BuildWorkdir::OriginalCheckout => "Flox project not found in repository.",
    };
    let project_path =
        CanonicalPath::new(project_root.join(env_metadata.rel_project_path.as_path()))
            .map_err(|_| PublishError::UnsupportedEnvironmentState(not_found_msg.to_string()))?;

    let mut env = open_path(flox, &project_path, None)
        .map_err(|e| PublishError::UnsupportedEnvironmentState(e.to_string()))?;
    let built_environments = env.build(flox)?;
    let base_dir = env.parent_path()?;

    Ok((expression_ref, base_dir, built_environments))
}

/// Creates an error for a build repo that's in an invalid state.
pub fn build_repo_err(msg: &str) -> PublishError {
    PublishError::UnsupportedEnvironmentState(msg.to_string())
}

/// Verify that the critical environment files are tracked by git.
/// Publishing creates a clean checkout, so untracked files won't be available.
fn check_env_files_tracked(
    git: &impl GitProvider,
    dot_flox_path: &impl AsRef<Path>,
) -> Result<(), PublishError> {
    // Find files in `.flox/` that are untracked and not ignored according to
    // the rules generated in `.flox/.gitignore`.
    let untracked_files = git
        .list_files_untracked(dot_flox_path.as_ref())
        .map_err(|e| {
            PublishError::UnsupportedEnvironmentState(format!("Failed to check git tracking: {e}"))
        })?;

    if !untracked_files.is_empty() {
        let listing = untracked_files
            .iter()
            .map(|path| format!("- {path}"))
            .join("\n");
        return Err(build_repo_err(&formatdoc! {"
            The following environment files are not tracked by git:
            {listing}",
        }));
    }
    Ok(())
}

/// Parse a git remote URL into the form published to FloxHub, dropping any
/// userinfo the URL type can address.
///
/// The username is kept for ssh-family schemes: there it is the login
/// (`git@github.com`) and the URL does not clone without it. A login and a
/// token are indistinguishable in that position. `GitUrl::trim_auth` is no
/// substitute because it drops the user too.
///
/// Not every credential is reachable. `parse_to_url` returns `git://` with no
/// host, and a remote-helper address like `hg::https://…` as
/// `ssh://hg/:https://…` with the credential in the path. Those still publish
/// in full; `publish_url_still_carries_userinfo_for_shapes_the_parser_mangles`
/// pins them. An ssh remote with no path panics inside the parser rather than
/// returning an error.
fn parse_publishable_remote_url(raw: &str, remote_name: &str) -> Result<Url, PublishError> {
    let mut url = GitUrl::parse_to_url(raw).map_err(|err| {
        build_repo_err(&format!(
            "Could not parse the URL for remote '{remote_name}': {err}"
        ))
    })?;

    let _ = url.set_password(None);
    // Every ssh remote lands on one of these: the parser folds lowercase
    // schemes containing "ssh" to plain `ssh`, and `url` lowercases the rest,
    // so `GIT+SSH://` arrives as `git+ssh`.
    if !matches!(url.scheme(), "ssh" | "git+ssh" | "ssh+git") {
        let _ = url.set_username("");
    }

    Ok(url)
}

/// Turn a failed upstream lookup into product-level guidance.
///
/// The Git command output stays in the debug log; it never reaches the user.
fn upstream_lookup_error(
    git: &GitCommandProvider,
    local_branch_ref: &str,
    err: GitCommandGetOriginError,
) -> PublishError {
    let branch = local_branch_ref
        .strip_prefix("refs/heads/")
        .unwrap_or(local_branch_ref);
    match err {
        GitCommandGetOriginError::NoUpstream => {
            let remote_hint = git
                .remotes()
                .ok()
                .and_then(|r| match r.as_slice() {
                    [single] if !single.is_empty() => Some(single.clone()),
                    _ => None,
                })
                .unwrap_or_else(|| "REMOTE".to_string());
            build_repo_err(&formatdoc! {"
                Current branch '{branch}' has no upstream remote configured.
                Set one with 'git branch --set-upstream-to={remote_hint}/{branch}'"
            })
        },
        GitCommandGetOriginError::UpstreamNotABranch { upstream } => build_repo_err(&formatdoc! {"
            Current branch '{branch}' tracks '{upstream}', which is not a branch.
            Configure a branch upstream with 'git branch --set-upstream-to=REMOTE/{branch}'"
        }),
        GitCommandGetOriginError::AmbiguousLocalRef { ref_, rows } => {
            debug!(%ref_, ?rows, "multiple upstream configurations found");
            build_repo_err(&formatdoc! {"
                Found multiple upstream configurations for '{ref_}'.
                Remove the duplicate upstream settings from the repository's Git configuration, then retry publishing."
            })
        },
        GitCommandGetOriginError::AccessDenied(cmd_err) => {
            debug!("access denied reading the upstream remote: {cmd_err}");
            build_repo_err(
                "Could not access the remote repository.\n\
                 Check your SSH agent ('ssh-add -l') or credential configuration.",
            )
        },
        GitCommandGetOriginError::Command(cmd_err) => {
            debug!("failed to read the upstream remote: {cmd_err}");
            build_repo_err(&formatdoc! {"
                Could not read the upstream remote of branch '{branch}'.
                Check the repository's Git configuration, then retry publishing."
            })
        },
    }
}

/// Turn a failed branch-containment check into product-level guidance.
///
/// Commands the user is asked to run are quoted. The Git command output stays
/// in the debug log; it never reaches the user.
fn containment_error(err: GitCommandError, remote: &str, branch: &str) -> PublishError {
    match err {
        GitCommandError::MissingRemoteBranch { remote, branch } => build_repo_err(&format!(
            "Remote branch '{remote}/{branch}' no longer exists. Restore that branch or configure an existing branch upstream before publishing."
        )),
        GitCommandError::ShallowRepository => build_repo_err(&formatdoc! {"
            This repository is a shallow clone, so its history is incomplete.
            Download the full history with 'git fetch --unshallow {remote}', then retry publishing."
        }),
        GitCommandError::RemoteTipNotFetched { .. } => build_repo_err(&formatdoc! {"
            The current tip of remote branch '{remote}/{branch}' is not in this repository.
            Download it with 'git fetch {remote} {branch}', then retry publishing."
        }),
        ref cmd_err if cmd_err.is_access_denied() => {
            debug!("access denied verifying branch containment: {cmd_err}");
            build_repo_err(&formatdoc! {"
                Could not access remote '{remote}' while verifying branch containment.
                Check your SSH agent ('ssh-add -l') or credential configuration."
            })
        },
        cmd_err => {
            debug!("branch containment check failed: {cmd_err}");
            build_repo_err(&formatdoc! {"
                Could not verify that the local revision is on remote branch '{remote}/{branch}'.
                Check that the remote is reachable, then retry publishing."
            })
        },
    }
}

/// Check the local repo that the build source is in to make sure that it's in
/// a state amenable to publishing an artifact built from it.
///
/// This entails checking that:
/// - The repo has a remote configured.
/// - The tracked source files are clean.
/// - The history is complete and the current revision is reachable from the
///   tracked remote branch as the remote advertises it now, without fetching.
#[instrument(skip_all, fields(progress = "Checking repository state"))]
fn gather_build_repo_meta(
    git: &GitCommandProvider,
) -> Result<RemoteBuildRepoMetadata, PublishError> {
    let status = git
        .status()
        .map_err(|_e| build_repo_err("Unable to get repository status."))?;

    if status.is_dirty {
        return Err(build_repo_err(
            "Build repository must be clean, but has dirty tracked files.",
        ));
    }

    // A detached HEAD or tag has no branch upstream; suggest checking out a branch.
    let local_branch_ref = match status.ref_.as_deref() {
        Some(ref_) if ref_.starts_with("refs/heads/") => ref_,
        Some(ref_) => {
            return Err(build_repo_err(&formatdoc! {"
                '{ref_}' is not a branch.
                Check out a branch before publishing: 'git checkout -b BRANCH'"
            }));
        },
        None => {
            return Err(build_repo_err(&formatdoc! {"
                Repository is in detached HEAD state.
                Check out a branch before publishing: 'git checkout -b BRANCH'"
            }));
        },
    };

    let remote_info = git
        .get_current_branch_remote_info(local_branch_ref)
        .map_err(|e| upstream_lookup_error(git, local_branch_ref, e))?;

    let rev_on_remote = git
        .rev_is_on_remote_branch(&status.rev, &remote_info.name, &remote_info.reference)
        .map_err(|e| containment_error(e, &remote_info.name, remote_info.short_branch()))?;
    if !rev_on_remote {
        return Err(build_repo_err(&formatdoc! {"
            Local revision is not contained in remote branch '{remote_name}/{remote_branch}'.
            Push this revision with 'git push {remote_name} HEAD:{remote_branch}' before publishing.",
            remote_name = remote_info.name,
            remote_branch = remote_info.short_branch(),
        }));
    }

    let url = parse_publishable_remote_url(&remote_info.url, &remote_info.name)?;

    Ok(RemoteBuildRepoMetadata {
        url,
        rev: status.rev,
        rev_count: status.rev_count,
        rev_date: status.rev_date,
        ref_: remote_info.reference,
        _private: (),
    })
}

// TODO: remove after discussion reg UX of this change.
//
// SECURITY: returns raw `git remote get-url` output, which can carry a
// credential. If re-enabled, pass the result through `parse_publishable_remote_url`.
#[allow(unused)]
fn url_for_remote_containing_current_rev(
    git: &impl GitProvider,
    status: &StatusInfo,
) -> Result<String, PublishError> {
    let remote_names = git.remotes()?;
    if remote_names.is_empty() {
        return Err(build_repo_err(
            "The repository must have at least one remote configured.",
        ));
    }

    // A revision may be present on multiple remotes so we want to take the one
    // that's most canonical and likely to persist, e.g. if a repo has been
    // forked without adding any commits then we should favour the upstream
    // instead of the fork.
    //
    // Check the configured remotes, once each, in order of..
    let mut ordered_remotes = IndexSet::new();
    // 1. Tracked remote for branch, if configured.
    if let Some(local_branch_ref) = status.ref_.as_deref()
        && let Ok(tracked_remote) = git.get_current_branch_remote_info(local_branch_ref)
    {
        ordered_remotes.insert(tracked_remote.name);
    }
    // 2. Preferred remotes, if they are present.
    for preferred_remote in ["upstream", "origin"] {
        let name = preferred_remote.to_string();
        if remote_names.contains(&name) {
            ordered_remotes.insert(name);
        }
    }
    // 3. Any remaining remotes that haven't already been added.
    //    The order of these is not guaranteed to be stable.
    ordered_remotes.extend(remote_names.clone());

    for remote_name in ordered_remotes {
        if git
            .rev_exists_on_remote(&status.rev, &remote_name)
            // Continue checking other remotes if this remote is misconfigured.
            .unwrap_or_else(|err| {
                debug!(%err, remote_name, "Failed to check if current revision exists on remote");
                false
            })
        {
            return git
                .remote_url(&remote_name)
                .map_err(|_| build_repo_err("Failed to get remote URL for the current revision."));
        }
    }

    Err(build_repo_err(
        "Current revision not found on any remote repositories.",
    ))
}

pub fn check_environment_metadata(
    flox: &Flox,
    environment: &impl Environment,
) -> Result<CheckedEnvironmentMetadata, PublishError> {
    // We want to make sure we don't incur a lock operation, it must be locked and committed to the repo
    // So we do so with an immutable Environment reference.
    let Some(lockfile) = environment
        .existing_lockfile(flox)
        .map_err(|e| PublishError::UnsupportedEnvironmentState(e.to_string()))?
    else {
        unreachable!("It should have been verified the environment was locked");
    };

    // Gather build repo info
    let project_path = match environment.parent_path() {
        Ok(env_path) => env_path,
        Err(e) => return Err(PublishError::UnsupportedEnvironmentState(e.to_string())),
    };
    let git = GitCommandProvider::discover(&project_path)
        .map_err(|e| PublishError::UnsupportedEnvironmentState(format!("Git discover {e}")))?;

    let rel_project_path = project_path.strip_prefix(git.path()).map_err(|e| {
        PublishError::UnsupportedEnvironmentState(format!("Flox project path not in git repo: {e}"))
    })?;

    let dot_flox_path = environment.dot_flox_path();
    let rel_dot_flox_dir = dot_flox_path.strip_prefix(git.path()).map_err(|e| {
        PublishError::UnsupportedEnvironmentState(format!(".flox/ dir not in git repo: {e}"))
    })?;

    check_env_files_tracked(&git, &dot_flox_path)?;

    let build_repo_meta = gather_build_repo_meta(&git)?;
    let toplevel_catalog_ref = find_toplevel_group_nixpkgs(&lockfile);

    Ok(CheckedEnvironmentMetadata {
        lockfile,
        build_repo_meta,
        toplevel_catalog_ref,
        repo_root_path: git.path().to_path_buf(),
        rel_project_path: rel_project_path.to_path_buf(),
        rel_expression_build_base_dir: rel_dot_flox_dir.to_path_buf(),
        _private: (),
    })
}

pub fn check_package_metadata(
    expression_build_ref: Option<&BaseCatalogUrl>,
    toplevel_catalog_ref: Option<&BaseCatalogUrl>,
    pkg: PackageTarget,
) -> Result<PackageMetadata, PublishError> {
    // When publishing a manifest build the toplevel nixpkgs is required as the base url.
    // for expression builds we want to use the externally determined base url, i.e. stability.
    //
    // We should not need this, and allow for no base catalog page dependency.
    // But for now, requiring it simplifies resolution and model updates
    // significantly.
    let base_catalog_ref = if pkg.kind().is_manifest_build() {
        toplevel_catalog_ref.cloned().ok_or_else(|| {
            PublishError::UnsupportedEnvironmentState("No packages in toplevel group".to_string())
        })?
    } else {
        expression_build_ref.cloned().ok_or_else(|| {
            PublishError::UnsupportedEnvironmentState(
                "No nixpkgs selected for a Nix expression build".to_string(),
            )
        })?
    };

    Ok(PackageMetadata {
        package: pkg,
        base_catalog_ref,
        _private: (),
    })
}

#[cfg(test)]
pub mod tests {

    // Defined in the manifest.toml in
    const EXAMPLE_PACKAGE_NAME: &str = "mypkg";
    const EXAMPLE_PACKAGE_NAME_MISSING_FIELDS: &str = "mypkg_missing_fields";
    static EXAMPLE_MANIFEST_PACKAGE_TARGET: LazyLock<PackageTarget> = LazyLock::new(|| {
        PackageTarget::new_unchecked(EXAMPLE_PACKAGE_NAME, PackageTargetKind::ManifestBuild {
            sandbox: None,
        })
    });
    static EXAMPLE_MANIFEST_PACKAGE_TARGET_MISSING_FIELDS: LazyLock<PackageTarget> =
        LazyLock::new(|| {
            PackageTarget::new_unchecked(
                EXAMPLE_PACKAGE_NAME_MISSING_FIELDS,
                PackageTargetKind::ManifestBuild { sandbox: None },
            )
        });

    const EXAMPLE_MANIFEST: &str = "envs/publish-simple";

    use std::io::Write;
    use std::sync::LazyLock;

    use chrono::Utc;
    use flox_manifest::interfaces::{AsWritableManifest, WriteManifest};
    use flox_test_utils::GENERATED_DATA;
    use floxhub_client::auth::Credential;
    use floxhub_client::client::test_helpers::client_config;
    use floxhub_client::{AuthContext, FloxhubClient};
    use pretty_assertions::assert_eq;

    use super::*;
    use crate::flox::FloxhubToken;
    use crate::flox::test_helpers::{
        PublishTestUser,
        create_test_token,
        flox_instance,
        set_test_auth,
    };
    use crate::models::environment::ENVIRONMENT_POINTER_FILENAME;
    use crate::models::environment::path_environment::PathEnvironment;
    use crate::models::environment::path_environment::test_helpers::new_path_environment_from_env_files_in;
    use crate::providers::catalog::test_helpers::{
        TEST_READ_ONLY_CATALOG_NAME,
        TEST_READ_WRITE_CATALOG_NAME,
        UNIT_TEST_GENERATED,
        auto_recording_catalog_client_for_authed_local_services,
        reset_mocks,
    };
    use crate::providers::catalog::{
        MockClient,
        Response,
        get_base_nixpkgs_url,
        mock_base_catalog_url,
    };
    use crate::providers::git::tests::{
        commit_file,
        create_remotes,
        get_remote_url,
        init_temp_repo,
        test_git_options,
    };
    use crate::providers::nix::test_helpers::known_store_path;
    use crate::providers::nix_auth::{NixAuth, write_floxhub_netrc};

    // Matches SourceLineageChanged.details from floxhub#2456.
    const LINEAGE_CHANGE_DETAIL: &str = "test/hello is registered to github.com/org/original (ref main); this publish is from github.com/org/moved (ref release). Retry with allow_lineage_change=true to replace the registered source.";
    const INPUT_LINEAGE_WARNING: &str = "dependency moved to a newer source lineage";

    #[test]
    fn nix_copy_url_uploads_in_parts_only_to_s3() {
        let s3 = Url::parse("s3://bucket/prefix?region=us-east-1").unwrap();
        let https = Url::parse("https://cache.example.com").unwrap();
        let query = |url: &Url| {
            ClientSideCatalogStoreConfig::nix_copy_url(url, None, None)
                .query_pairs()
                .map(|(name, value)| format!("{name}={value}"))
                .collect::<Vec<_>>()
        };
        assert_eq!(query(&s3), [
            "region=us-east-1",
            "compression=zstd",
            "write-nar-listing=true",
            "ls-compression=zstd",
            "multipart-upload=true",
            "multipart-chunk-size=67108864",
        ]);
        assert_eq!(query(&https), [
            "compression=zstd",
            "write-nar-listing=true"
        ]);
    }

    /// What the test observed during one publish through `publish_build_with_confirmation`.
    #[derive(Debug, PartialEq)]
    struct ObservedLineagePublish {
        confirmations: usize,
        initial_requests: usize,
        retry_requests: usize,
        result: Result<Vec<String>, String>,
    }

    async fn exercise_lineage_publish(
        status: u16,
        detail: &str,
        lineage_override: LineageOverride,
        confirm: bool,
        retry_status: u16,
        warn_on_success: bool,
    ) -> ObservedLineagePublish {
        let server = httpmock::MockServer::start_async().await;
        let client = FloxhubClient::new(client_config(&server.base_url())).unwrap();
        let build: UserBuildPublish = serde_json::from_value(serde_json::json!({
            "derivation": {
                "drv_path": "/nix/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-hello.drv",
                "name": "hello",
                "outputs": [],
                "system": "x86_64-linux"
            },
            "url": "https://github.com/org/moved",
            "ref": "release",
            "rev": "abc123",
            "rev_count": 1,
            "rev_date": "2026-01-01T00:00:00Z",
            "narinfos": {
                "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa": {
                    "path": "/nix/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-hello",
                    "url": "nar/hello.nar.xz",
                    "compression": "xz",
                    "narSize": 1024
                }
            },
            "narinfos_source_url": "https://cache.example.test/hello/narinfos.json",
            "cache_uri": "https://cache.example.test",
            "locked_inputs": {
                "dependency": {
                    "attr_path": ["packages", "dependency"],
                    "build_type": "manifest",
                    "catalog": "test",
                    "locked_inputs_hash": "dependency-closure-hash",
                    "source": {
                        "type": "git",
                        "url": "https://github.com/org/dependency",
                        "ref": "main",
                        "rev": "def456",
                        "dir": "."
                    }
                }
            },
            "direct_inputs": ["dependency"],
            "locked_base_catalog_url": "https://github.com/flox/nixpkgs?rev=abc123"
        }))
        .unwrap();
        let coordinate = serde_json::json!({
            "src_rev_count": 42,
            "catalog_inputs_index": 2,
            "base_rev_count": 1078696
        });
        let response_body = if warn_on_success {
            serde_json::json!({
                "warnings": [{
                    "code": "input_lineage_changed",
                    "input": "dependency",
                    "message": INPUT_LINEAGE_WARNING
                }],
                "build_coordinate": coordinate,
                "source_is_base_catalog": false
            })
        } else {
            serde_json::json!({
                "build_coordinate": coordinate,
                "source_is_base_catalog": false
            })
        };
        // Spelled out rather than taken from `LineageOverride::apply`, so a
        // regression there shows up as an unmatched request.
        let mut sent = build.clone();
        (sent.allow_lineage_change, sent.expected_registered_source) = match &lineage_override {
            LineageOverride::Refuse => (false, None),
            LineageOverride::Unbound => (true, None),
            LineageOverride::Expected(registered) => (true, Some(registered.clone())),
        };
        let initial = server.mock(|when, then| {
            when.method(httpmock::Method::POST)
                .path("/api/v1/catalog/catalogs/test/packages/hello/builds")
                .json_body_obj(&sent);
            then.status(status).json_body(if status == 200 {
                response_body.clone()
            } else {
                serde_json::json!({"detail": detail})
            });
        });
        // Only a refused `Refuse` attempt is retried. A retry of any other
        // attempt would show up as a second `initial` call or an unmatched
        // request.
        let retry = (lineage_override == LineageOverride::Refuse).then(|| {
            let mut replacement = build.clone();
            replacement.allow_lineage_change = true;
            replacement.expected_registered_source = None;
            server.mock(|when, then| {
                when.method(httpmock::Method::POST)
                    .path("/api/v1/catalog/catalogs/test/packages/hello/builds")
                    .json_body_obj(&replacement);
                then.status(retry_status).json_body(if retry_status == 200 {
                    response_body.clone()
                } else {
                    serde_json::json!({"detail": detail})
                });
            })
        });
        let mut confirmations = 0;
        let result = publish_build_with_confirmation(
            &client,
            "test",
            "hello",
            build,
            lineage_override,
            async |change| {
                confirmations += 1;
                assert_eq!(change, &SourceLineageChange {
                    registered: "github.com/org/original (ref main)".to_owned(),
                    requested: "github.com/org/moved (ref release)".to_owned(),
                });
                Ok(confirm)
            },
        )
        .await
        .map(|receipt| {
            receipt
                .warnings
                .into_iter()
                .map(|warning| warning.message)
                .collect()
        })
        .map_err(|err| err.to_string());
        let retry_requests = retry.map_or(0, |mock| mock.calls());
        ObservedLineagePublish {
            confirmations,
            initial_requests: initial.calls(),
            retry_requests,
            result,
        }
    }

    #[tokio::test]
    async fn publish_lineage_confirmation_retries_only_when_accepted() {
        let accepted = exercise_lineage_publish(
            409,
            LINEAGE_CHANGE_DETAIL,
            LineageOverride::Refuse,
            true,
            200,
            true,
        )
        .await;
        assert_eq!(accepted, ObservedLineagePublish {
            confirmations: 1,
            initial_requests: 1,
            retry_requests: 1,
            result: Ok(vec![INPUT_LINEAGE_WARNING.to_owned()])
        });

        let declined = exercise_lineage_publish(
            409,
            LINEAGE_CHANGE_DETAIL,
            LineageOverride::Refuse,
            false,
            200,
            true,
        )
        .await;
        let refusal = SourceLineageChange {
            registered: "github.com/org/original (ref main)".to_owned(),
            requested: "github.com/org/moved (ref release)".to_owned(),
        }
        .to_string();
        assert_eq!(declined, ObservedLineagePublish {
            confirmations: 1,
            initial_requests: 1,
            retry_requests: 0,
            result: Err(refusal.clone())
        });

        // Even a second lineage refusal must terminate, not prompt or loop again.
        let refused_retry = exercise_lineage_publish(
            409,
            LINEAGE_CHANGE_DETAIL,
            LineageOverride::Refuse,
            true,
            409,
            true,
        )
        .await;
        assert_eq!(refused_retry, ObservedLineagePublish {
            confirmations: 1,
            initial_requests: 1,
            retry_requests: 1,
            result: Err(refusal)
        });
    }

    /// An override that was already granted is never widened after the
    /// build: a refused bound publish stops, without suggesting the flag it
    /// already carried, so a re-run can confirm the new registration.
    #[tokio::test]
    async fn publish_lineage_refusal_of_a_granted_override_is_not_retried() {
        let refusal = PublishError::LineageChangedDuringBuild.to_string();
        for lineage_override in [
            LineageOverride::Unbound,
            LineageOverride::Expected(RegisteredSource {
                ref_: Some("refs/heads/main".to_owned()),
                url: "https://github.com/org/original".to_owned(),
            }),
        ] {
            let outcome = exercise_lineage_publish(
                409,
                LINEAGE_CHANGE_DETAIL,
                lineage_override.clone(),
                true,
                200,
                true,
            )
            .await;
            assert_eq!(
                outcome,
                ObservedLineagePublish {
                    confirmations: 0,
                    initial_requests: 1,
                    retry_requests: 0,
                    result: Err(refusal.clone())
                },
                "{lineage_override:?}"
            );
        }
    }

    #[tokio::test]
    async fn publish_success_carries_input_lineage_warning_without_a_conflict() {
        let outcome =
            exercise_lineage_publish(200, "", LineageOverride::Refuse, false, 200, true).await;
        assert_eq!(outcome, ObservedLineagePublish {
            confirmations: 0,
            initial_requests: 1,
            retry_requests: 0,
            result: Ok(vec![INPUT_LINEAGE_WARNING.to_owned()])
        });
    }

    #[tokio::test]
    async fn publish_lineage_confirmation_ignores_other_responses() {
        let success =
            exercise_lineage_publish(200, "", LineageOverride::Refuse, true, 200, false).await;
        assert_eq!(success, ObservedLineagePublish {
            confirmations: 0,
            initial_requests: 1,
            retry_requests: 0,
            result: Ok(vec![])
        });
        for (status, detail, expected) in [
            (
                409,
                "A page already exists",
                "409 Conflict: A page already exists".to_owned(),
            ),
            (
                409,
                "allow_lineage_change=true",
                "409 Conflict: allow_lineage_change=true".to_owned(),
            ),
            (
                400,
                LINEAGE_CHANGE_DETAIL,
                format!("400 Bad Request: {LINEAGE_CHANGE_DETAIL}"),
            ),
        ] {
            let outcome =
                exercise_lineage_publish(status, detail, LineageOverride::Refuse, true, 200, false)
                    .await;
            assert_eq!(outcome, ObservedLineagePublish {
                confirmations: 0,
                initial_requests: 1,
                retry_requests: 0,
                result: Err(expected)
            });
        }
    }

    fn example_git_remote_repo() -> (tempfile::TempDir, GitCommandProvider, String) {
        let tempdir_handle = tempfile::tempdir_in(std::env::temp_dir()).unwrap();

        let repo =
            GitCommandProvider::init_with(test_git_options(), tempdir_handle.path(), true).unwrap();

        let remote_uri = format!("file://{}", tempdir_handle.path().display());

        (tempdir_handle, repo, remote_uri)
    }

    fn local_nix_cache(
        token: &FloxhubToken,
    ) -> (tempfile::NamedTempFile, ClientSideCatalogStoreConfig) {
        // Returns a temp local cache and signing key file to use in testing publish
        let temp_dir = tempfile::tempdir_in(std::env::temp_dir()).unwrap();
        let mut temp_key_file =
            tempfile::NamedTempFile::new().expect("Should create named temp file");

        let mut key_command = nix_base_command();
        key_command
            .arg("key")
            .arg("generate-secret")
            .arg("--key-name")
            .arg("cli-test");
        let output = key_command
            .output()
            .map_err(|e| PublishError::CacheUploadError(e.to_string()))
            .expect("Should generate key");
        // write the key to the file
        temp_key_file
            .write_all(&output.stdout)
            .expect("Should write key to file");
        temp_key_file.flush().expect("Should flush key file");

        let cache_url = format!("file://{}", temp_dir.path().display());
        let parsed_cache_url = Url::parse(&cache_url).unwrap();
        let key_file_path = temp_key_file.path().to_path_buf();
        let auth_file = write_floxhub_netrc(
            temp_dir.path(),
            &AuthContext::from_auth0_token(Some(token.clone())),
        )
        .unwrap();
        let catalog_store = ClientSideCatalogStoreConfig::NixCopy {
            ingress_uri: parsed_cache_url.clone(),
            egress_uri: parsed_cache_url.clone(),
            auth_netrc_path: auth_file.to_path_buf(),
            signing_private_key_path: key_file_path,
        };
        (temp_key_file, catalog_store)
    }

    fn example_path_environment(
        flox: &Flox,
        remote: Option<&String>,
    ) -> (PathEnvironment, GitCommandProvider) {
        let repo_root = tempfile::tempdir_in(&flox.temp_dir).unwrap().keep();
        let repo_subdir = repo_root.join("subdir_for_flox_stuff");

        let env = new_path_environment_from_env_files_in(
            flox,
            GENERATED_DATA.join(EXAMPLE_MANIFEST),
            repo_subdir,
            None,
        );

        let git = GitCommandProvider::init_with(test_git_options(), repo_root, false).unwrap();

        git.checkout("main", true).expect("checkout main branch");
        git.add(&[&env.dot_flox_path()]).expect("adding flox files");
        git.commit("Initial commit").expect("be able to commit");

        if let Some(uri) = remote {
            git.add_remote("origin", uri.as_str()).unwrap();
            git.push("origin", true).expect("push to origin");
        }

        (env, git)
    }

    #[test]
    fn test_check_env_meta_failure() {
        let (flox, _temp_dir_handle) = flox_instance();
        let (env, _git) = example_path_environment(&flox, None);

        let meta = check_environment_metadata(&flox, &env);
        meta.expect_err("Should fail due to not being a git repo");
    }

    #[test]
    fn test_check_env_meta_dirty() {
        let (flox, _temp_dir_handle) = flox_instance();
        let (_tempdir_handle, _remote_repo, remote_uri) = example_git_remote_repo();
        let (env, _git) = example_path_environment(&flox, Some(&remote_uri));

        let meta = check_environment_metadata(&flox, &env);
        assert!(meta.is_ok());

        std::fs::write(env.manifest_path(&flox).unwrap(), "dirty content")
            .expect("to write some additional text to the .flox");

        let meta = check_environment_metadata(&flox, &env);
        match meta {
            Err(PublishError::UnsupportedEnvironmentState(_msg)) => {},
            _ => panic!("Expected error to be of type UnsupportedEnvironmentState"),
        }
    }

    #[test]
    fn test_check_env_meta_not_in_remote() {
        let (flox, _temp_dir_handle) = flox_instance();
        let (_tempdir_handle, _remote_repo, remote_uri) = example_git_remote_repo();
        let (env, git) = example_path_environment(&flox, Some(&remote_uri));

        let meta = check_environment_metadata(&flox, &env);
        assert!(meta.is_ok());

        let manifest_path = env
            .manifest_path(&flox)
            .expect("to be able to get manifest path");
        std::fs::write(
            &manifest_path,
            format!(
                "{}\n",
                env.manifest_without_migrating(&flox)
                    .unwrap()
                    .as_writable()
                    .to_string()
            ),
        )
        .expect("to write some additional text to the .flox");
        git.add(&[manifest_path.as_path()])
            .expect("adding flox files");
        git.commit("dirty comment").expect("be able to commit");

        let meta = check_environment_metadata(&flox, &env);
        match meta {
            Err(PublishError::UnsupportedEnvironmentState(_msg)) => {},
            _ => panic!("Expected error to be of type UnsupportedEnvironmentState"),
        }
    }

    #[test]
    fn test_check_env_meta_nominal() {
        let (flox, _temp_dir_handle) = flox_instance();
        let (_tempdir_handle, _remote_repo, remote_uri) = example_git_remote_repo();
        let (env, build_repo) = example_path_environment(&flox, Some(&remote_uri));

        let meta = check_environment_metadata(&flox, &env).unwrap();

        let build_repo_meta = meta.build_repo_meta;
        assert!(build_repo_meta.url.as_str().contains(&remote_uri));
        assert!(
            build_repo
                .contains_commit(build_repo_meta.rev.as_str())
                .is_ok()
        );
        assert_eq!(build_repo_meta.rev_count, 1);
    }

    #[test]
    fn test_check_env_files_tracked_success() {
        let (flox, _temp_dir_handle) = flox_instance();
        let (_tempdir_handle, _remote_repo, remote_uri) = example_git_remote_repo();
        let (env, git) = example_path_environment(&flox, Some(&remote_uri));

        check_env_files_tracked(&git, &env.dot_flox_path())
            .expect("all env files should be tracked");
    }

    #[test]
    fn test_check_env_files_tracked_untracked_file() {
        let (flox, _temp_dir_handle) = flox_instance();
        let (_tempdir_handle, _remote_repo, remote_uri) = example_git_remote_repo();
        let (env, git) = example_path_environment(&flox, Some(&remote_uri));

        let env_json_path = env.dot_flox_path().join(ENVIRONMENT_POINTER_FILENAME);
        git.rm(&[env_json_path.as_path()], false, false, true)
            .expect("cached remove of env.json");

        let result = check_env_files_tracked(&git, &env.dot_flox_path());
        match result {
            Err(PublishError::UnsupportedEnvironmentState(msg)) => {
                assert_eq!(
                    msg,
                    indoc! {"
                    The following environment files are not tracked by git:
                    - subdir_for_flox_stuff/.flox/env.json"}
                    .to_string()
                );
            },
            _ => panic!("Expected UnsupportedEnvironmentState error"),
        }
    }

    #[test]
    fn test_check_package_meta_nominal() {
        let (flox, _temp_dir_handle) = flox_instance();
        let (_tempdir_handle, _remote_repo, remote_uri) = example_git_remote_repo();
        let (mut env, _) = example_path_environment(&flox, Some(&remote_uri));

        let lockfile = env.lockfile(&flox).unwrap().into();

        let toplevel_catalog_url = find_toplevel_group_nixpkgs(&lockfile);

        let meta = check_package_metadata(
            Some(&mock_base_catalog_url()),
            toplevel_catalog_url.as_ref(),
            EXAMPLE_MANIFEST_PACKAGE_TARGET.clone(),
        )
        .unwrap();

        // Only the toplevel group in this example, so we can grab the first package
        let locked_base_pkg = lockfile.packages[0].as_catalog_package_ref().unwrap();
        assert_eq!(
            meta.base_catalog_ref.to_string(),
            locked_base_pkg.locked_url
        );
        assert_eq!(&meta.package, &*EXAMPLE_MANIFEST_PACKAGE_TARGET);
    }

    /// Each kind of build requires exactly one of the two refs: a manifest
    /// build the environment's, an expression build the one selected for it.
    #[test]
    fn check_package_metadata_requires_the_ref_for_the_kind() {
        let url = mock_base_catalog_url();

        assert!(
            check_package_metadata(None, None, EXAMPLE_MANIFEST_PACKAGE_TARGET.clone()).is_err()
        );
        assert!(
            check_package_metadata(Some(&url), None, EXAMPLE_MANIFEST_PACKAGE_TARGET.clone())
                .is_err(),
            "a manifest build is not satisfied by an expression build's nixpkgs"
        );

        let expression = PackageTarget::new_unchecked(
            "expression",
            PackageTargetKind::ExpressionBuild(crate::providers::build::ExpressionBuildMetadata {
                rel_file_path: Default::default(),
            }),
        );
        assert!(check_package_metadata(None, Some(&url), expression.clone()).is_err());
        assert_eq!(
            check_package_metadata(Some(&url), None, expression)
                .unwrap()
                .base_catalog_ref,
            url
        );
    }

    #[test]
    fn test_check_build_meta_nominal() {
        let (flox, _temp_dir_handle) = flox_instance();
        let (_tempdir_handle, _remote_repo, remote_uri) = example_git_remote_repo();

        let (env, _build_repo) = example_path_environment(&flox, Some(&remote_uri));

        let env_metadata = check_environment_metadata(&flox, &env).unwrap();

        // This will actually run the build
        let meta = check_build_metadata(
            &flox,
            env_metadata.toplevel_catalog_ref.as_ref().unwrap(),
            CatalogFlakeFetcher::Git,
            None,
            &env_metadata,
            &EXAMPLE_MANIFEST_PACKAGE_TARGET,
            None,
        )
        .unwrap();

        let version_in_manifest = "1.0.2a";
        let description_in_manifest = "Some sample package description from our tests";
        let _license_in_manifest = "[\"my very private license\"]";

        assert_eq!(meta.outputs.len(), 1);
        assert_eq!(meta.outputs_to_install, Some(vec!["out".to_string()]));
        assert_eq!(meta.outputs[0].store_path.starts_with("/nix/store/"), true);
        assert_eq!(meta.drv_path.starts_with("/nix/store/"), true);
        assert_eq!(meta.version, Some(version_in_manifest.to_string()));
        assert_eq!(meta.pname, EXAMPLE_PACKAGE_NAME.to_string());
        assert_eq!(meta.system.to_string(), flox.system);

        assert_eq!(meta.description, Some(description_in_manifest.to_string()));
        // Note that this is different than what's in the manifest.  This is a
        // result of the processing through the build process into build
        // results, and processing from there as a NixyLicense.  The formatting
        // of the license between nix and the catalog is very inconsistent and
        // lossy unfortunately.  We'll need to address that, but for now, we
        // choose to be consistent in the processing between them.  The
        // processing is to join the licenses, without quotes and spaces around
        // the brackets.   i.e. - "[ {<licenses joined with commas>} ]"
        assert_eq!(
            meta.license,
            Some("[ my very private license ]".to_string())
        );
    }

    #[test]
    fn test_check_build_meta_null_fields() {
        let (flox, _temp_dir_handle) = flox_instance();
        let (_tempdir_handle, _remote_repo, remote_uri) = example_git_remote_repo();

        let (env, _build_repo) = example_path_environment(&flox, Some(&remote_uri));

        let env_metadata = check_environment_metadata(&flox, &env).unwrap();

        // This will actually run the build
        let meta = check_build_metadata(
            &flox,
            env_metadata.toplevel_catalog_ref.as_ref().unwrap(),
            CatalogFlakeFetcher::Git,
            None,
            &env_metadata,
            &EXAMPLE_MANIFEST_PACKAGE_TARGET_MISSING_FIELDS,
            None,
        )
        .unwrap();

        assert_eq!(meta.outputs.len(), 1);
        assert_eq!(meta.outputs_to_install, Some(vec!["out".to_string()]));
        assert_eq!(meta.outputs[0].store_path.starts_with("/nix/store/"), true);
        assert_eq!(meta.drv_path.starts_with("/nix/store/"), true);
        assert_eq!(meta.pname, EXAMPLE_PACKAGE_NAME_MISSING_FIELDS.to_string());
        assert_eq!(meta.system.to_string(), flox.system);

        // We apply a default version if none is specified, set in flox-build.mk
        assert_eq!(meta.version, Some("0.0.0".to_string()));
        assert_eq!(meta.description, None);
        assert_eq!(meta.license, None);
    }

    /// Verify that `check_build_metadata` succeeds via the `build_source`
    /// (`OriginalCheckout`) path when the manifest declares `sandbox = "pure"` for the package.
    #[test]
    fn check_build_meta_sandbox_pure() {
        let (flox, _temp_dir_handle) = flox_instance();
        let (_tempdir_handle, _remote_repo, remote_uri) = example_git_remote_repo();
        let (env, git) = example_path_environment(&flox, Some(&remote_uri));

        // Patch the manifest on disk to add sandbox = "pure" to mypkg so that
        // flox-build.mk runs the build in pure sandbox mode.
        let manifest_path = env.manifest_path(&flox).unwrap();
        let manifest_content = std::fs::read_to_string(&manifest_path).unwrap();
        let pure_manifest = manifest_content.replace(
            "mypkg.version = \"1.0.2a\"",
            "mypkg.version = \"1.0.2a\"\nmypkg.sandbox = \"pure\"",
        );
        assert!(
            pure_manifest.contains("mypkg.sandbox = \"pure\""),
            "manifest patch failed — did the fixture version string change?"
        );
        std::fs::write(&manifest_path, &pure_manifest).unwrap();

        git.add(&[manifest_path.as_path()]).unwrap();
        git.commit("set sandbox=pure").unwrap();
        git.push("origin", false).unwrap();

        // Pass a PackageTarget with sandbox=Pure so check_build_metadata
        // takes the OriginalCheckout path without re-reading the manifest.
        let pure_pkg =
            PackageTarget::new_unchecked(EXAMPLE_PACKAGE_NAME, PackageTargetKind::ManifestBuild {
                sandbox: Some(BuildSandbox::Pure),
            });

        let env_metadata = check_environment_metadata(&flox, &env).unwrap();
        let meta = check_build_metadata(
            &flox,
            env_metadata.toplevel_catalog_ref.as_ref().unwrap(),
            CatalogFlakeFetcher::Git,
            None,
            &env_metadata,
            &pure_pkg,
            None,
        )
        .unwrap();

        // sandbox=pure builds produce a Nix derivation with both "out" and
        // "log" outputs; only "out" is relevant and listed in outputs_to_install.
        assert!(
            meta.outputs
                .iter()
                .any(|o| o.name == "out" && o.store_path.starts_with("/nix/store/"))
        );
        assert_eq!(meta.outputs_to_install, Some(vec!["out".to_string()]));
        assert_eq!(meta.pname, EXAMPLE_PACKAGE_NAME.to_string());
        assert_eq!(meta.system.to_string(), flox.system);
        assert_eq!(meta.version, Some("1.0.2a".to_string()));
    }

    /// An empty attribute name fails the catalog's non-empty-name
    /// constraint and is reported as a publish error, rather than being
    /// dropped from the submitted list.
    #[test]
    fn deep_overrides_for_wire_rejects_empty_name() {
        let result = deep_overrides_for_wire(vec![vec!["".to_string()]]);

        assert!(matches!(
            result,
            Err(PublishError::InvalidDeepOverrideName(name)) if name.is_empty()
        ));
    }

    #[tokio::test]
    async fn publish_meta_only() {
        let (mut flox, _temp_dir_handle) = flox_instance();
        let (_tempdir_handle, _remote_repo, remote_uri) = example_git_remote_repo();
        let (env, _build_repo) = example_path_environment(&flox, Some(&remote_uri));

        set_test_auth(&mut flox, "test");
        let catalog_name = "test".to_string();

        let env_metadata = check_environment_metadata(&flox, &env).unwrap();
        let package_metadata = check_package_metadata(
            Some(&mock_base_catalog_url()),
            env_metadata.toplevel_catalog_ref.as_ref(),
            EXAMPLE_MANIFEST_PACKAGE_TARGET.clone(),
        )
        .unwrap();

        let build_metadata = check_build_metadata(
            &flox,
            env_metadata.toplevel_catalog_ref.as_ref().unwrap(),
            CatalogFlakeFetcher::Git,
            None,
            &env_metadata,
            &package_metadata.package,
            None,
        )
        .unwrap();

        let auth = NixAuth::from_flox(&flox).unwrap();
        let publish_provider = PublishProvider::new(env_metadata, package_metadata, auth);

        let mut catalog = MockClient::new();
        reset_mocks(&mut catalog, vec![
            Response::CreatePackage,
            Response::Publish(PublishResponse {
                ingress_uri: None,
                ingress_auth: None,
                catalog_store_config: CatalogStoreConfig::MetaOnly,
            }),
            Response::PublishBuild,
        ]);

        let package_created = publish_provider
            .create_package_and_possibly_user_catalog(&catalog, &catalog_name)
            .await
            .unwrap();
        let res = publish_provider
            .publish(
                &catalog,
                &catalog_name,
                package_created,
                &build_metadata,
                &PackageClosure::default(),
                None,
                false,
                None,
                LineageOverride::Refuse,
                async |_| Ok(false),
            )
            .await;

        assert!(res.is_ok(), "Expected publish to succeed, got: {:?}", res);
        // MetadataOnly submits narinfos directly — no external publisher to wait for.
        assert_eq!(
            res.unwrap().needs_publisher_wait,
            false,
            "MetadataOnly should not require publisher wait"
        );
    }

    /// The caller's `factory_run_token` argument — the CLI's forwarded
    /// process-environment value — reaches the `UserBuildPublish` body sent
    /// to `publish_build`, uninterpreted.
    #[tokio::test]
    async fn publish_forwards_factory_run_token_to_request_body() {
        let (mut flox, _temp_dir_handle) = flox_instance();
        let (_tempdir_handle, _remote_repo, remote_uri) = example_git_remote_repo();
        let (env, _build_repo) = example_path_environment(&flox, Some(&remote_uri));

        set_test_auth(&mut flox, "test");
        let catalog_name = "test".to_string();

        let env_metadata = check_environment_metadata(&flox, &env).unwrap();
        let package_metadata = check_package_metadata(
            Some(&mock_base_catalog_url()),
            env_metadata.toplevel_catalog_ref.as_ref(),
            EXAMPLE_MANIFEST_PACKAGE_TARGET.clone(),
        )
        .unwrap();

        let build_metadata = check_build_metadata(
            &flox,
            env_metadata.toplevel_catalog_ref.as_ref().unwrap(),
            CatalogFlakeFetcher::Git,
            None,
            &env_metadata,
            &package_metadata.package,
            None,
        )
        .unwrap();

        let auth = NixAuth::from_flox(&flox).unwrap();
        let publish_provider = PublishProvider::new(env_metadata, package_metadata, auth);

        let mut catalog = MockClient::new();
        reset_mocks(&mut catalog, vec![
            Response::CreatePackage,
            Response::Publish(PublishResponse {
                ingress_uri: None,
                ingress_auth: None,
                catalog_store_config: CatalogStoreConfig::MetaOnly,
            }),
            Response::PublishBuild,
        ]);

        let package_created = publish_provider
            .create_package_and_possibly_user_catalog(&catalog, &catalog_name)
            .await
            .unwrap();
        publish_provider
            .publish(
                &catalog,
                &catalog_name,
                package_created,
                &build_metadata,
                &PackageClosure::default(),
                None,
                false,
                Some("factory:abc123"),
                LineageOverride::Refuse,
                async |_| Ok(false),
            )
            .await
            .expect("expected publish to succeed");

        let sent = catalog
            .last_publish_build_info
            .lock()
            .expect("couldn't acquire mock lock")
            .clone()
            .expect("publish_build was called");
        assert_eq!(sent.factory_run_token, Some("factory:abc123".to_string()));
    }

    #[test]
    fn metadata_only_collects_narinfos_from_local_store() {
        let (flox, _temp_dir_handle) = flox_instance();
        let (_tempdir_handle, _remote_repo, remote_uri) = example_git_remote_repo();
        let (env, _build_repo) = example_path_environment(&flox, Some(&remote_uri));

        let env_metadata = check_environment_metadata(&flox, &env).unwrap();
        let package_metadata = check_package_metadata(
            Some(&mock_base_catalog_url()),
            env_metadata.toplevel_catalog_ref.as_ref(),
            EXAMPLE_MANIFEST_PACKAGE_TARGET.clone(),
        )
        .unwrap();

        let build_metadata = check_build_metadata(
            &flox,
            env_metadata.toplevel_catalog_ref.as_ref().unwrap(),
            CatalogFlakeFetcher::Git,
            None,
            &env_metadata,
            &package_metadata.package,
            None,
        )
        .unwrap();

        let config = ClientSideCatalogStoreConfig::MetadataOnly;

        let result = config
            .maybe_upload_artifacts(&build_metadata.outputs, None)
            .expect("metadata-only narinfo collection should succeed");

        // MetadataOnly should return Some((narinfos, source_url))
        let (narinfos, source_url) = result.expect("narinfos should be Some for metadata-only");

        // The source URL should be "daemon://" for metadata-only
        assert_eq!(
            source_url, "daemon://",
            "MetadataOnly should report 'daemon://' as narinfos source"
        );

        // Should contain at least the build output store path
        assert!(
            !narinfos.is_empty(),
            "Expected narinfos to be non-empty for metadata-only"
        );

        // The build output's store path should be in the narinfos
        for output in build_metadata.outputs.iter() {
            assert!(
                narinfos.contains_key(&output.store_path),
                "Expected narinfos to contain build output store path: {}",
                output.store_path
            );
        }

        // With --recursive, there should be more entries than just the
        // build outputs (transitive dependencies)
        assert!(
            narinfos.len() > build_metadata.outputs.len(),
            "Expected recursive narinfos to include transitive dependencies, \
             got {} entries for {} outputs",
            narinfos.len(),
            build_metadata.outputs.len()
        );
    }

    #[test]
    fn metadata_only_returns_daemon_source_url() {
        let config = ClientSideCatalogStoreConfig::MetadataOnly;
        // MetadataOnly with no build outputs returns None (no narinfos to collect)
        let result = config.maybe_upload_artifacts(&[], None).unwrap();
        assert!(result.is_none(), "empty outputs should return None");

        // With actual outputs we cannot test in a unit test (requires nix store),
        // but the source URL is verified in
        // metadata_only_collects_narinfos_from_local_store below.
    }

    #[test]
    fn null_store_returns_no_narinfos() {
        let config = ClientSideCatalogStoreConfig::Null;
        let result = config
            .maybe_upload_artifacts(
                &[PackageOutput {
                    name: "out".to_string(),
                    store_path: "/nix/store/fake-path".to_string(),
                }],
                None,
            )
            .unwrap();
        assert!(result.is_none(), "Null store should return None");
    }

    /// MetadataOnly must propagate narinfo collection failures rather than
    /// silently submitting without NAR info and leaving the catalog entry
    /// incomplete.
    #[test]
    fn metadata_only_propagates_narinfo_error() {
        let config = ClientSideCatalogStoreConfig::MetadataOnly;
        // A store path that does not exist in the local daemon store will cause
        // get_build_output_nar_infos to fail. The error must surface to the
        // caller instead of being swallowed.
        let result = config.maybe_upload_artifacts(
            &[PackageOutput {
                name: "out".to_string(),
                store_path: "/nix/store/AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA-nonexistent".to_string(),
            }],
            None,
        );
        assert!(
            result.is_err(),
            "MetadataOnly should return Err when narinfo collection fails, got: {:?}",
            result
        );
    }

    /// Store path of the fixed-output derivation used in publish mock tests.
    ///
    /// This is a content-addressed, empty-closure derivation (`echo cli128 > $out`)
    /// with a content hash of sha256-bu6MtKc2APyhK/ltUbl1StrFDn2ZfBHWnbtm3whPSn8=
    /// built in flat-output mode. Because fixed-output derivations are addressed
    /// by their content hash rather than by their inputs, the store path is
    /// byte-stable across machines and nixpkgs revisions. It has no references,
    /// so `nix path-info --recursive` on it returns exactly one entry.
    ///
    /// The path must exist in the local Nix store for both replay and recording:
    /// replay-mode publish collects narinfos via `nix path-info` locally (this
    /// is not an HTTP exchange and is not covered by mock recordings). The dev
    /// shell realises the derivation and exports the path as
    /// `FLOX_TEST_FIXED_STORE_PATH`, so it is already present for anyone
    /// running the tests the supported way.
    const FIXED_TEST_STORE_PATH: &str =
        "/nix/store/xfigz788kjqvyyxdnyvycs0bfc6cdjp3-cli-128-fixed-empty";

    /// Check that the store path the dev shell provides is the one baked into
    /// the recorded mock bodies.
    ///
    /// This guards against the two ways the dev shell and the recordings can
    /// drift apart: the derivation changing without the mocks being
    /// re-recorded, and the path having been garbage collected since the shell
    /// was entered.
    fn ensure_fixed_test_store_path() {
        let from_dev_shell = std::env::var("FLOX_TEST_FIXED_STORE_PATH").expect(
            "FLOX_TEST_FIXED_STORE_PATH is not set. Run the unit tests from the dev shell.",
        );
        assert_eq!(
            from_dev_shell, FIXED_TEST_STORE_PATH,
            "the dev shell's fixed test store path differs from the one recorded in the publish mocks; \
             re-enter the dev shell, and re-record the mocks if the derivation changed"
        );
        assert!(
            std::path::Path::new(FIXED_TEST_STORE_PATH).exists(),
            "{FIXED_TEST_STORE_PATH} is missing from the local Nix store; re-enter the dev shell to realise it"
        );
    }

    /// Generate dummy CheckedBuildMetadata and CheckedEnvironmentMetadata that
    /// can be passed to publish()
    ///
    /// It is dummy in the sense that no human thought about it ;)
    fn dummy_publish_metadata(
        pkg_name: &str,
    ) -> (
        CheckedBuildMetadata,
        CheckedEnvironmentMetadata,
        PackageMetadata,
    ) {
        ensure_fixed_test_store_path();

        // A bare revision is written to this file when generating the mocks.
        let nixpkgs_rev =
            std::fs::read_to_string(UNIT_TEST_GENERATED.join("latest_dev_catalog_rev.txt"))
                .expect("failed to read catalog rev file")
                .trim()
                .to_string();
        let base_catalog_url = format!("https://github.com/flox/nixpkgs?rev={nixpkgs_rev}");
        let catalog_page_nixpkgs_https_url = BaseCatalogUrl::from(base_catalog_url);

        let build_metadata = CheckedBuildMetadata {
            name: pkg_name.to_string(),
            pname: pkg_name.to_string(),
            outputs: vec![PackageOutput {
                name: "out".to_string(),
                store_path: FIXED_TEST_STORE_PATH.to_string(),
            }]
            .into(),
            outputs_to_install: None,
            drv_path: "dummy".to_string(),
            system: PackageSystem::X8664Linux,
            version: Some("1.0.0".to_string()),
            description: Some("dummy".to_string()),
            license: None,
            broken: Some(false),
            insecure: None,
            unfree: None,
            _private: (),
        };

        let env_metadata = CheckedEnvironmentMetadata {
            lockfile: Lockfile::default(),
            repo_root_path: PathBuf::new(),
            rel_project_path: PathBuf::new(),
            rel_expression_build_base_dir: PathBuf::new(),

            toplevel_catalog_ref: Some(catalog_page_nixpkgs_https_url.clone()),
            build_repo_meta: RemoteBuildRepoMetadata {
                url: Url::parse("https://git.example.com/test/repo.git").unwrap(),
                rev: "dummy".to_string(),
                // The catalog requires a branch ref for publishes that carry
                // a closure (`direct_inputs`), which the client always sends.
                ref_: "refs/heads/main".to_string(),
                rev_count: 0,
                rev_date: "2025-01-01T12:00:00Z".parse::<DateTime<Utc>>().unwrap(),
                _private: (),
            },

            _private: (),
        };

        let package_metadata = PackageMetadata {
            base_catalog_ref: catalog_page_nixpkgs_https_url,
            package: PackageTarget::new_unchecked(pkg_name, PackageTargetKind::ManifestBuild {
                sandbox: None,
            }),
            _private: (),
        };

        (build_metadata, env_metadata, package_metadata)
    }

    #[tokio::test]
    async fn publish_errors_without_key() {
        let (mut flox, _tempdir) = flox_instance();

        set_test_auth(&mut flox, "test");
        let catalog_name = "test".to_string();

        // Don't do a build because it's slow
        let (build_metadata, env_metadata, package_metadata) = dummy_publish_metadata("mypkg1");

        let auth = NixAuth::from_flox(&flox).unwrap();
        let publish_provider = PublishProvider::new(env_metadata, package_metadata, auth);

        let mut catalog = MockClient::new();
        reset_mocks(&mut catalog, vec![
            Response::CreatePackage,
            Response::Publish(PublishResponse {
                ingress_uri: Some("https://example.com".to_string()),
                ingress_auth: None,
                catalog_store_config: CatalogStoreConfig::NixCopy(CatalogStoreConfigNixCopy {
                    ingress_uri: "https://example.com".to_string(),
                    egress_uri: "https://example.com".to_string(),
                    store_type: "nix-copy".to_string(),
                }),
            }),
        ]);

        let package_created = publish_provider
            .create_package_and_possibly_user_catalog(&catalog, &catalog_name)
            .await
            .unwrap();

        let result = publish_provider
            .publish(
                &catalog,
                &catalog_name,
                package_created,
                &build_metadata,
                &PackageClosure::default(),
                None,
                false,
                None,
                LineageOverride::Refuse,
                async |_| Ok(false),
            )
            .await;

        let err = result.unwrap_err();
        assert_eq!(
            err.to_string(),
            indoc! { "
                A signing key is required to upload artifacts.

                You can supply a signing key by either:
                - Providing a path to a key with the '--signing-private-key' option.
                - Setting it in the config via 'flox config --set publish.signing_private_key <path>'

                Or you can publish without uploading artifacts via the '--metadata-only' option.
            " }
            .to_string()
        );
    }

    // TODO: Replace with readable/writable mocks from fixture file.
    // publish() passes the error details from the server through
    // #[tokio::test]
    // async fn publish_passes_error_details_through() {
    //     let (mut flox, _tempdir) = flox_instance();
    //     let server = MockServer::start();

    //     let token = create_test_token("test");
    //     let catalog_name = token.handle().to_string();
    //     flox.floxhub_token = Some(token.clone());

    //     // Don't do a build because it's slow
    //     let (build_metadata, env_metadata) = dummy_publish_metadata();
    //     let package_name = &env_metadata.package;
    //     let original_url = &env_metadata.build_repo_ref.url;

    //     let packages_mock = server
    //         .create_catalog_package_api_v1_catalog_catalogs_catalog_name_packages_post(
    //             |when, then| {
    //                 when.catalog_name(&str_to_catalog_name(&catalog_name).unwrap())
    //                     .name(&Name::from_str(package_name).unwrap());
    //                 then.ok(&UserPackage {
    //                     catalog: catalog_name.clone(),
    //                     name: package_name.clone(),
    //                     original_url: Some(original_url.clone()),
    //                 });
    //             },
    //         );

    //     let publish_mock = server.publish_request_api_v1_catalog_catalogs_catalog_name_packages_package_name_publish_info_post(|when, then| {
    //         when.catalog_name(&str_to_catalog_name(&catalog_name).unwrap())
    //             .package_name(&str_to_package_name(package_name).unwrap());
    //         then.unprocessable_entity(&ErrorResponse { detail: "Some\nlong\nresponse\nfrom\nthe\nserver".to_string() });
    //     });

    //     let client = Client::Catalog(FloxhubClient::new(FloxhubClientConfig {
    //         catalog_url: server.base_url(),
    //         floxhub_token: Some(token.secret().to_string()),
    //         extra_headers: Default::default(),
    //     }));

    //     let auth = NixAuth::from_flox(&flox).unwrap();
    //     let publish_provider = PublishProvider::new(env_metadata, build_metadata, auth);

    //     // We should error even if metadata_only is true
    //     let result = publish_provider
    //         .publish(&client, &catalog_name, None, true)
    //         .await;

    //     packages_mock.assert();
    //     publish_mock.assert();

    //     let err = result.unwrap_err();
    //     assert_eq!(
    //         err.to_string(),
    //         indoc! {"
    //             422 Unprocessable Entity: Some
    //             long
    //             response
    //             from
    //             the
    //             server"}
    //         .to_string()
    //     );
    // }

    #[tokio::test]
    async fn upload_to_local_cache() {
        let (mut flox, _temp_dir_handle) = flox_instance();
        let (_tempdir_handle, _remote_repo, remote_uri) = example_git_remote_repo();
        let (env, _build_repo) = example_path_environment(&flox, Some(&remote_uri));

        set_test_auth(&mut flox, "test");
        let catalog_name = "test".to_string();

        let env_metadata = check_environment_metadata(&flox, &env).unwrap();
        let package_metadata = check_package_metadata(
            Some(&mock_base_catalog_url()),
            env_metadata.toplevel_catalog_ref.as_ref(),
            EXAMPLE_MANIFEST_PACKAGE_TARGET.clone(),
        )
        .unwrap();

        let build_metadata = check_build_metadata(
            &flox,
            env_metadata.toplevel_catalog_ref.as_ref().unwrap(),
            CatalogFlakeFetcher::Git,
            None,
            &env_metadata,
            &package_metadata.package,
            None,
        )
        .unwrap();

        let Credential::Auth0(Some(token)) = flox.auth_context.credential() else {
            panic!("expected an Auth0 credential");
        };
        let (_key_file, cache) = local_nix_cache(token);
        let auth = NixAuth::from_flox(&flox).unwrap();
        let publish_provider = PublishProvider::new(env_metadata, package_metadata, auth);

        // the 'cache' should be nonexistent before the publish
        let cache_url = cache.upload_url().unwrap();
        let cache_path = cache_url.to_file_path().unwrap();
        assert!(std::fs::read_dir(&cache_path).is_err());

        let mut catalog = MockClient::new();
        reset_mocks(&mut catalog, vec![
            Response::CreatePackage,
            Response::Publish(PublishResponse {
                ingress_uri: Some(cache_url.to_string()),
                ingress_auth: None,
                catalog_store_config: CatalogStoreConfig::NixCopy(CatalogStoreConfigNixCopy {
                    ingress_uri: cache_url.to_string(),
                    egress_uri: cache_url.to_string(),
                    store_type: "nix-copy".to_string(),
                }),
            }),
            Response::PublishBuild,
        ]);

        let package_created = publish_provider
            .create_package_and_possibly_user_catalog(&catalog, &catalog_name)
            .await
            .unwrap();

        publish_provider
            .publish(
                &catalog,
                &catalog_name,
                package_created,
                &build_metadata,
                &PackageClosure::default(),
                cache.local_signing_key_path(),
                false,
                None,
                LineageOverride::Refuse,
                async |_| Ok(false),
            )
            .await
            .unwrap();

        // The 'cache' should be non-empty after the publish
        let entries = std::fs::read_dir(&cache_path).unwrap();
        assert!(entries.count() != 0);
    }

    #[test]
    fn prefers_tracked_remote() {
        let remote_name = "some_remote";
        let branch_name = "some_branch";
        let (build_repo, _tempdir) = init_temp_repo(false);
        commit_file(&build_repo, "foo");
        let status = build_repo.status().unwrap();
        build_repo.create_branch(branch_name, &status.rev).unwrap();
        let remotes = create_remotes(&build_repo, &[remote_name, "other_remote"]);
        build_repo
            .push_ref(remote_name, branch_name, false)
            .unwrap();
        build_repo
            .push_ref("other_remote", branch_name, false)
            .unwrap();
        // Make this repo track the upstream `main` branch
        let mut cmd = build_repo.new_command();
        cmd.args([
            "branch",
            "--set-upstream-to",
            &format!("{}/{}", remote_name, branch_name),
        ]);
        GitCommandProvider::run_command(&mut cmd).unwrap();
        let remote_url =
            url_for_remote_containing_current_rev(&build_repo, &build_repo.status().unwrap())
                .unwrap();
        assert_eq!(remote_url, get_remote_url(&remotes, remote_name));
    }

    #[test]
    fn falls_back_to_untracked_remote() {
        let remote_name = "some_remote";
        let branch_name = "some_branch";
        let (build_repo, _tempdir) = init_temp_repo(false);
        let remotes = create_remotes(&build_repo, &[remote_name, "other_remote"]);

        // Push to a tracking remote, to mimic a freshly cloned non-fork.
        commit_file(&build_repo, "foo");
        build_repo
            .create_branch(branch_name, &build_repo.status().unwrap().rev)
            .unwrap();
        build_repo.checkout(branch_name, false).unwrap();
        build_repo
            .push_ref("other_remote", branch_name, false)
            .unwrap();
        let mut tracking_cmd = build_repo.new_command();
        tracking_cmd.args([
            "branch",
            "--set-upstream-to",
            &format!("{}/{}", "other_remote", branch_name),
        ]);
        GitCommandProvider::run_command(&mut tracking_cmd).unwrap();

        // Commit and push a new rev to a different remote, to mimic a fork.
        commit_file(&build_repo, "bar");
        build_repo
            .push_ref(remote_name, branch_name, false)
            .unwrap();

        let remote_url =
            url_for_remote_containing_current_rev(&build_repo, &build_repo.status().unwrap())
                .unwrap();
        assert_eq!(remote_url, get_remote_url(&remotes, remote_name));
    }

    #[test]
    fn prefers_upstream_to_other_remote() {
        let remote_name = "upstream";
        let branch_name = "some_branch";
        let (build_repo, _tempdir) = init_temp_repo(false);
        commit_file(&build_repo, "foo");
        let status = build_repo.status().unwrap();
        build_repo.create_branch(branch_name, &status.rev).unwrap();
        let remotes = create_remotes(&build_repo, &[remote_name, "other_remote"]);
        build_repo
            .push_ref(remote_name, branch_name, false)
            .unwrap();
        build_repo
            .push_ref("other_remote", branch_name, false)
            .unwrap();
        let remote_url =
            url_for_remote_containing_current_rev(&build_repo, &build_repo.status().unwrap())
                .unwrap();
        assert_eq!(remote_url, get_remote_url(&remotes, remote_name));
    }

    #[test]
    fn prefers_upstream_to_origin() {
        let preferred_remote_name = "upstream";
        let branch_name = "some_branch";
        let (build_repo, _tempdir) = init_temp_repo(false);
        commit_file(&build_repo, "foo");
        let status = build_repo.status().unwrap();
        build_repo.create_branch(branch_name, &status.rev).unwrap();
        let remotes = create_remotes(&build_repo, &[preferred_remote_name, "origin"]);
        build_repo
            .push_ref(preferred_remote_name, branch_name, false)
            .unwrap();
        build_repo.push_ref("origin", branch_name, false).unwrap();
        let retrieved_remote_url =
            url_for_remote_containing_current_rev(&build_repo, &build_repo.status().unwrap())
                .unwrap();
        assert_eq!(
            retrieved_remote_url,
            get_remote_url(&remotes, preferred_remote_name)
        );
    }

    #[test]
    fn prefers_origin_to_other_remote() {
        let remote_name = "origin";
        let branch_name = "some_branch";
        let (build_repo, _tempdir) = init_temp_repo(false);
        commit_file(&build_repo, "foo");
        let status = build_repo.status().unwrap();
        build_repo.create_branch(branch_name, &status.rev).unwrap();
        let remotes = create_remotes(&build_repo, &[remote_name, "other_remote"]);
        build_repo
            .push_ref(remote_name, branch_name, false)
            .unwrap();
        build_repo
            .push_ref("other_remote", branch_name, false)
            .unwrap();
        let remote_url =
            url_for_remote_containing_current_rev(&build_repo, &build_repo.status().unwrap())
                .unwrap();
        let expected_remote_url = get_remote_url(&remotes, remote_name);
        assert_eq!(remote_url, expected_remote_url);
    }

    #[test]
    fn falls_back_to_any_pushed_remote() {
        let branch_name = "some_branch";
        let (build_repo, _tempdir) = init_temp_repo(false);
        commit_file(&build_repo, "foo");
        let status = build_repo.status().unwrap();
        build_repo.create_branch(branch_name, &status.rev).unwrap();
        let remotes = create_remotes(&build_repo, &["some_remote", "other_remote"]);
        build_repo
            .push_ref("some_remote", branch_name, false)
            .unwrap();
        build_repo
            .push_ref("other_remote", branch_name, false)
            .unwrap();
        let remote_url =
            url_for_remote_containing_current_rev(&build_repo, &build_repo.status().unwrap())
                .unwrap();
        let is_some_remote = remote_url == get_remote_url(&remotes, "some_remote");
        let is_other_remote = remote_url == get_remote_url(&remotes, "other_remote");
        assert!(is_some_remote || is_other_remote);
    }

    #[test]
    fn error_when_not_pushed_to_any_remote() {
        let branch_name = "some_branch";
        let (build_repo, _tempdir) = init_temp_repo(false);
        commit_file(&build_repo, "foo");
        let status = build_repo.status().unwrap();
        build_repo.create_branch(branch_name, &status.rev).unwrap();
        create_remotes(&build_repo, &["some_remote", "other_remote"]);
        let err = url_for_remote_containing_current_rev(&build_repo, &build_repo.status().unwrap())
            .unwrap_err();
        assert_eq!(
            err.to_string(),
            build_repo_err("Current revision not found on any remote repositories.").to_string()
        )
    }

    #[test]
    fn test_get_nar_info() {
        let token = create_test_token("test");

        let (flox, _temp_dir_handle) = flox_instance();
        let auth_file = write_floxhub_netrc(
            flox.temp_dir.as_path(),
            &AuthContext::from_auth0_token(Some(token.clone())),
        )
        .unwrap();

        // The known_store_path includes `/bin/nix`.
        let store_path = {
            let mut full_path = known_store_path();
            full_path.pop(); // drop `nix`
            full_path.pop(); // drop `bin/`
            full_path
        };
        let store_path_str = store_path.to_str().unwrap();
        let narinfos =
            ClientSideCatalogStoreConfig::get_nar_info(None, store_path_str, Some(&auth_file))
                .unwrap();
        // With --recursive, narinfos contains the queried path and its
        // transitive dependencies.
        assert!(
            narinfos.contains_key(store_path_str),
            "Expected narinfos to contain the queried store path"
        );
        let narinfo = narinfos[store_path_str]
            .as_ref()
            .expect("the queried store path is valid, so its NAR info is present");
        assert!(
            narinfo.closure_size.is_some(),
            "Expected narinfo to have a closure size"
        );
        assert!(
            narinfo.nar_hash.is_some(),
            "Expected narinfo to have a nar hash"
        );
        assert!(
            narinfo.nar_size.is_some(),
            "Expected narinfo to have a nar size"
        );
        assert!(
            narinfo.references.is_some(),
            "Expected narinfo to have a references field"
        );
        // --recursive should return more entries than just the queried path
        assert!(
            narinfos.len() > 1,
            "Expected --recursive narinfo to include transitive dependencies, got {} entries",
            narinfos.len()
        );
    }

    // This test isn't really for testing publish functionality, but instead
    // for testing that we've hooked up local services correctly for generating
    // publish test mocks.
    #[tokio::test(flavor = "multi_thread")]
    async fn retrieves_base_catalog_url() {
        let (flox, _tmpdir) = flox_instance();
        let (flox, _auth) = auto_recording_catalog_client_for_authed_local_services(
            flox,
            PublishTestUser::PersonalCatalogOnly,
            "get_base_catalog_nixpkgs_url",
        );
        let _url = get_base_nixpkgs_url(&flox, Some("stable")).await.unwrap();
    }

    // This test ensures that a user's default catalog gets created inline
    // if it doesn't already exist so that individual users can publish
    // without first needing to pay and create an organization.
    #[tokio::test(flavor = "multi_thread")]
    async fn publishes_new_package_for_users_default_catalog_and_creates_catalog() {
        // Name the package after the recording so no other test can collide
        // with it in the live catalog DB.
        let recording_name = "publish_provider_publishes_package_in_users_catalog";
        let (build_meta, env_meta, pkg_meta) = dummy_publish_metadata(recording_name);
        let (flox, _tmpdir) = flox_instance();
        let (flox, auth) = auto_recording_catalog_client_for_authed_local_services(
            flox,
            PublishTestUser::PersonalCatalogOnly,
            recording_name,
        );
        let user_handle = flox
            .auth_context
            .identity(&flox.floxhub_client)
            .await
            .unwrap()
            .unwrap()
            .handle;
        let publish_provider = PublishProvider::new(env_meta, pkg_meta, auth);
        let packaged_created_guard = publish_provider
            .create_package_and_possibly_user_catalog(&flox.floxhub_client, &user_handle)
            .await
            .unwrap();
        publish_provider
            .publish(
                &flox.floxhub_client,
                &user_handle,
                packaged_created_guard,
                &build_meta,
                &PackageClosure::default(),
                None,
                // Server returns meta-only store config; narinfo collected
                // from FIXED_TEST_STORE_PATH in the local daemon store.
                false,
                None,
                LineageOverride::Refuse,
                async |_| Ok(false),
            )
            .await
            .expect("failed to do publish");
    }

    // This test ensures that a user is able to publish to a catalog other than
    // their personal catalog assuming (1) the catalog already exists, and
    // (2) they have write permissions.
    #[tokio::test(flavor = "multi_thread")]
    async fn publishes_new_package_for_org_catalog() {
        // Unique per test as above: the org catalog is a shared fixture, the
        // package inside it must not be.
        let recording_name = "publish_provider_creates_package_in_org_catalog";
        let (build_meta, env_meta, pkg_meta) = dummy_publish_metadata(recording_name);
        let (flox, _tmpdir) = flox_instance();
        let (flox, auth) = auto_recording_catalog_client_for_authed_local_services(
            flox,
            PublishTestUser::WithOrgCatalogs,
            recording_name,
        );
        let publish_provider = PublishProvider::new(env_meta, pkg_meta, auth);
        let packaged_created_guard = publish_provider
            .create_package_and_possibly_user_catalog(
                &flox.floxhub_client,
                // This catalog name matches one that the test user has r/w
                // access to as defined in _FLOXHUB_TEST_USERS.json from the floxhub repo.
                TEST_READ_WRITE_CATALOG_NAME,
            )
            .await
            .unwrap();
        publish_provider
            .publish(
                &flox.floxhub_client,
                TEST_READ_WRITE_CATALOG_NAME,
                packaged_created_guard,
                &build_meta,
                &PackageClosure::default(),
                None,
                // Server returns meta-only store config; narinfo collected
                // from FIXED_TEST_STORE_PATH in the local daemon store.
                false,
                None,
                LineageOverride::Refuse,
                async |_| Ok(false),
            )
            .await
            .expect("failed to do publish");
    }

    // The read-only catalog is configured by the `test_catalog_admin` fixture
    // user during recording setup while `test1` holds Reader-only access, so
    // the server rejects package creation with 403. The recording contains
    // exactly that exchange.
    #[tokio::test(flavor = "multi_thread")]
    async fn error_publishing_to_read_only_catalog() {
        // The 403 lands before the package reaches the catalog DB.
        let recording_name = "publish_provider_error_when_user_only_has_read_access_to_catalog";
        let (_build_meta, env_meta, pkg_meta) = dummy_publish_metadata(recording_name);
        let (flox, _tmpdir) = flox_instance();
        let (flox, auth) = auto_recording_catalog_client_for_authed_local_services(
            flox,
            PublishTestUser::WithOrgCatalogs,
            recording_name,
        );
        let publish_provider = PublishProvider::new(env_meta, pkg_meta, auth);
        let err = publish_provider
            .create_package_and_possibly_user_catalog(
                &flox.floxhub_client,
                TEST_READ_ONLY_CATALOG_NAME,
            )
            .await
            .unwrap_err();
        assert!(
            matches!(err, PublishError::CatalogError(_)),
            "expected CatalogError for 403 rejection, got: {err}"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn repeat_publish_succeeds() {
        // This test is ensuring that you can publish a package with the same
        // metadata more than once. Whether that makes sense is a separate
        // concern, so this test is just identifying current behavior.
        //
        // Unique per test as above.
        let recording_name = "repeat_publish_of_existing_package_succeeds";
        let (build_meta, env_meta, pkg_meta) = dummy_publish_metadata(recording_name);
        let (flox, _tmpdir) = flox_instance();
        let (flox, auth) = auto_recording_catalog_client_for_authed_local_services(
            flox,
            PublishTestUser::WithOrgCatalogs,
            recording_name,
        );
        let publish_provider = PublishProvider::new(env_meta, pkg_meta, auth);
        let packaged_created_guard = publish_provider
            .create_package_and_possibly_user_catalog(
                &flox.floxhub_client,
                TEST_READ_WRITE_CATALOG_NAME,
            )
            .await
            .unwrap();
        publish_provider
            .publish(
                &flox.floxhub_client,
                TEST_READ_WRITE_CATALOG_NAME,
                packaged_created_guard,
                &build_meta,
                &PackageClosure::default(),
                None,
                // Server returns meta-only store config; narinfo collected
                // from FIXED_TEST_STORE_PATH in the local daemon store.
                false,
                None,
                LineageOverride::Refuse,
                async |_| Ok(false),
            )
            .await
            .expect("failed to do publish");
        publish_provider
            .publish(
                &flox.floxhub_client,
                TEST_READ_WRITE_CATALOG_NAME,
                // The guard is consumed by the publish, so we need to create
                // a new one.
                PackageCreatedGuard { _private: () },
                &build_meta,
                &PackageClosure::default(),
                None,
                // Server returns meta-only store config; narinfo collected
                // from FIXED_TEST_STORE_PATH in the local daemon store.
                false,
                None,
                LineageOverride::Refuse,
                async |_| Ok(false),
            )
            .await
            .expect("failed to do publish");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn error_publishing_nonexistent_package() {
        // This test is ensuring that you get an error if you haven't called
        // `create_package`. We have a guard that prevents this, so again this
        // test is just ensuring that we've correctly identified the current
        // behavior.
        //
        // Unique per test as above, and here the assertion depends on the
        // package not existing yet.
        let recording_name = "error_from_publish_provider_when_publishing_package_not_yet_created";
        let (build_meta, env_meta, pkg_meta) = dummy_publish_metadata(recording_name);
        let (flox, _tmpdir) = flox_instance();
        let (flox, auth) = auto_recording_catalog_client_for_authed_local_services(
            flox,
            PublishTestUser::WithOrgCatalogs,
            recording_name,
        );
        let user_handle = flox
            .auth_context
            .identity(&flox.floxhub_client)
            .await
            .unwrap()
            .unwrap()
            .handle;
        let publish_provider = PublishProvider::new(env_meta, pkg_meta, auth);
        let err = publish_provider
            .publish(
                &flox.floxhub_client,
                &user_handle,
                PackageCreatedGuard { _private: () },
                &build_meta,
                &PackageClosure::default(),
                None,
                // Server returns meta-only store config; narinfo collected
                // from FIXED_TEST_STORE_PATH in the local daemon store.
                false,
                None,
                LineageOverride::Refuse,
                async |_| Ok(false),
            )
            .await
            .unwrap_err();
        // A stale recording also fails with a 404, but with no `detail` body,
        // so only the message proves the package was reported missing.
        assert!(
            matches!(err, PublishError::CatalogError(_)),
            "expected CatalogError, got: {err}"
        );
        assert_eq!(
            err.to_string(),
            format!(
                "404 Not Found: The package with name {recording_name} in catalog {user_handle} was not found"
            )
        );
    }

    // ---- published remote URL ----

    /// Fails GitHub's token checksum, so no scanner mistakes it for live.
    const FAKE_TOKEN: &str = "ghs_EXAMPLEnotarealtoken0000000000000";

    /// Whole serialized URL, so a mangled path cannot hide behind a passing
    /// component check.
    fn published(raw: &str) -> String {
        parse_publishable_remote_url(raw, "origin")
            .unwrap_or_else(|e| panic!("refused {raw}: {e}"))
            .to_string()
    }

    /// The message shown when the parser will not accept a remote at all.
    fn refused(raw: &str) -> String {
        match parse_publishable_remote_url(raw, "origin") {
            Ok(url) => panic!("expected {raw} to be refused, got {url}"),
            Err(err) => err.to_string(),
        }
    }

    #[test]
    fn publish_url_drops_user_and_password() {
        let raw = format!("https://x-access-token:{FAKE_TOKEN}@github.com/floxy/myrepo");

        assert_eq!(published(&raw), "https://github.com/floxy/myrepo");
    }

    #[test]
    fn publish_url_drops_a_username_with_no_password() {
        let raw = format!("https://{FAKE_TOKEN}@github.com/floxy/myrepo");

        assert_eq!(published(&raw), "https://github.com/floxy/myrepo");
    }

    #[test]
    fn publish_url_keeps_the_ssh_login() {
        // The URL does not clone without it.
        assert_eq!(
            published("git@github.com:floxy/myrepo.git"),
            "ssh://git@github.com/floxy/myrepo.git"
        );
    }

    #[test]
    fn publish_url_retains_any_ssh_username() {
        // scp syntax normalizes to scheme ssh, so any username in that
        // position is kept; a login and a token look the same there.
        let raw = format!("{FAKE_TOKEN}@github.com:org/repo.git");

        assert_eq!(
            published(&raw),
            format!("ssh://{FAKE_TOKEN}@github.com/org/repo.git")
        );
    }

    #[test]
    fn publish_url_drops_userinfo_from_http_like_schemes() {
        // `git remote get-url` returns whatever is in .git/config, so the
        // scheme is not limited to https.
        for (raw, expected) in [
            (
                format!("git+https://x-access-token:{FAKE_TOKEN}@github.com/floxy/myrepo"),
                "git+https://github.com/floxy/myrepo",
            ),
            (
                format!("http://x-access-token:{FAKE_TOKEN}@github.com/floxy/myrepo"),
                "http://github.com/floxy/myrepo",
            ),
        ] {
            assert_eq!(published(&raw), expected, "for {raw}");
        }
    }

    #[test]
    fn publish_url_leaves_an_at_sign_in_the_path_alone() {
        for (raw, expected) in [
            (
                "/srv/git/team@acme/repo.git",
                "file:///srv/git/team@acme/repo.git",
            ),
            (
                "file:///srv/git/team@acme/repo.git",
                "file:///srv/git/team@acme/repo.git",
            ),
            (
                "https://github.com/o/r-with@sign.git",
                "https://github.com/o/r-with@sign.git",
            ),
        ] {
            assert_eq!(published(raw), expected, "for {raw}");
        }
    }

    #[test]
    fn publish_url_leaves_a_clean_url_untouched() {
        assert_eq!(
            published("https://github.com/floxy/myrepo"),
            "https://github.com/floxy/myrepo"
        );
    }

    #[test]
    fn publish_url_accepts_a_local_file_remote() {
        // The test harness uses file:// remotes throughout.
        assert_eq!(published("file:///home/me/repo"), "file:///home/me/repo");
    }

    #[test]
    fn publish_url_preserves_scheme_host_port_and_path() {
        // The doubled segment comes from the URL parser and predates this
        // change; pinned so a future change to normalization is visible.
        assert_eq!(
            published("https://git.example.com:8443/o/r"),
            "https://git.example.com:8443//o/r"
        );
    }

    #[test]
    fn publish_url_still_carries_userinfo_for_shapes_the_parser_mangles() {
        // These shapes still ship the credential: the parser moves it into the
        // path or drops the host, out of the setters' reach. Expected values
        // are literals so a parser change fails here rather than moving both
        // sides of the comparison.
        for (raw, expected) in [
            (
                format!("git://x-access-token:{FAKE_TOKEN}@corp.example/o/r"),
                format!("git:////x-access-token:{FAKE_TOKEN}@corp.example/o/r"),
            ),
            (
                format!("hg::https://x-access-token:{FAKE_TOKEN}@bitbucket.org/o/r"),
                format!("ssh://hg/:https://x-access-token:{FAKE_TOKEN}@bitbucket.org/o/r"),
            ),
            (
                format!("codecommit::us-east-1://{FAKE_TOKEN}@myrepo"),
                format!("ssh://codecommit/:us-east-1://{FAKE_TOKEN}@myrepo"),
            ),
        ] {
            assert_eq!(published(&raw), expected, "for {raw}");
            assert!(
                published(&raw).contains(FAKE_TOKEN),
                "this test exists to pin that the token still ships: {raw}"
            );
        }
    }

    #[test]
    fn publish_url_refuses_remotes_the_parser_rejects() {
        // Pre-existing refusals, including Azure DevOps' documented PAT form.
        // Pinned so a parser that starts accepting one cannot slip it through
        // the strip untested.
        for raw in [
            format!("https://:{FAKE_TOKEN}@dev.azure.com/org/proj/_git/repo"),
            "https://user:@github.com/o/r.git".to_string(),
            "https://user%40corp:p%40ss@github.com/o/r.git".to_string(),
        ] {
            assert_eq!(
                refused(&raw),
                "The environment is in an unsupported state for publishing: \
                 Could not parse the URL for remote 'origin': Git Url must have a path",
                "for {raw}"
            );
            assert!(
                !refused(&raw).contains(FAKE_TOKEN),
                "token echoed for {raw}"
            );
        }

        let percent_encoded = "https://x-access-token:tok%2Fen@github.com/o/r";
        assert_eq!(
            refused(percent_encoded),
            "The environment is in an unsupported state for publishing: \
             Could not parse the URL for remote 'origin': Invalid port number"
        );
    }

    #[test]
    fn publish_url_refusal_names_the_remote_and_not_the_url() {
        // Echoing the URL would put the credential in the error.
        let raw = format!("https://:{FAKE_TOKEN}@dev.azure.com/org/proj/_git/repo");
        let message = parse_publishable_remote_url(&raw, "upstream")
            .unwrap_err()
            .to_string();

        assert!(message.contains("remote 'upstream'"), "{message}");
        assert!(!message.contains(FAKE_TOKEN), "{message}");
    }

    #[test]
    fn publish_url_covers_every_known_remote_shape() {
        // Exact expected output per shape. Rows that keep their userinfo are
        // the documented pass-throughs.
        for (raw, expected) in [
            (
                format!("https://x-access-token:{FAKE_TOKEN}@github.com/o/r"),
                "https://github.com/o/r".to_string(),
            ),
            (
                format!("https://{FAKE_TOKEN}@github.com/o/r"),
                "https://github.com/o/r".to_string(),
            ),
            (
                format!("http://x-access-token:{FAKE_TOKEN}@github.com/o/r"),
                "http://github.com/o/r".to_string(),
            ),
            (
                format!("git+https://x-access-token:{FAKE_TOKEN}@github.com/o/r"),
                "git+https://github.com/o/r".to_string(),
            ),
            (
                "git@github.com:o/r.git".to_string(),
                "ssh://git@github.com/o/r.git".to_string(),
            ),
            (
                "git+ssh://git@github.com/o/r.git".to_string(),
                "ssh://git@github.com/o/r.git".to_string(),
            ),
            (
                "GIT+SSH://git@github.com/o/r.git".to_string(),
                "git+ssh://git@github.com/o/r.git".to_string(),
            ),
            (
                "SSH+GIT://git@github.com/o/r.git".to_string(),
                "ssh+git://git@github.com/o/r.git".to_string(),
            ),
            // A compound ssh scheme still loses its password; only the login
            // position is kept.
            (
                format!("GIT+SSH://user:{FAKE_TOKEN}@github.com/o/r.git"),
                "git+ssh://user@github.com/o/r.git".to_string(),
            ),
            // Uppercase schemes that merely contain "ssh" are not ssh, and
            // the parser leaves them alone, so the exact match strips them.
            (
                format!("NOTSSH://user:{FAKE_TOKEN}@host/o/r"),
                "notssh://host/o/r".to_string(),
            ),
            (
                format!("SSH-TUNNEL://user:{FAKE_TOKEN}@host/o/r"),
                "ssh-tunnel://host/o/r".to_string(),
            ),
            // Lowercase, the parser folds these to `ssh` before the match runs,
            // so they keep their username under any test.
            (
                format!("notssh://{FAKE_TOKEN}@host/o/r"),
                format!("ssh://{FAKE_TOKEN}@host/o/r"),
            ),
            (
                format!("ssh-tunnel://{FAKE_TOKEN}@host/o/r"),
                format!("ssh://{FAKE_TOKEN}@host/o/r"),
            ),
            (
                format!("{FAKE_TOKEN}@github.com:o/r.git"),
                format!("ssh://{FAKE_TOKEN}@github.com/o/r.git"),
            ),
            (
                "https://github.com/o/r".to_string(),
                "https://github.com/o/r".to_string(),
            ),
            (
                "https://github.com/o/r-with@sign.git".to_string(),
                "https://github.com/o/r-with@sign.git".to_string(),
            ),
            (
                "file:///srv/git/team@acme/repo.git".to_string(),
                "file:///srv/git/team@acme/repo.git".to_string(),
            ),
            (
                "https://git.example.com:8443/o/r".to_string(),
                "https://git.example.com:8443//o/r".to_string(),
            ),
            (
                format!("https://user:{FAKE_TOKEN}@git.example.com:8443/o/r"),
                "https://git.example.com:8443//o/r".to_string(),
            ),
            // An `@` inside the password is not a second delimiter.
            (
                "https://user:tok@en@github.com/o/r".to_string(),
                "https://github.com/o/r".to_string(),
            ),
            // Gerrit needs the https username to clone; dropping it is intended.
            (
                "https://user@gerrit.example.com/a/project".to_string(),
                "https://gerrit.example.com/a/project".to_string(),
            ),
        ] {
            assert_eq!(published(&raw), expected, "for {raw}");
        }
    }

    // ---- gather_build_repo_meta error differentiation tests ----

    #[test]
    fn gather_repo_meta_no_upstream_suggests_set_upstream() {
        // A repo with a commit and a remote but no upstream tracking
        // branch should produce an error using the actual remote name.
        let (_remote_tempdir, _remote_repo, remote_uri) = example_git_remote_repo();
        let (git, _tempdir) = init_temp_repo(false);
        git.checkout("main", true).unwrap();
        commit_file(&git, "init.txt");
        git.add_remote("upstream", &remote_uri).unwrap();

        let err = gather_build_repo_meta(&git).unwrap_err();
        let msg = err.to_string();
        assert!(
            msg.contains("--set-upstream-to=upstream/main"),
            "Expected suggestion with actual remote name, got: {msg}"
        );
    }

    #[test]
    fn gather_repo_meta_no_upstream_no_remote_uses_placeholder() {
        // A repo with no remotes at all should use a placeholder in
        // the set-upstream-to suggestion.
        let (git, _tempdir) = init_temp_repo(false);
        git.checkout("main", true).unwrap();
        commit_file(&git, "init.txt");

        let err = gather_build_repo_meta(&git).unwrap_err();
        let msg = err.to_string();
        assert!(
            msg.contains("--set-upstream-to=REMOTE/main"),
            "Expected placeholder REMOTE in suggestion, got: {msg}"
        );
    }

    #[test]
    fn gather_repo_meta_revision_not_on_remote_suggests_push() {
        // When the local revision is not present on the remote, the
        // error should mention the remote/branch and suggest `git push`.
        let (_remote_tempdir, _remote_repo, remote_uri) = example_git_remote_repo();
        let (git, _tempdir) = init_temp_repo(false);
        git.checkout("main", true).unwrap();
        commit_file(&git, "first.txt");
        git.add_remote("origin", &remote_uri).unwrap();
        git.push("origin", true).unwrap();

        // Create a local commit that hasn't been pushed
        commit_file(&git, "local_only.txt");

        let err = gather_build_repo_meta(&git).unwrap_err();
        let msg = err.to_string();
        assert!(
            msg.contains("origin/main"),
            "Expected 'origin/main' in message, got: {msg}"
        );
        assert!(
            msg.contains("git push origin HEAD:main"),
            "Expected an explicit upstream branch in the push suggestion, got: {msg}"
        );
    }

    #[test]
    fn gather_repo_meta_reports_deleted_remote_branch() {
        let (git, _tempdir) = init_temp_repo(false);
        let _remotes = create_remotes(&git, &["origin"]);
        git.checkout("main", true).unwrap();
        commit_file(&git, "base.txt");
        git.push_ref("origin", "main", false).unwrap();
        GitCommandProvider::run_command(git.new_command().args(["fetch", "origin", "main"]))
            .unwrap();
        GitCommandProvider::run_command(git.new_command().args([
            "branch",
            "--set-upstream-to=origin/main",
            "main",
        ]))
        .unwrap();
        GitCommandProvider::run_command(git.new_command().args([
            "push",
            "origin",
            ":refs/heads/main",
        ]))
        .unwrap();
        let error = gather_build_repo_meta(&git).unwrap_err().to_string();
        assert!(error.contains("no longer exists"), "{error}");
        assert!(!error.contains("full history"), "{error}");
    }

    /// A clone of a remote whose `main` holds two commits, the repository that
    /// pushes to that remote, and a guard keeping their directories alive.
    fn clone_of_two_commit_remote(
        flags: &[&str],
    ) -> (
        GitCommandProvider,
        GitCommandProvider,
        Box<dyn std::any::Any>,
    ) {
        let (origin, origin_dir) = init_temp_repo(false);
        let remotes = create_remotes(&origin, &["origin"]);
        origin.checkout("main", true).unwrap();
        commit_file(&origin, "base.txt");
        commit_file(&origin, "tip.txt");
        origin.push_ref("origin", "main", false).unwrap();

        let clone_dir = tempfile::tempdir().unwrap();
        GitCommandProvider::run_command(
            test_git_options()
                .new_command()
                .arg("clone")
                .args(flags)
                .args([
                    "--branch",
                    "main",
                    &get_remote_url(&remotes, "origin"),
                    clone_dir.path().to_str().unwrap(),
                ]),
        )
        .unwrap();
        let clone = GitCommandProvider::open(clone_dir.path()).unwrap();
        (clone, origin, Box::new((origin_dir, remotes, clone_dir)))
    }

    #[test]
    fn gather_repo_meta_counts_full_history_and_refuses_a_shallow_checkout() {
        let (full, _origin, _guard) = clone_of_two_commit_remote(&[]);
        let meta = gather_build_repo_meta(&full).unwrap();
        assert_eq!(meta.rev_count, 2);

        let (shallow, _origin, _guard) = clone_of_two_commit_remote(&["--depth", "1"]);
        let shallow_file = shallow.path().join(".git/shallow");
        let before = std::fs::read_to_string(&shallow_file).unwrap();
        let err = gather_build_repo_meta(&shallow).unwrap_err().to_string();
        assert!(
            err.contains("'git fetch --unshallow origin'"),
            "unexpected message: {err}"
        );
        assert_eq!(std::fs::read_to_string(&shallow_file).unwrap(), before);
    }

    #[test]
    fn gather_repo_meta_refuses_a_remote_tip_that_was_never_fetched() {
        let (clone, origin, _guard) = clone_of_two_commit_remote(&[]);
        // The remote advances after the clone.
        commit_file(&origin, "newer.txt");
        origin.push_ref("origin", "main", false).unwrap();

        let err = gather_build_repo_meta(&clone).unwrap_err().to_string();
        assert!(err.contains("'git fetch origin main'"), "{err}");
        assert!(!clone.path().join(".git/FETCH_HEAD").exists());
    }

    #[test]
    fn mapped_git_failures_hide_tool_output_and_quote_commands() {
        const RAW: &str = "RAW-TOOL-OUTPUT";
        let bad_exit = |stderr: &str| GitCommandError::BadExit(128, RAW.into(), stderr.into());
        let cases = [
            (
                GitCommandError::ShallowRepository,
                "'git fetch --unshallow origin'",
            ),
            (
                GitCommandError::RemoteTipNotFetched {
                    remote: "origin".into(),
                    branch: "main".into(),
                },
                "'git fetch origin main'",
            ),
            (
                GitCommandError::MissingRemoteBranch {
                    remote: "origin".into(),
                    branch: "main".into(),
                },
                "no longer exists",
            ),
            (bad_exit("Permission denied (publickey)"), "'ssh-add -l'"),
            (bad_exit("fatal: unable to access"), "remote is reachable"),
        ];
        for (err, expected) in cases {
            let msg = containment_error(err, "origin", "main").to_string();
            assert!(msg.contains(expected), "{msg}");
            for raw in [RAW, "exit code", "stdout", "stderr", "Permission denied"] {
                assert!(!msg.contains(raw), "{raw:?} leaked into: {msg}");
            }
        }
    }

    #[test]
    fn not_a_branch_upstream_suggestion_uses_uppercase_placeholder() {
        let (git, _dir) = init_temp_repo(false);
        let msg = upstream_lookup_error(
            &git,
            "refs/heads/main",
            GitCommandGetOriginError::UpstreamNotABranch {
                upstream: "refs/tags/v1".into(),
            },
        )
        .to_string();
        assert!(
            msg.contains("'git branch --set-upstream-to=REMOTE/main'"),
            "{msg}"
        );
    }

    #[test]
    fn mapped_upstream_failures_hide_tool_output_and_parsed_rows() {
        const RAW: &str = "RAW-TOOL-OUTPUT";
        let (git, _dir) = init_temp_repo(false);
        let bad_exit = || GitCommandError::BadExit(128, RAW.into(), RAW.into());
        let cases = [
            GitCommandGetOriginError::AmbiguousLocalRef {
                ref_: "refs/heads/main".into(),
                rows: vec![RAW.into()],
            },
            GitCommandGetOriginError::AccessDenied(bad_exit()),
            GitCommandGetOriginError::Command(bad_exit()),
        ];
        for err in cases {
            let msg = upstream_lookup_error(&git, "refs/heads/main", err).to_string();
            for raw in [RAW, "exit code", "stdout", "stderr"] {
                assert!(!msg.contains(raw), "{raw:?} leaked into: {msg}");
            }
        }
    }

    #[test]
    fn gather_repo_meta_refuses_a_revision_only_on_a_sibling_branch() {
        let (git, _tempdir) = init_temp_repo(false);
        let _remotes = create_remotes(&git, &["origin"]);
        git.checkout("main", true).unwrap();
        commit_file(&git, "base.txt");
        let base = git.status().unwrap().rev;
        git.push_ref("origin", "main", false).unwrap();
        git.create_branch("sibling", &base).unwrap();
        git.checkout("sibling", false).unwrap();
        commit_file(&git, "sibling.txt");
        git.push_ref("origin", "sibling", false).unwrap();
        GitCommandProvider::run_command(git.new_command().args(["fetch", "origin", "main"]))
            .unwrap();
        GitCommandProvider::run_command(git.new_command().args([
            "branch",
            "--set-upstream-to=origin/main",
            "sibling",
        ]))
        .unwrap();

        let err = gather_build_repo_meta(&git).unwrap_err();
        let msg = err.to_string();
        assert!(
            msg.contains("not contained in remote branch 'origin/main'"),
            "{msg}"
        );
    }

    #[test]
    fn gather_repo_meta_dirty_repo_mentions_dirty_files() {
        // A repo with uncommitted changes should produce an error
        // about dirty tracked files.
        let (_remote_tempdir, _remote_repo, remote_uri) = example_git_remote_repo();
        let (git, _tempdir) = init_temp_repo(false);
        git.checkout("main", true).unwrap();
        commit_file(&git, "init.txt");
        git.add_remote("origin", &remote_uri).unwrap();
        git.push("origin", true).unwrap();

        // Dirty the repo by modifying a tracked file without committing
        std::fs::write(git.path().join("init.txt"), "modified").unwrap();

        let err = gather_build_repo_meta(&git).unwrap_err();
        let msg = err.to_string();
        assert!(
            msg.contains("dirty"),
            "Expected 'dirty' in message, got: {msg}"
        );
    }
    #[tokio::test]
    async fn publish_keeps_source_declarations_separate_from_the_input_closure() {
        // An empty closure must still reach the request as empty collections,
        // not as absent fields.
        for (declare_own_overrides, populated_closure) in
            [(false, true), (true, true), (false, false)]
        {
            let (mut flox, _temp_dir_handle) = flox_instance();
            let (_tempdir_handle, _remote_repo, remote_uri) = example_git_remote_repo();
            let (env, build_repo) = example_path_environment(&flox, Some(&remote_uri));

            let own_paths = if declare_own_overrides {
                vec![vec!["nested", "wheel"], vec!["zlib"]]
            } else {
                vec![]
            };
            for path in &own_paths {
                let directory = path
                    .iter()
                    .fold(env.dot_flox_path().join("pkgs"), |p, name| p.join(name));
                std::fs::create_dir_all(&directory).unwrap();
                std::fs::write(directory.join("default.nix"), "{ }: null").unwrap();
                std::fs::write(directory.join("deep-override"), "").unwrap();
            }
            if declare_own_overrides {
                build_repo
                    .add(&[&env.dot_flox_path().join("pkgs")])
                    .unwrap();
                build_repo.commit("Declare source overrides").unwrap();
                build_repo.push("origin", false).unwrap();
            }
            let closure = PackageClosure {
            direct_inputs: vec!["dep/root".to_string()],
            locked_inputs: serde_json::from_value(serde_json::json!({
                "dep/root": {
                    "attr_path": ["root"], "build_type": "nef", "catalog": "dep",
                    "inputs": ["dep/child"], "locked_inputs_hash": "sha256-root",
                    "source": {"type": "git", "url": "https://example.com/dependency",
                               "rev": "dependency-revision", "ref": "refs/heads/main", "dir": "."},
                    "deep_overrides": []
                },
                "dep/child": {
                    "attr_path": ["child"], "build_type": "nef", "catalog": "dep",
                    "inputs": [], "locked_inputs_hash": "sha256-child",
                    "source": {"type": "git", "url": "https://example.com/transitive",
                               "rev": "transitive-revision", "ref": "refs/heads/main", "dir": "."},
                    "deep_overrides": [["openssl"]]
                }
        })).unwrap(),
        };
            let closure = if populated_closure {
                closure
            } else {
                PackageClosure::default()
            };

            set_test_auth(&mut flox, "test");
            let catalog_name = "test".to_string();

            let env_metadata = check_environment_metadata(&flox, &env).unwrap();
            let package_metadata = check_package_metadata(
                Some(&mock_base_catalog_url()),
                env_metadata.toplevel_catalog_ref.as_ref(),
                EXAMPLE_MANIFEST_PACKAGE_TARGET.clone(),
            )
            .unwrap();

            let build_metadata = check_build_metadata(
                &flox,
                env_metadata.toplevel_catalog_ref.as_ref().unwrap(),
                CatalogFlakeFetcher::Git,
                None,
                &env_metadata,
                &package_metadata.package,
                None,
            )
            .unwrap();

            let auth = NixAuth::from_flox(&flox).unwrap();
            let publish_provider = PublishProvider::new(env_metadata, package_metadata, auth);

            let mut catalog = MockClient::new();
            reset_mocks(&mut catalog, vec![
                Response::CreatePackage,
                Response::Publish(PublishResponse {
                    ingress_uri: None,
                    ingress_auth: None,
                    catalog_store_config: CatalogStoreConfig::MetaOnly,
                }),
                Response::PublishBuild,
            ]);

            let package_created = publish_provider
                .create_package_and_possibly_user_catalog(&catalog, &catalog_name)
                .await
                .unwrap();
            publish_provider
                .publish(
                    &catalog,
                    &catalog_name,
                    package_created,
                    &build_metadata,
                    &closure,
                    None,
                    false,
                    None,
                    LineageOverride::Refuse,
                    async |_| Ok(false),
                )
                .await
                .expect("expected publish to succeed");

            let sent = catalog
                .last_publish_build_info
                .lock()
                .expect("couldn't acquire mock lock")
                .clone()
                .expect("publish_build was called");
            let body = serde_json::to_value(sent).unwrap();
            assert_eq!(
                (
                    body["deep_overrides"].clone(),
                    body["locked_inputs"].clone(),
                    body["direct_inputs"].clone()
                ),
                (
                    serde_json::json!(own_paths),
                    serde_json::to_value(&closure.locked_inputs).unwrap(),
                    serde_json::to_value(&closure.direct_inputs).unwrap()
                ),
            );
        }
    }
}
