use std::fmt;
use std::io::Read;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use bpaf::Bpaf;
use chrono::offset::Utc;
use chrono::{DateTime, Duration};
use flox_config::{Config, FLOX_CONFIG_FILE, TokenStorageMode};
use flox_events::{EventKind, EventsHub};
use flox_rust_sdk::flox::{FLOX_VERSION, Flox};
use floxhub_client::{
    AuthContext,
    AuthFailure,
    CredentialKind,
    DiscoveredLoginConfig,
    discover_login_config,
};
use indoc::{formatdoc, indoc};
use oauth2::basic::{
    BasicClient,
    BasicErrorResponse,
    BasicRevocationErrorResponse,
    BasicTokenIntrospectionResponse,
    BasicTokenResponse,
};
use oauth2::{
    ClientId,
    DeviceAuthorizationUrl,
    DeviceCodeErrorResponseType,
    EndpointNotSet,
    EndpointSet,
    RequestTokenError,
    Scope,
    StandardDeviceAuthorizationResponse,
    StandardRevocableToken,
    TokenResponse,
    TokenUrl,
};
use reqwest::redirect;
use serde::Serialize;
use tracing::{debug, instrument};
use url::Url;

use crate::commands::display_command_help;
use crate::commands::general::update_config;
use crate::utils::credential_store::{CredentialSource, CredentialStores, TokenStorage};
use crate::utils::dialog::{Checkpoint, Dialog, WaitResult};
use crate::utils::message;
use crate::utils::openers::Browser;
use crate::{Exit, subcommand_metric};

#[derive(Default, Clone, Serialize)]
pub struct Credential {
    pub token: String,
    /// Wall-clock expiry derived from the token response's `expires_in`,
    /// which RFC 6749 makes optional; the token's own `exp` claim and /me
    /// are the authorities on expiry, so absence is not an error.
    pub expiry: Option<String>,
}

impl fmt::Debug for Credential {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Credential")
            .field("token", &"***")
            .field("expiry", &self.expiry)
            .finish()
    }
}

// The device flow never touches the authorization endpoint, so the client
// carries no auth URL.
type ConfiguredClient<
    HasAuthUrl = EndpointNotSet,
    HasDeviceAuthUrl = EndpointSet,
    HasIntrospectionUrl = EndpointNotSet,
    HasRevocationUrl = EndpointNotSet,
    HasTokenUrl = EndpointSet,
> = oauth2::Client<
    BasicErrorResponse,
    BasicTokenResponse,
    BasicTokenIntrospectionResponse,
    StandardRevocableToken,
    BasicRevocationErrorResponse,
    HasAuthUrl,
    HasDeviceAuthUrl,
    HasIntrospectionUrl,
    HasRevocationUrl,
    HasTokenUrl,
>;

/// Audience sent with the device-code request when the deployment serves no
/// login configuration — the value the SaaS Auth0 tenant expects, matching
/// the compiled-in endpoints used on that same path.
const FALLBACK_AUDIENCE: &str = "https://hub.flox.dev/api";

/// Where `flox auth login` runs the device grant: endpoints, client id, and
/// the audience to send (none when the deployment's document omits it).
#[derive(Debug, Clone, PartialEq)]
struct LoginConfig {
    device_auth_url: DeviceAuthorizationUrl,
    token_url: TokenUrl,
    client_id: ClientId,
    audience: Option<String>,
}

impl LoginConfig {
    fn oauth_client(&self) -> ConfiguredClient {
        BasicClient::new(self.client_id.clone())
            .set_token_uri(self.token_url.clone())
            .set_device_authorization_url(self.device_auth_url.clone())
    }
}

/// How `flox auth login` gets the user to approve the login.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LoginMode {
    /// Offer to open the browser at a prompt, which needs a terminal.
    Interactive,
    /// Print the URL and wait for the approval, which needs no terminal but
    /// does need a user. Only the caller knows whether one is there, so it
    /// has to ask for this with `--wait`.
    Wait,
}

/// Resolve each login value by precedence: an explicit `_FLOX_OAUTH_*`
/// environment override, then the deployment's discovered document, then the
/// compiled-in constants. Env vars on top preserves the debugging escape
/// hatch, at the accepted cost that a stale override silently beats a
/// correct advertisement.
///
/// The audience has no override variable: a discovered document decides it
/// (absent member means send none — Dex has no audience concept), and only
/// the no-document path sends the compiled-in Auth0 value.
fn merge_login_config(discovered: Option<DiscoveredLoginConfig>) -> Result<LoginConfig> {
    let (device_endpoint, token_endpoint, client_id, audience) = match discovered {
        Some(discovered) => (
            Some(discovered.device_authorization_endpoint.to_string()),
            Some(discovered.token_endpoint.to_string()),
            Some(discovered.client_id),
            discovered.audience,
        ),
        None => (None, None, None, Some(FALLBACK_AUDIENCE.to_string())),
    };

    let device_auth_url = DeviceAuthorizationUrl::new(
        std::env::var("_FLOX_OAUTH_DEVICE_AUTH_URL")
            .ok()
            .or(device_endpoint)
            .unwrap_or_else(|| env!("OAUTH_DEVICE_AUTH_URL").to_string()),
    )
    .context("Invalid device auth url")?;
    let token_url = TokenUrl::new(
        std::env::var("_FLOX_OAUTH_TOKEN_URL")
            .ok()
            .or(token_endpoint)
            .unwrap_or_else(|| env!("OAUTH_TOKEN_URL").to_string()),
    )
    .context("Invalid token url")?;
    let client_id = ClientId::new(
        std::env::var("_FLOX_OAUTH_CLIENT_ID")
            .ok()
            .or(client_id)
            .unwrap_or_else(|| env!("OAUTH_CLIENT_ID").to_string()),
    );

    Ok(LoginConfig {
        device_auth_url,
        token_url,
        client_id,
        audience,
    })
}

