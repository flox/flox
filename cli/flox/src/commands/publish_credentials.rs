use std::path::PathBuf;

use bpaf::Bpaf;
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
/// once per S3 request, and answers from the cache when it can. It is
/// program-invoked, so the startup skips the keyring and advisory messages;
/// see `FloxArgs::is_program_invoked`.
/// The FloxHub token, if any, comes from [TOKEN_ENV_VAR].
#[derive(Debug, Clone, PartialEq, Bpaf)]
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
    #[bpaf(long("floxhub-api-url"), argument("URL"))]
    floxhub_api_url: Url,

    /// Renew with a Kerberos ticket rather than a FloxHub token
    #[bpaf(long("kerberos"), switch)]
    kerberos: bool,
}

impl PublishCredentials {
    /// Print one credential set as `credential_process` JSON.
    ///
    /// Once running, it prints placeholder credentials instead of failing,
    /// a panic included, and records the failure in the directory for
    /// 'flox publish' to report. Failures in the startup before this runs
    /// are not covered. See `upload_credentials`.
    pub async fn handle(self) {
        let now = Utc::now();
        // A spawned task turns a panic into a `JoinError` instead of
        // unwinding through the command dispatch.
        let dir = self.dir.clone();
        let served = tokio::spawn(async move { self.serve(now).await })
            .await
            .unwrap_or_else(|_| Err("the credential helper panicked".to_string()));
        let json = served.unwrap_or_else(|reason| {
            record_failure(&dir, &RenewalFailure::Failed(reason));
            ProcessCredentials::placeholder_json(now)
        });
        println!("{json}");
    }

    async fn serve(&self, now: DateTime<Utc>) -> Result<String, String> {
        let credentials = serve(&self.dir, now, async || self.renew().await).await;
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
            self.floxhub_api_url
                .as_str()
                .trim_end_matches('/')
                .to_string(),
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

#[cfg(test)]
mod tests {
    use std::path::Path;

    use bpaf::Args;
    use flox_rust_sdk::providers::publish::upload_credentials::{
        RenewalCredential,
        SessionRenewal,
        UploadRenewal,
        credential_process_words,
    };
    use pretty_assertions::assert_eq;

    use super::*;
    use crate::commands::{Commands, FloxCli, InternalCommands, flox_cli};

    /// The main parser has a global `--floxhub-url` that captures a
    /// same-named flag of a subcommand, even after the subcommand, so the
    /// helper's flag is `--floxhub-api-url`. Parsing what the SDK writes
    /// fails if either side renames a flag.
    #[test]
    fn main_parser_accepts_the_words_the_sdk_writes_for_a_token() {
        let session = SessionRenewal {
            renewal: UploadRenewal {
                flox_bin: PathBuf::from("/opt/flox dir/bin/flox"),
                floxhub_api_url: Url::parse("https://api.flox.dev").unwrap(),
                credential: RenewalCredential::Token("floxhub-token".to_string()),
                runtime_dir: PathBuf::from("/run/user/1000/flox"),
            },
            catalog: "myorg".to_string(),
            package: "model".to_string(),
            issued_at: Utc::now(),
        };
        let words = credential_process_words(&session, Path::new("/run/user/1000/flox/dir"));
        let parsed = flox_cli().run_inner(Args::from(
            &words[1..].iter().map(String::as_str).collect::<Vec<_>>()[..],
        ));
        let Ok(FloxCli(args)) = parsed else {
            panic!("the main parser rejected {words:?}");
        };
        let Some(Commands::Internal(InternalCommands::PublishCredentials(helper))) = args.command
        else {
            panic!("{words:?} did not parse as publish-credentials");
        };
        assert_eq!(helper, PublishCredentials {
            dir: PathBuf::from("/run/user/1000/flox/dir"),
            catalog: "myorg".to_string(),
            package: "model".to_string(),
            floxhub_api_url: Url::parse("https://api.flox.dev/").unwrap(),
            kerberos: false,
        });
    }

    #[test]
    fn main_parser_accepts_the_words_the_sdk_writes_for_kerberos() {
        let session = SessionRenewal {
            renewal: UploadRenewal {
                flox_bin: PathBuf::from("/opt/flox dir/bin/flox"),
                floxhub_api_url: Url::parse("https://api.flox.dev").unwrap(),
                credential: RenewalCredential::Kerberos,
                runtime_dir: PathBuf::from("/run/user/1000/flox"),
            },
            catalog: "myorg".to_string(),
            package: "model".to_string(),
            issued_at: Utc::now(),
        };
        let words = credential_process_words(&session, Path::new("/run/user/1000/flox/dir"));
        let parsed = flox_cli().run_inner(Args::from(
            &words[1..].iter().map(String::as_str).collect::<Vec<_>>()[..],
        ));
        let Ok(FloxCli(args)) = parsed else {
            panic!("the main parser rejected {words:?}");
        };
        let Some(Commands::Internal(InternalCommands::PublishCredentials(helper))) = args.command
        else {
            panic!("{words:?} did not parse as publish-credentials");
        };
        assert_eq!(helper, PublishCredentials {
            dir: PathBuf::from("/run/user/1000/flox/dir"),
            catalog: "myorg".to_string(),
            package: "model".to_string(),
            floxhub_api_url: Url::parse("https://api.flox.dev/").unwrap(),
            kerberos: true,
        });
    }
}
