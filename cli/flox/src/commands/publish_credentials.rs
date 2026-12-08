use std::panic::AssertUnwindSafe;
use std::path::PathBuf;
use std::process::ExitCode;

use bpaf::{Args, Bpaf, Parser};
use chrono::{DateTime, Utc};
use flox_rust_sdk::providers::nix_auth::CatalogAuth;
use flox_rust_sdk::providers::publish::upload_credentials::{
    ProcessCredentials,
    RenewalFailure,
    TOKEN_ENV_VAR,
    record_failure,
    serve,
};
use floxhub_client::{AuthContext, CatalogClientTrait, FloxhubClientError};
use url::Url;
use uuid::Uuid;

use crate::utils::init::init_floxhub_client;

/// Serve S3 upload credentials to `nix copy` during 'flox publish'.
///
/// Runs as the `credential_process` of the AWS profile 'flox publish' writes,
/// once per S3 request, so it runs before the usual startup (telemetry,
/// keyring, update checks) and answers from the cache when it can.
/// The FloxHub token, if any, comes from [TOKEN_ENV_VAR].
#[derive(Debug, Clone, Bpaf)]
pub struct PublishCredentials {
    /// The upload credential directory 'flox publish' prepared
    #[bpaf(long("dir"), argument("DIR"))]
    dir: PathBuf,

    /// The catalog being published to
    #[bpaf(long("catalog"), argument("CATALOG"))]
    catalog: String,

    /// The package being published
    #[bpaf(long("package"), argument("PACKAGE"))]
    package: String,

    /// The FloxHub API to renew from
    #[bpaf(long("floxhub-url"), argument("URL"))]
    floxhub_url: Url,

    /// Renew with a Kerberos ticket rather than a FloxHub token
    #[bpaf(long("kerberos"), switch)]
    kerberos: bool,
}

impl PublishCredentials {
    /// The helper's arguments, when `args` invoke it.
    ///
    /// The helper is not one of flox's commands: `main` parses its
    /// arguments on their own and runs it before anything else in startup
    /// can fail and exit non-zero.
    pub fn from_args(args: Args) -> Option<Self> {
        publish_credentials()
            .to_options()
            .command("publish-credentials")
            .to_options()
            .run_inner(args)
            .ok()
    }

    /// Print one credential set as `credential_process` JSON.
    ///
    /// Always exits successfully, with placeholder credentials when anything
    /// fails, a panic included; the failure is recorded in the directory for
    /// 'flox publish' to report. See `upload_credentials`.
    pub fn run(&self) -> ExitCode {
        let now = Utc::now();
        let served = std::panic::catch_unwind(AssertUnwindSafe(|| self.serve(now)))
            .unwrap_or_else(|_| Err("the credential helper panicked".to_string()));
        let json = served.unwrap_or_else(|reason| {
            record_failure(&self.dir, &RenewalFailure::Failed(reason));
            ProcessCredentials::placeholder_json(now)
        });
        println!("{json}");
        ExitCode::SUCCESS
    }

    fn serve(&self, now: DateTime<Utc>) -> Result<String, String> {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|err| format!("could not start the credential helper: {err}"))?;
        let credentials = runtime.block_on(serve(&self.dir, now, async || self.renew().await));
        serde_json::to_string(&credentials)
            .map_err(|err| format!("could not serialize upload credentials: {err}"))
    }

    /// Ask FloxHub for a fresh upload session for the same catalog and
    /// package, authenticated the way 'flox publish' was.
    async fn renew(&self) -> Result<CatalogAuth, RenewalFailure> {
        let auth_context = if self.kerberos {
            AuthContext::new_kerberos()
        } else {
            let token = std::env::var(TOKEN_ENV_VAR)
                .ok()
                .filter(|token| !token.is_empty());
            AuthContext::new_from_token(token.as_deref())
        };
        let client = init_floxhub_client(
            self.floxhub_url.as_str().trim_end_matches('/').to_string(),
            auth_context,
            None,
            Uuid::new_v4(),
        )
        .map_err(|err| RenewalFailure::Failed(format!("{err:#}")))?;

        // The client retries transient failures itself.
        let response = client
            .publish_info(&self.catalog, &self.package)
            .await
            .map_err(renewal_failure)?;
        response.ingress_auth.ok_or_else(|| {
            RenewalFailure::Failed("FloxHub returned no upload credentials".to_string())
        })
    }
}

/// Tell a login FloxHub rejected, which only 'flox auth login' fixes, from
/// any other failure.
fn renewal_failure(err: FloxhubClientError) -> RenewalFailure {
    match &err {
        FloxhubClientError::APIError(api)
            if api.status().map(|status| status.as_u16()) == Some(401) =>
        {
            RenewalFailure::LoginRejected(err.to_string())
        },
        _ => RenewalFailure::Failed(err.to_string()),
    }
}