/// Run the device grant against `client`.
///
/// [LoginMode::Wait] never listens for the Enter key: the URL and code are
/// printed and polled for until the code expires. That is what lets an agent
/// run the login and relay the URL to its user, who approves it in a browser.
pub async fn authorize(
    client: ConfiguredClient,
    audience: Option<&str>,
    floxhub_url: &Url,
    mode: LoginMode,
) -> Result<Credential> {
    let http_client = reqwest::ClientBuilder::new()
        .redirect(redirect::Policy::none())
        .user_agent(format!("flox-cli/{}", &*FLOX_VERSION))
        .build()
        .expect("Failed to build OAuth HTTP client");

    let mut request = client
        .exchange_device_code()
        .add_scope(Scope::new("openid".to_string()))
        .add_scope(Scope::new("profile".to_string()))
        .add_scope(Scope::new("email".to_string()));
    // An Auth0 extension parameter; a document without the member — or a
    // Dex issuer — gets a bare RFC 8628 request.
    if let Some(audience) = audience {
        request = request.add_extra_param("audience".to_string(), audience.to_string());
    }
    let details: StandardDeviceAuthorizationResponse = request
        .request_async(&http_client)
        .await
        .context("Could not request device code")?;

    debug!("Device code details: {details:#?}");

    let opener = Browser::detect();

    let verification_uri = details
        .verification_uri_complete()
        .expect("Verification URI is always provided by the auth server")
        .secret()
        .as_str();
    let code = details.user_code().secret();

    // Start token polling — shared by both the browser and no-browser paths.
    let token_future = client.exchange_device_access_token(&details).request_async(
        &http_client,
        tokio::time::sleep,
        Some(details.expires_in()),
    );
    tokio::pin!(token_future);

    let host = floxhub_url.host_str().unwrap_or(floxhub_url.as_str());

    let token_result = match opener {
        Ok(opener) if mode == LoginMode::Interactive => {
            let message = formatdoc! {"
            Logging in to {host}
            Your one-time activation code is: {code}

            Open this URL in any browser:
            {verification_uri}

            Or press Enter to open your default browser...
            "};

            debug!(
                "Waiting for user to enter code (timeout: {}s)",
                details.expires_in().as_secs()
            );

            let enter_future = Dialog {
                message: &message,
                help_message: None,
                typed: Checkpoint,
            }
            .checkpoint_async();
            tokio::pin!(enter_future);

            // Race token polling against Enter-key listening.
            //   - Enter pressed  → open the browser, then await the token
            //   - Token received → drop enter_future (RawModeGuard cleans up)
            //   - Ctrl-C         → bail with cancellation message
            tokio::select! {
                enter_result = &mut enter_future => {
                    if enter_result == WaitResult::Interrupted {
                        bail!("Authentication canceled.");
                    }

                    let mut command = opener.to_command();
                    command.arg(verification_uri);
                    if command.spawn().is_err() {
                        message::warning(format!(
                            "Could not open browser. \
                             Please open the following URL manually: \
                             {verification_uri}"
                        ));
                    }

                    token_future.await
                },
                token_result = &mut token_future => token_result,
            }
        },
        opener => {
            if let Err(e) = opener {
                debug!("Unable to open browser: {e}");
            }

            // Say that the command keeps running: a caller that asked to
            // wait may be an agent, which otherwise can't tell a login
            // waiting for approval from a hung one.
            //
            // A rerun starts over with a new code, and approving the old code
            // doesn't log in the new run, so the caller has to pass on the
            // new URL. In the background the wait doesn't depend on what an
            // agent's harness does with a command that outlasts its time
            // limit.
            let interrupted_hint = match mode {
                LoginMode::Interactive => "",
                LoginMode::Wait => {
                    "If interrupted, run 'flox auth login --wait' in the background for a new code.\n"
                },
            };
            message::plain(formatdoc! {"
            Logging in to {host}
            Your one-time activation code is: {code}

            Open this URL in any browser to approve the login:
            {verification_uri}

            Waiting for approval. The code expires in {expiry}.
            {interrupted_hint}",
                expiry = format_minutes(details.expires_in()),
            });

            token_future.await
        },
    };

    let token = match token_result {
        Err(RequestTokenError::ServerResponse(ref r))
            if r.error() == &DeviceCodeErrorResponseType::ExpiredToken =>
        {
            bail!(expired_code_message(mode));
        },
        _ => token_result?,
    };

    Ok(Credential {
        token: token.access_token().secret().to_string(),
        expiry: token
            .expires_in()
            .map(|expires_in| calculate_expiry(expires_in.as_secs() as i64)),
    })
}

/// What to say once the code has run out without an approval.
fn expired_code_message(mode: LoginMode) -> &'static str {
    match mode {
        LoginMode::Interactive => indoc! {"
            The activation code expired before the login was approved.
            Run 'flox auth login' to get a new code."},
        // A wait that nobody answered may have had no user to answer it.
        LoginMode::Wait => indoc! {"
            The activation code expired before the login was approved.
            For CI and automation, see https://go.flox.dev/auth
            Run 'flox auth login --wait' to get a new code."},
    }
}

/// `duration` in whole minutes, rounded up, e.g. "15 minutes".
fn format_minutes(duration: std::time::Duration) -> String {
    match duration.as_secs().div_ceil(60) {
        1 => "1 minute".to_string(),
        minutes => format!("{minutes} minutes"),
    }
}

fn calculate_expiry(expires_in: i64) -> String {
    let expires_in = Duration::seconds(expires_in);
    let mut expiry: DateTime<Utc> = Utc::now();
    expiry += expires_in;
    expiry.to_rfc3339()
}

// FloxHub authentication commands
#[derive(Clone, Debug, Bpaf)]
pub enum Auth {
    /// Print help information
    #[bpaf(command, hide)]
    Help,

    /// Login to FloxHub
    #[bpaf(command)]
    Login {
        /// Read a FloxHub token from PATH instead of logging in interactively (use '-' for stdin)
        #[bpaf(long("token-file"), argument("PATH"))]
        token_file: Option<PathBuf>,
        /// Print the login URL and wait for a user to approve it in a browser, without prompting
        #[bpaf(long("wait"))]
        wait: bool,
        /// Store the token in plain text in flox.toml instead of the OS keyring
        #[bpaf(long("insecure-storage"))]
        insecure_storage: bool,
        /// With --insecure-storage, store plain text only for this login without
        /// changing the saved storage preference
        #[bpaf(long("once"))]
        once: bool,
    },

    /// Logout from FloxHub
    #[bpaf(command)]
    Logout,

    /// Print your current login status
    #[bpaf(command)]
    Status,

    /// Print your token to stdout
    #[bpaf(command)]
    Token,
}

impl Auth {
    #[instrument(name = "auth", skip_all)]
    pub async fn handle(self, config: Config, mut flox: Flox) -> Result<()> {
        subcommand_metric!("auth2");

        match self {
            Auth::Help => {
                display_command_help(Some("auth".to_string()));
                Ok(())
            },
            Auth::Login {
                token_file,
                wait,
                insecure_storage,
                once,
            } => {
                let span = tracing::info_span!("login");
                let _guard = span.enter();
                // `--once` only modulates whether `--insecure-storage` persists
                // the plain-text preference, so it is meaningless on its own.
                // Reject the combination rather than silently ignoring it
                // (mirrors '--generation' requiring '--copy' in 'flox pull').
                if once && !insecure_storage {
                    bail!("'--once' has no effect without '--insecure-storage'.");
                }
                // A token file logs in at once, with no approval to wait for.
                if wait && token_file.is_some() {
                    bail!("'--wait' has no effect with '--token-file'.");
                }
                let mode = if wait {
                    LoginMode::Wait
                } else {
                    LoginMode::Interactive
                };
                match token_file {
                    Some(path) => {
                        login_with_token_file(
                            &mut flox,
                            &path,
                            insecure_storage,
                            once,
                            config.flox.floxhub_token_storage,
                        )
                        .await?;
                    },
                    None => {
                        login_flox(
                            &mut flox,
                            mode,
                            insecure_storage,
                            once,
                            config.flox.floxhub_token_storage,
                        )
                        .await?;
                    },
                }
                Ok(())
            },
            Auth::Logout => {
                let span = tracing::info_span!("logout");
                let _guard = span.enter();
                let stores = CredentialStores::from_flox(&flox);
                let source = stores
                    .logout(&config)
                    .context("Could not remove the stored token")?;

                if source == CredentialSource::None {
                    message::warning("You are not logged in");
                    return Ok(());
                }

                match source {
                    CredentialSource::Env => message::warning(indoc! {"
                        Removed stored credentials, but 'FLOX_FLOXHUB_TOKEN' still supplies a token.
                        Unset 'FLOX_FLOXHUB_TOKEN' to complete the logout."}),
                    CredentialSource::SystemConfig => message::warning(indoc! {"
                        Removed stored credentials, but the system config still supplies a token.
                        Remove 'floxhub_token' from the system 'flox.toml' to complete the logout."}),
                    _ => message::updated("Logout successful"),
                }

                Ok(())
            },
            Auth::Status => {
                let span = tracing::info_span!("status");
                let _guard = span.enter();
                // Resolve the identity before probing the credential source.
                // The startup resolver may already have read the keyring; this
                // guard avoids an *additional* keyring read (and a possible
                // unlock prompt) during source probing when the user is not
                // logged in.
                //
                // Ask the server rather than reciting a cached answer. Nothing
                // else expires the recorded identity, so a handle renamed
                // server-side would otherwise be reported wrong indefinitely;
                // `status` exists to report the truth about a credential, and
                // it is the one command that can afford the round trip.
                let identity = flox
                    .auth_context
                    .refresh_identity(&flox.floxhub_client)
                    .await;
                match identity {
                    Ok(Some(identity)) if flox.auth_context.kind() == CredentialKind::Kerberos => {
                        message::plain(format!(
                            "You are logged in as {} on {} using Kerberos.",
                            identity.handle,
                            flox.floxhub.base_url()
                        ));
                        return Ok(());
                    },
                    Ok(Some(identity)) if identity.is_expired() => {
                        message::plain(format!(
                            "You are logged in as {} on {}",
                            identity.handle,
                            flox.floxhub.base_url()
                        ));
                        // The credential is locally expired; the server
                        // accepted it for /me, but it will be rejected for
                        // authenticated operations.
                        message::warning("Your FloxHub token is expired.");
                        return Err(Exit(1).into());
                    },
                    Ok(Some(identity)) => {
                        message::plain(format!(
                            "You are logged in as {} on {}",
                            identity.handle,
                            flox.floxhub.base_url()
                        ));
                        if let Some(expires_at) = identity.expires_at {
                            message::plain(format!("Expires at: {expires_at}."));
                        }
                    },
                    Ok(None) => {
                        message::warning(
                            "Found a FloxHub token but could not reach FloxHub to verify it.",
                        );
                        return Err(Exit(1).into());
                    },
                    Err(AuthFailure::TokenExpired) => {
                        message::warning("Your FloxHub token is expired or has been revoked.");
                        return Err(Exit(1).into());
                    },
                    Err(AuthFailure::NoKerberosTicket) => {
                        message::warning(indoc! {"
                            No valid Kerberos ticket found.
                            Run 'kinit' to authenticate."});
                        return Err(Exit(1).into());
                    },
                    Err(AuthFailure::NotLoggedIn) => {
                        message::warning("You are not currently logged in to FloxHub.");
                        return Err(Exit(1).into());
                    },
                }

                let stores = CredentialStores::from_flox(&flox);
                let source = stores.probe_source(&config);

                match source.describe_storage(&stores.plaintext_path()) {
                    // Plain text is the one storage worth warning about.
                    Some(line) if source == CredentialSource::UserConfigPlaintext => {
                        message::warning(line)
                    },
                    Some(line) => message::plain(line),
                    None => {},
                }

                if config.flox.floxhub_token_storage == TokenStorageMode::Plaintext {
                    message::plain("Token storage preference is set to plain text.");
                    // Suggest the revert only when the preference actually
                    // lives in the user's own flox.toml — 'flox config
                    // --delete' cannot remove a value supplied by the
                    // environment or the system config.
                    if user_config_sets_token_storage(&flox.config_dir) {
                        message::plain(
                            "To use the keyring again, run 'flox config --delete floxhub_token_storage'.",
                        );
                    }
                }

                Ok(())
            },
            Auth::Token => {
                let span = tracing::info_span!("token");
                let _guard = span.enter();

                // Any bearer credential prints — Auth0-shaped, bare, or
                // opaque alike. Kerberos carries no token, so it reports
                // as not logged in here.
                let Some(secret) = flox.auth_context.token_secret() else {
                    message::warning("You are not currently logged in to FloxHub.");
                    return Err(Exit(1).into());
                };

                println!("{secret}");
                Ok(())
            },
        }
    }
}

/// run the login flow
///
/// * updates the config file with the received token
/// * updates the floxhub_token field in the config struct
// TODO: `flox auth login` is currently OAuth-specific. It should be abstracted
// to handle different auth methods — for Kerberos, it should print a warning
// that login is not needed (Kerberos authentication is handled externally via
// `kinit`).
pub async fn login_flox(
    flox: &mut Flox,
    mode: LoginMode,
    insecure_storage: bool,
    once: bool,
    storage_pref: TokenStorageMode,
) -> Result<String> {
    // Without a terminal nobody can answer the prompt, and nothing says that
    // a user is there to approve the login instead: CI jobs and scripts have
    // none, and would wait until the code expires.
    if mode == LoginMode::Interactive && !Dialog::can_prompt() {
        bail!(indoc! {"
            Cannot log in interactively without a terminal.
            For CI and automation, use 'flox auth login --token-file <PATH>'.
            See https://go.flox.dev/auth
            To have a user approve the login in a browser, use 'flox auth login --wait'.
            From an agent, run it in the background, because it waits for the approval."
        });
    }

    let floxhub_url = flox.floxhub.base_url();
    let discovered = discover_login_config(floxhub_url)
        .await
        .with_context(|| format!("Could not discover the login configuration for {floxhub_url}"))?;
    let login_config = merge_login_config(discovered)?;
    debug!(?login_config, "resolved login configuration");

    let cred = authorize(
        login_config.oauth_client(),
        login_config.audience.as_deref(),
        floxhub_url,
        mode,
    )
    .await
    .context("Could not authorize via oauth")?;

    debug!("Credentials received: {cred:#?}");

    // Route by what the issuer minted: an Auth0-shaped JWT answers its
    // handle locally, a bare JWT or opaque token resolves it from /me. An
    // unresolvable identity fails the login — it exists to produce a usable
    // credential, and every handle consumer needs the same server.
    let auth_context = AuthContext::new_from_token(Some(&cred.token));
    let _ = flox.set_auth_context(auth_context.clone());
    let handle = match flox
        .auth_context
        .refresh_identity(&flox.floxhub_client)
        .await
    {
        Ok(Some(identity)) => identity.handle,
        Ok(None) => bail!(indoc! {"
            Could not reach FloxHub to verify the login.
            Try again."
        }),
        Err(_) => bail!(indoc! {"
            FloxHub rejected the login token.
            Try again."
        }),
    };

    complete_login(
        flox,
        auth_context,
        handle,
        insecure_storage,
        once,
        storage_pref,
    )
}

/// Finish a login with a fresh, validated token, shared by the interactive
/// and token-file flows: store the token in the OS keyring (falling back to
/// the plaintext config file, or forced there by `--insecure-storage`), set
/// the auth context, and report where the credential landed.
fn complete_login(
    flox: &mut Flox,
    auth_context: AuthContext,
    handle: String,
    insecure_storage: bool,
    once: bool,
    storage_pref: TokenStorageMode,
) -> Result<String> {
    // `--insecure-storage` forces plain text for this login; otherwise honor the
    // standing storage preference.
    let target = if insecure_storage {
        TokenStorageMode::Plaintext
    } else {
        storage_pref
    };

    // Store the token where `target` says: the OS keyring (with a plaintext
    // fallback and warning on keyring failure) or the plaintext config file
    // (explicit 0600).
    let stores = CredentialStores::from_flox(flox);
    let storage = stores
        .persist_login(&auth_context, target)
        .context("Could not store token")?;

    // Persist the plain-text choice as a standing preference only when
    // `--insecure-storage` is given without `--once`. `--once` stores plain text
    // this one time without changing where future tokens go, so the token is
    // re-secured to the keyring once the keyring is available again.
    // Written only after the token store succeeded: a failed login must not
    // leave a stale plaintext preference behind, which would also suppress the
    // migration that re-secures an existing plain-text token.
    if insecure_storage && !once {
        update_config(
            &flox.config_dir,
            "floxhub_token_storage",
            Some(TokenStorageMode::Plaintext),
        )
        .context("Could not save the token-storage preference")?;
    }

    let _ = flox.set_auth_context(auth_context);

    print_login_success(&handle);

    if storage == TokenStorage::Plaintext {
        let notice = CredentialSource::plaintext_notice(&stores.plaintext_path());
        // Suggest a next step only where one exists: 'flox config --delete'
        // only works when the preference is in the user's own flox.toml, and
        // the re-secure note only holds while the standing preference is
        // still the keyring.
        if target != TokenStorageMode::Plaintext {
            // The keyring was the target but storing fell back to plain text.
            message::warning(formatdoc! {"
                {notice}
                No OS keyring is available."});
        } else if user_config_sets_token_storage(&flox.config_dir) {
            message::warning(formatdoc! {"
                {notice}
                To use the keyring instead, run 'flox config --delete floxhub_token_storage'."});
        } else if storage_pref == TokenStorageMode::Keyring {
            // Reached via '--insecure-storage --once': the standing
            // preference is untouched, so the next command re-secures the
            // token to the keyring.
            message::warning(formatdoc! {"
                {notice}
                The token will be moved to the OS keyring on the next command."});
        } else {
            // Plain-text preference supplied by the environment or the system
            // config: 'flox config --delete' cannot remove it, and no
            // migration will run while it stands.
            message::warning(notice);
        }
    }

    let auth_subject = flox.auth_context.user_subject();
    if let Err(err) = EventsHub::global()
        .record_event_with_auth_subject(EventKind::CliAuthenticated {}, auth_subject.as_deref())
    {
        debug!(error = %err, "Failed to record v2 cli.authenticated event");
    }

    Ok(handle)
}

/// Whether the user's own `flox.toml` sets `floxhub_token_storage`.
///
/// The merged [Config] cannot distinguish where the preference came from, and
/// the revert suggestion in `flox auth status` is only actionable when the key
/// is in the user file: `flox config --delete` cannot remove a value supplied
/// by the environment or the system config.
fn user_config_sets_token_storage(config_dir: &Path) -> bool {
    std::fs::read_to_string(config_dir.join(FLOX_CONFIG_FILE))
        .ok()
        .and_then(|contents| contents.parse::<toml_edit::DocumentMut>().ok())
        .is_some_and(|document| document.get("floxhub_token_storage").is_some())
}

/// Print the success message shared by all login flows.
fn print_login_success(handle: &str) {
    message::updated("Authentication complete");
    message::updated(format!("Logged in as {handle}"));
}

/// Log in non-interactively with a token read from a file, or from stdin if
/// the path is `-`.
///
/// * validates the token and rejects expired (or, for a server-verified
///   token, revoked and invalid) tokens
/// * stores the token like an interactive login (OS keyring, plaintext
///   fallback, or forced plaintext via `--insecure-storage`)
/// * updates the auth context of the [Flox] instance
///
/// [AuthContext::new_from_token] routes by what the credential's claims
/// answer locally: Auth0-shaped JWTs identify themselves, bare JWTs and
/// opaque tokens resolve their identity via `/me`. No token is rejected
/// locally — validity is the server's call.
pub async fn login_with_token_file(
    flox: &mut Flox,
    token_file: &Path,
    insecure_storage: bool,
    once: bool,
    storage_pref: TokenStorageMode,
) -> Result<String> {
    let contents = if token_file == Path::new("-") {
        let mut contents = String::new();
        std::io::stdin()
            .read_to_string(&mut contents)
            .context("Could not read token from stdin.")?;
        contents
    } else {
        std::fs::read_to_string(token_file)
            .with_context(|| format!("Could not read token file {}.", token_file.display()))?
    };

    let secret = contents.trim();

    let auth_context = AuthContext::new_from_token(Some(secret));
    let _ = flox.set_auth_context(auth_context.clone());

    // Validates locally for a JWT; via /me for a personal access token,
    // where a 401 covers expired and revoked tokens alike.
    // Elsewhere an unresolvable identity degrades to the UNKNOWN handle, but
    // login exists to verify-and-store the credential — an unverifiable
    // token is a failure here, not a success. Startup may have seeded a saved
    // identity for this token, so explicitly refresh it before accepting login.
    let handle = match flox
        .auth_context
        .refresh_identity(&flox.floxhub_client)
        .await
    {
        Ok(Some(identity)) if identity.is_expired() => bail!(indoc! {"
            The provided token is expired.
            Obtain a fresh token from FloxHub and try again."
        }),
        Ok(Some(identity)) => identity.handle,
        // Login exists to verify-and-store the credential — an unknown
        // identity is a failure here, not a success.
        Ok(None) => bail!(indoc! {"
            Could not reach FloxHub to verify the token.
            Try again."
        }),
        // The server rejected the token — invalid, expired, and revoked
        // alike; nothing distinguishes them locally now that any string
        // parses as a credential.
        Err(_) => bail!(indoc! {"
            FloxHub rejected the provided token: it is invalid, expired, or revoked.
            Obtain a fresh token from FloxHub and try again."
        }),
    };

    complete_login(
        flox,
        auth_context,
        handle,
        insecure_storage,
        once,
        storage_pref,
    )
}

#[cfg(test)]
mod tests {
    use std::fs;

    use flox_config::FLOX_CONFIG_FILE;
    use flox_events::{CredentialType, EventsBuffer, EventsClient, SharedMetadataTemplate};
    use flox_rust_sdk::flox::FloxhubToken;
    use flox_rust_sdk::flox::test_helpers::{create_test_token, flox_instance};
    use flox_rust_sdk::models::floxmeta::FLOXHUB_TOKEN_ENV_VAR;
    use flox_rust_sdk::utils::logging::test_helpers::test_subscriber_message_only;
    use floxhub_client::KerberosMaterial;
    use floxhub_client::auth::Credential as AuthCredential;
    use floxhub_client::auth::storage::{
        AuthContextStorageExt,
        CachedFacts,
        credential_fingerprint,
    };
    use floxhub_client::test_helpers::{FAKE_EXPIRED_TOKEN, FAKE_TOKEN_WITH_SUB};
    use httpmock::MockServer;
    use serial_test::serial;
    use tracing::instrument::WithSubscriber;
    use uuid::Uuid;

    use super::*;

    #[tokio::test]
    async fn status_reports_kerberos_principal_without_token_storage() {
        let (mut flox, _tempdir) = flox_instance();
        flox.auth_context = AuthContext::from_kerberos(Some(KerberosMaterial {
            principal: "user@REALM".to_string(),
            generate_token: std::sync::Arc::new(|_| panic!("status only needs the principal")),
        }));
        let mut config = Config::default();
        config.flox.floxhub_token_storage = TokenStorageMode::Plaintext;
        let (subscriber, writer) = test_subscriber_message_only();

        Auth::Status
            .handle(config, flox)
            .with_subscriber(subscriber)
            .await
            .unwrap();

        assert_eq!(
            writer.to_string(),
            "You are logged in as user@REALM on https://hub.flox.dev/ using Kerberos.\n"
        );
    }

    #[test]
    fn credential_debug_redacts_token() {
        let credential = Credential {
            token: "synthetic-token".to_string(),
            expiry: Some("2026-08-13T12:00:00Z".to_string()),
        };

        assert_eq!(format!("{credential:#?}"), indoc! {r#"
                Credential {
                    token: "***",
                    expiry: Some(
                        "2026-08-13T12:00:00Z",
                    ),
                }"#});
    }

    struct EventsClientReset(Option<EventsClient>);

    impl Drop for EventsClientReset {
        fn drop(&mut self) {
            EventsHub::global().clear_client();
            if let Some(previous) = self.0.take() {
                EventsHub::global().set_client(previous);
            }
        }
    }

    /// Any test touching the global hub, including every test that completes a
    /// login, must be `#[serial(global_events_client)]` (the rule in
    /// `cli/flox-events/README.md`). Tests in other modules that record events
    /// do not all take that key, so observers count only `CliAuthenticated`
    /// events, which only this module's serialized tests record.
    fn install_events_client(flox: &Flox) -> EventsClientReset {
        let client = EventsClient::new(
            Uuid::new_v4(),
            &flox.data_dir,
            "",
            "",
            Uuid::new_v4(),
            Some("previous-subject".to_string()),
            SharedMetadataTemplate {
                credential_type: CredentialType::None,
                flox_version: "0.0.0-test".to_string(),
                os_family: None,
                os_family_release: None,
                os: None,
                os_version: None,
                os_platform_version: None,
                shell: None,
                architecture: None,
                empty_flags: vec![],
                invocation_sources: vec![],
            },
        );
        EventsClientReset(EventsHub::global().set_client(client))
    }

    /// Point the Flox instance's client at a mock `/me` server.
    fn override_client(flox: &mut Flox, server: &MockServer) {
        flox.floxhub_client = floxhub_client::FloxhubClient::new(
            floxhub_client::client::test_helpers::client_config(&server.base_url()),
        )
        .unwrap();
    }

    const OAUTH_OVERRIDE_VARS: [&str; 3] = [
        "_FLOX_OAUTH_DEVICE_AUTH_URL",
        "_FLOX_OAUTH_TOKEN_URL",
        "_FLOX_OAUTH_CLIENT_ID",
    ];

    /// Run `f` with every `_FLOX_OAUTH_*` override unset.
    fn without_oauth_overrides<R>(f: impl FnOnce() -> R) -> R {
        temp_env::with_vars(OAUTH_OVERRIDE_VARS.map(|var| (var, None::<&str>)), f)
    }

    fn discovered_dex_config() -> DiscoveredLoginConfig {
        DiscoveredLoginConfig {
            client_id: "floxhub-cli".to_string(),
            audience: None,
            device_authorization_endpoint: "https://floxhub.example/dex/device/code"
                .parse()
                .unwrap(),
            token_endpoint: "https://floxhub.example/dex/token".parse().unwrap(),
        }
    }

    #[test]
    fn merge_login_config_falls_back_to_compiled_constants() {
        without_oauth_overrides(|| {
            let config = merge_login_config(None).unwrap();
            assert_eq!(config, LoginConfig {
                device_auth_url: DeviceAuthorizationUrl::new(
                    env!("OAUTH_DEVICE_AUTH_URL").to_string()
                )
                .unwrap(),
                token_url: TokenUrl::new(env!("OAUTH_TOKEN_URL").to_string()).unwrap(),
                client_id: ClientId::new(env!("OAUTH_CLIENT_ID").to_string()),
                audience: Some(FALLBACK_AUDIENCE.to_string()),
            });
        });
    }

    /// A discovered document supplies every value, and its missing audience
    /// member means "send none" — not the compiled-in Auth0 audience.
    #[test]
    fn merge_login_config_prefers_the_discovered_document() {
        without_oauth_overrides(|| {
            let config = merge_login_config(Some(discovered_dex_config())).unwrap();
            assert_eq!(config, LoginConfig {
                device_auth_url: DeviceAuthorizationUrl::new(
                    "https://floxhub.example/dex/device/code".to_string()
                )
                .unwrap(),
                token_url: TokenUrl::new("https://floxhub.example/dex/token".to_string()).unwrap(),
                client_id: ClientId::new("floxhub-cli".to_string()),
                audience: None,
            });
        });
    }

    #[test]
    fn merge_login_config_carries_the_document_audience() {
        without_oauth_overrides(|| {
            let discovered = DiscoveredLoginConfig {
                audience: Some("https://hub.preview.example/api".to_string()),
                ..discovered_dex_config()
            };
            let config = merge_login_config(Some(discovered)).unwrap();
            assert_eq!(
                config.audience,
                Some("https://hub.preview.example/api".to_string())
            );
        });
    }

    #[test]
    fn merge_login_config_prefers_env_overrides_over_the_document() {
        temp_env::with_vars(
            [
                (
                    "_FLOX_OAUTH_DEVICE_AUTH_URL",
                    Some("https://override.example/device"),
                ),
                (
                    "_FLOX_OAUTH_TOKEN_URL",
                    Some("https://override.example/token"),
                ),
                ("_FLOX_OAUTH_CLIENT_ID", Some("override-client")),
            ],
            || {
                let config = merge_login_config(Some(discovered_dex_config())).unwrap();
                assert_eq!(config, LoginConfig {
                    device_auth_url: DeviceAuthorizationUrl::new(
                        "https://override.example/device".to_string()
                    )
                    .unwrap(),
                    token_url: TokenUrl::new("https://override.example/token".to_string()).unwrap(),
                    client_id: ClientId::new("override-client".to_string()),
                    // The audience has no override variable; the document
                    // still decides it.
                    audience: None,
                });
            },
        );
    }

    /// A token-file login persists through the credential stores like an
    /// interactive one: with the OS keyring disabled it falls back to the
    /// plaintext config file rather than writing plain text unconditionally.
    #[tokio::test]
    #[serial(global_events_client)]
    async fn login_with_token_file_stores_valid_token() {
        temp_env::async_with_vars([("_FLOX_DISABLE_KEYRING", Some("true"))], async {
            let (mut flox, _temp_dir) = flox_instance();
            let token = create_test_token("test-user");
            let token_file = flox.temp_dir.join("token");
            fs::write(&token_file, format!("{}\n", token.secret())).unwrap();

            let handle = login_with_token_file(
                &mut flox,
                &token_file,
                false,
                false,
                TokenStorageMode::Keyring,
            )
            .await
            .unwrap();

            assert_eq!(handle, "test-user");
            let config_contents =
                fs::read_to_string(flox.config_dir.join(FLOX_CONFIG_FILE)).unwrap();
            let config: toml::Table = toml::from_str(&config_contents).unwrap();
            assert_eq!(
                config["floxhub_token"].as_str(),
                Some(token.secret()),
                "the config stores exactly the provided token"
            );
            let AuthCredential::Auth0(Some(stored)) = flox.auth_context.credential() else {
                panic!("expected an Auth0 auth context with a token");
            };
            assert_eq!(stored.secret(), token.secret());
        })
        .await;
    }

    #[test]
    #[serial(global_events_client)]
    fn complete_login_records_fresh_auth0_subject_and_omits_unresolved_pat_subject() {
        temp_env::with_var("_FLOX_DISABLE_KEYRING", Some("true"), || {
            let (mut flox, _temp_dir) = flox_instance();
            let _reset = install_events_client(&flox);

            complete_login(
                &mut flox,
                AuthContext::from_auth0_token(Some(
                    FloxhubToken::new(FAKE_TOKEN_WITH_SUB.to_string()).expect("token parses"),
                )),
                "test".to_string(),
                false,
                false,
                TokenStorageMode::Keyring,
            )
            .expect("Auth0 login completes");
            complete_login(
                &mut flox,
                // Identities resolved for opaque tokens are cached process-wide
                // by secret, so a secret another test resolves would supply a
                // subject here.
                AuthContext::new_from_token(Some("flox_pat_unresolved-complete-login")),
                "pat-user".to_string(),
                false,
                false,
                TokenStorageMode::Keyring,
            )
            .expect("PAT login completes");

            let buffer = EventsBuffer::read(&flox.data_dir).expect("read events");
            let recorded: Vec<_> = buffer
                .iter()
                .filter(|event| matches!(event.kind, EventKind::CliAuthenticated {}))
                .map(|event| (event.auth_subject.as_deref(), &event.kind))
                .collect();
            assert_eq!(recorded, vec![
                (Some("github|424242"), &EventKind::CliAuthenticated {},),
                (None, &EventKind::CliAuthenticated {}),
            ]);
        });
    }

    #[tokio::test]
    #[serial(global_events_client)]
    async fn failed_login_records_no_authenticated_event() {
        let (mut flox, _temp_dir) = flox_instance();
        let _reset = install_events_client(&flox);
        let token_file = flox.temp_dir.join("token");
        fs::write(&token_file, "not-a-jwt").unwrap();

        login_with_token_file(
            &mut flox,
            &token_file,
            false,
            false,
            TokenStorageMode::Keyring,
        )
        .await
        .expect_err("malformed token fails");

        let buffer = EventsBuffer::read(&flox.data_dir).expect("read events");
        let authenticated: Vec<_> = buffer
            .iter()
            .map(|event| &event.kind)
            .filter(|kind| matches!(kind, EventKind::CliAuthenticated {}))
            .collect();
        assert_eq!(authenticated, Vec::<&EventKind>::new());
    }

    #[tokio::test]
    async fn login_with_token_file_rejects_missing_file() {
        let (mut flox, _temp_dir) = flox_instance();
        let missing = flox.temp_dir.join("nonexistent");

        let err =
            login_with_token_file(&mut flox, &missing, false, false, TokenStorageMode::Keyring)
                .await
                .unwrap_err();

        assert_eq!(
            err.to_string(),
            format!("Could not read token file {}.", missing.display())
        );
        assert!(!flox.config_dir.join(FLOX_CONFIG_FILE).exists());
    }

    /// A non-JWT token can no longer be rejected locally — it may be an
    /// issuer's opaque access token — so it is verified via /me like a PAT,
    /// and the server's rejection fails the login.
    #[tokio::test(flavor = "multi_thread")]
    async fn login_with_token_file_rejects_opaque_token_the_server_rejects() {
        let server = MockServer::start();
        server.mock(|when, then| {
            when.method(httpmock::Method::GET)
                .path("/accounts/api/v1/accounts/me");
            then.status(401);
        });

        let (mut flox, _temp_dir) = flox_instance();
        override_client(&mut flox, &server);
        let token_file = flox.temp_dir.join("token");
        fs::write(&token_file, "not-a-jwt").unwrap();

        let err = login_with_token_file(
            &mut flox,
            &token_file,
            false,
            false,
            TokenStorageMode::Keyring,
        )
        .await
        .unwrap_err();

        assert_eq!(
            err.to_string(),
            "FloxHub rejected the provided token: it is invalid, expired, or revoked.\nObtain a fresh token from FloxHub and try again."
        );
        assert!(!flox.config_dir.join(FLOX_CONFIG_FILE).exists());
    }

    #[tokio::test(flavor = "multi_thread")]
    #[serial(global_events_client)]
    async fn login_with_token_file_stores_pat_and_resolves_handle() {
        temp_env::async_with_vars([("_FLOX_DISABLE_KEYRING", Some("true"))], async {
            let server = MockServer::start();
            server.mock(|when, then| {
                when.method(httpmock::Method::GET)
                    .path("/accounts/api/v1/accounts/me")
                    .header("authorization", "bearer flox_pat_secret");
                then.status(200).json_body(serde_json::json!({
                    "user_id": "pat|1",
                    "handle": "pat-user",
                    "expires_at": null,
                }));
            });

            let (mut flox, _temp_dir) = flox_instance();
            override_client(&mut flox, &server);
            let token_file = flox.temp_dir.join("token");
            fs::write(&token_file, "flox_pat_secret\n").unwrap();

            let handle = login_with_token_file(
                &mut flox,
                &token_file,
                false,
                false,
                TokenStorageMode::Keyring,
            )
            .await
            .unwrap();

            assert_eq!(handle, "pat-user");
            let config_contents =
                fs::read_to_string(flox.config_dir.join(FLOX_CONFIG_FILE)).unwrap();
            let config: toml::Table = toml::from_str(&config_contents).unwrap();
            assert_eq!(
                config["floxhub_token"].as_str(),
                Some("flox_pat_secret"),
                "the config stores exactly the provided token"
            );
            assert_eq!(
                flox.auth_context.kind(),
                floxhub_client::CredentialKind::PersonalAccessToken
            );
        })
        .await;
    }

    #[tokio::test(flavor = "multi_thread")]
    #[serial(global_events_client)]
    async fn plaintext_logins_persist_resolved_identity() {
        temp_env::async_with_vars(
            [
                ("_FLOX_DISABLE_KEYRING", Some("true")),
                (FLOXHUB_TOKEN_ENV_VAR, None),
            ],
            async {
                for (prefix, storage_pref) in [
                    ("pat", TokenStorageMode::Plaintext),
                    ("sat", TokenStorageMode::Plaintext),
                    ("pat", TokenStorageMode::Keyring),
                    ("sat", TokenStorageMode::Keyring),
                ] {
                    let secret = format!("flox_{prefix}_plaintext-{storage_pref:?}");
                    let server = MockServer::start();
                    let request = server.mock(|when, then| {
                        when.method(httpmock::Method::GET)
                            .path("/accounts/api/v1/accounts/me")
                            .header("authorization", format!("bearer {secret}"));
                        then.status(200).json_body(serde_json::json!({
                            "user_id": "account|plaintext",
                            "handle": "plaintext-user",
                            "expires_at": null,
                        }));
                    });
                    let (mut flox, _temp_dir) = flox_instance();
                    override_client(&mut flox, &server);
                    let token_file = flox.temp_dir.join("token");
                    fs::write(&token_file, &secret).unwrap();

                    login_with_token_file(&mut flox, &token_file, false, false, storage_pref)
                        .await
                        .unwrap();

                    request.assert_calls(1);
                    let record_path = fs::read_dir(&flox.cache_dir)
                        .unwrap()
                        .map(|entry| entry.unwrap().path())
                        .find(|path| {
                            path.file_name()
                                .unwrap()
                                .to_string_lossy()
                                .starts_with("auth-state-")
                        })
                        .expect("login must persist the resolved identity");
                    let record: serde_json::Value =
                        serde_json::from_str(&fs::read_to_string(record_path).unwrap()).unwrap();
                    assert_eq!(
                        record,
                        serde_json::json!({
                            "version": 1,
                            "account": flox.floxhub.base_url().as_str(),
                            "storage": TokenStorage::Plaintext,
                            "logged_in": true,
                            "kind": flox.auth_context.kind(),
                            "requires_login": false,
                            "subject": "account|plaintext",
                            "handle": "plaintext-user",
                            "fingerprint": credential_fingerprint(&secret),
                        })
                    );
                }
            },
        )
        .await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn login_with_token_file_rejects_unverifiable_pat() {
        let server = MockServer::start();
        server.mock(|when, then| {
            when.method(httpmock::Method::GET)
                .path("/accounts/api/v1/accounts/me");
            then.status(500);
        });

        let (mut flox, _temp_dir) = flox_instance();
        override_client(&mut flox, &server);
        let token_file = flox.temp_dir.join("token");
        fs::write(&token_file, "flox_pat_unverifiable").unwrap();

        let err = login_with_token_file(
            &mut flox,
            &token_file,
            false,
            false,
            TokenStorageMode::Keyring,
        )
        .await
        .unwrap_err();

        assert_eq!(
            err.to_string(),
            "Could not reach FloxHub to verify the token.\nTry again."
        );
        assert!(!flox.config_dir.join(FLOX_CONFIG_FILE).exists());
    }

    #[tokio::test(flavor = "multi_thread")]
    #[serial(global_events_client)]
    async fn login_with_token_file_refreshes_cached_identity() {
        temp_env::async_with_vars(
            [("_FLOX_DISABLE_KEYRING", Some("true")), (FLOXHUB_TOKEN_ENV_VAR, None)],
            async {
                for (status, expected) in [
                    (401, Err("FloxHub rejected the provided token: it is invalid, expired, or revoked.\nObtain a fresh token from FloxHub and try again.".to_string())),
                    (500, Err("Could not reach FloxHub to verify the token.\nTry again.".to_string())),
                    (200, Ok("current-user".to_string())),
                ] {
                    let server = MockServer::start();
                    let request = server.mock(|when, then| {
                        when.method(httpmock::Method::GET)
                            .path("/accounts/api/v1/accounts/me");
                        then.status(status).json_body(serde_json::json!({
                            "user_id": "account|current",
                            "handle": "current-user",
                            "expires_at": null,
                        }));
                    });
                    let (mut flox, _temp_dir) = flox_instance();
                    override_client(&mut flox, &server);
                    let secret = format!("flox_pat_login-cached-identity-{status}");
                    let context = AuthContext::new_from_token(Some(&secret));
                    // Configured tokens are seeded from disk during startup,
                    // before the login command creates its own auth context.
                    context.seed_from(&CachedFacts {
                        handle: Some("cached-user".into()),
                        subject: Some("account|cached".into()),
                        ..context.cached_facts()
                    });
                    flox.set_auth_context(context).unwrap();
                    let token_file = flox.temp_dir.join("token");
                    fs::write(&token_file, &secret).unwrap();

                    let result = login_with_token_file(
                        &mut flox,
                        &token_file,
                        false,
                        false,
                        TokenStorageMode::Plaintext,
                    )
                    .await
                    .map_err(|error| error.to_string());

                    assert_eq!(result, expected);
                    request.assert_calls(1);
                }
            },
        )
        .await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn login_with_token_file_rejects_revoked_pat() {
        let server = MockServer::start();
        server.mock(|when, then| {
            when.method(httpmock::Method::GET)
                .path("/accounts/api/v1/accounts/me");
            then.status(401);
        });

        let (mut flox, _temp_dir) = flox_instance();
        override_client(&mut flox, &server);
        let token_file = flox.temp_dir.join("token");
        fs::write(&token_file, "flox_pat_revoked").unwrap();

        let err = login_with_token_file(
            &mut flox,
            &token_file,
            false,
            false,
            TokenStorageMode::Keyring,
        )
        .await
        .unwrap_err();

        assert_eq!(
            err.to_string(),
            "FloxHub rejected the provided token: it is invalid, expired, or revoked.\nObtain a fresh token from FloxHub and try again."
        );
        assert!(!flox.config_dir.join(FLOX_CONFIG_FILE).exists());
    }

    #[tokio::test]
    async fn login_with_token_file_rejects_expired_token() {
        let (mut flox, _temp_dir) = flox_instance();
        let token_file = flox.temp_dir.join("token");
        fs::write(&token_file, FAKE_EXPIRED_TOKEN).unwrap();

        let err = login_with_token_file(
            &mut flox,
            &token_file,
            false,
            false,
            TokenStorageMode::Keyring,
        )
        .await
        .unwrap_err();

        assert_eq!(
            err.to_string(),
            "The provided token is expired.\nObtain a fresh token from FloxHub and try again."
        );
        assert!(!flox.config_dir.join(FLOX_CONFIG_FILE).exists());
    }
}
