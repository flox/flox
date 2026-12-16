use flox_core::floxhub::PUBLIC_FLOXHUB;
use floxhub_client::CredentialKind;
use floxhub_client::auth::Credential;
use thiserror::Error;
use url::Url;

use crate::flox::Flox;
use crate::models::floxmeta::FLOXHUB_TOKEN_ENV_VAR;
use crate::providers::git::GitCommandOptions;

#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum GitAuthError {
    #[error(
        "git endpoint '{requested_git_url}' does not belong to the configured FloxHub '{configured_floxhub_url}', whose git endpoint is '{configured_git_url}'"
    )]
    NotConfiguredFloxhub {
        requested_git_url: String,
        configured_floxhub_url: String,
        configured_git_url: String,
    },
}

/// Extension trait for applying authentication to git command options.
pub trait GitCommandOptionsExt {
    /// Apply the credential of `flox` to git requests for `git_url`.
    ///
    /// `git_url` must be the git endpoint of the FloxHub that `flox` is
    /// configured for, or of [`PUBLIC_FLOXHUB`]. Any other `git_url` is an
    /// error in every authentication mode and leaves the options unchanged.
    /// Bearer credentials use an inline helper. Kerberos delegates to git's
    /// native ccache support via `http.emptyAuth`.
    fn authenticate(&mut self, flox: &Flox, git_url: &Url) -> Result<(), GitAuthError>;
}

impl GitCommandOptionsExt for GitCommandOptions {
    fn authenticate(&mut self, flox: &Flox, git_url: &Url) -> Result<(), GitAuthError> {
        // An invocation is associated with one FloxHub, whereas `git_url` can
        // be taken from an environment's `env.json`. This check comes before
        // every credential, Kerberos included, so that no mode offers a
        // credential to a host that an environment names.
        // Compare whole URLs: a FloxHub can be served under a path prefix on
        // a host it shares with other applications, so a matching origin
        // does not identify it.
        //
        // The public FloxHub is allowed under any configuration, and receives
        // the invocation's credential whichever FloxHub issued it. A machine
        // that hosts an on-premise FloxHub depends on this: its services run
        // from an environment on the public FloxHub, with a token for the
        // public FloxHub in the environment variable, while the machine's
        // `flox.toml` can name the on-premise FloxHub. Staging and preview
        // FloxHubs are not included.
        let configured_git_url = flox.floxhub.git_url();
        if git_url != configured_git_url && git_url != PUBLIC_FLOXHUB.git_url() {
            return Err(GitAuthError::NotConfiguredFloxhub {
                requested_git_url: git_url.to_string(),
                configured_floxhub_url: flox.floxhub.base_url().to_string(),
                configured_git_url: configured_git_url.to_string(),
            });
        }
        let auth_context = &flox.auth_context;
        if let Credential::Kerberos(material) = auth_context.credential() {
            self.add_config_flag("http.emptyAuth", "true");
            match material {
                Some(_) => {
                    tracing::debug!("Kerberos mode — git auth handled natively via ccache");
                },
                None => {
                    tracing::warn!(
                        "Kerberos mode but no ticket available — git operations will likely fail; run 'kinit'"
                    );
                },
            }
            return Ok(());
        }
        let token = auth_context.token_secret().unwrap_or("");
        // The credential is loaded, so diagnostics use its actual facts.
        // For these JWT kinds, a present token is locally unauthenticated only
        // when it has expired.
        match auth_context.kind() {
            CredentialKind::Auth0 if auth_context.is_unauthenticated() => {
                tracing::debug!("FloxHub token is expired, sending for identification");
            },
            CredentialKind::Auth0 => {
                tracing::debug!("using valid FloxHub token");
            },
            CredentialKind::Bare if auth_context.is_unauthenticated() => {
                tracing::debug!("bare FloxHub token is expired, sending for identification");
            },
            CredentialKind::Bare => {
                tracing::debug!("using bare FloxHub token");
            },
            CredentialKind::PersonalAccessToken
            | CredentialKind::ServiceAccountToken
            | CredentialKind::OpaqueToken => {
                tracing::debug!(kind = ?auth_context.kind(), "using FloxHub access token");
            },
            CredentialKind::NotLoggedIn => {
                tracing::debug!("no credential available for git auth");
            },
            _ => {},
        }
        self.add_env_var(FLOXHUB_TOKEN_ENV_VAR, token);
        self.add_config_flag(
            &format!("credential.{git_url}.helper"),
            format!(
                r#"!f(){{ echo "username=oauth"; echo "password=${FLOXHUB_TOKEN_ENV_VAR}"; }}; f"#
            ),
        );
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use flox_core::floxhub::{DEFAULT_FLOXHUB_URL, Floxhub};
    use floxhub_client::KerberosMaterial;
    use floxhub_client::auth::storage::{AuthContextStorageExt, CachedFacts};
    use tempfile::TempDir;

    use super::*;
    use crate::flox::AuthContext;
    use crate::flox::test_helpers::{create_test_token, flox_instance};

    fn test_url() -> Url {
        Url::parse("https://git.floxhub.com").unwrap()
    }

    /// A [Flox] that holds `auth_context` and is configured for a FloxHub
    /// whose git endpoint is `git_url`.
    fn flox_configured_for(git_url: Url, auth_context: AuthContext) -> (Flox, TempDir) {
        let (mut flox, tempdir) = flox_instance();
        flox.floxhub = Floxhub::new(DEFAULT_FLOXHUB_URL.clone(), None, Some(git_url)).unwrap();
        flox.auth_context = auth_context;
        (flox, tempdir)
    }

    /// A [Flox] that holds `auth_context` and is configured for the FloxHub
    /// whose git endpoint is [test_url].
    fn flox_with_auth(auth_context: AuthContext) -> (Flox, TempDir) {
        flox_configured_for(test_url(), auth_context)
    }

    fn capture_logs(f: impl FnOnce()) -> String {
        let log = tempfile::NamedTempFile::new().unwrap();
        let writer = log.reopen().unwrap();
        let subscriber = tracing_subscriber::fmt()
            .without_time()
            .with_ansi(false)
            .with_target(false)
            .with_max_level(tracing::Level::DEBUG)
            .with_writer(move || writer.try_clone().unwrap())
            .finish();
        tracing::subscriber::with_default(subscriber, f);
        std::fs::read_to_string(log.path()).unwrap()
    }

    #[test]
    fn jwt_git_diagnostics_use_loaded_expiry_and_still_send_expired_tokens() {
        for (kind, expiry, expected_log) in [
            (
                CredentialKind::Auth0,
                Some(1),
                "DEBUG FloxHub token is expired, sending for identification\n",
            ),
            (
                CredentialKind::Auth0,
                Some(9999999999_i64),
                "DEBUG using valid FloxHub token\n",
            ),
            (
                CredentialKind::Bare,
                Some(1),
                "DEBUG bare FloxHub token is expired, sending for identification\n",
            ),
            (
                CredentialKind::Bare,
                Some(9999999999_i64),
                "DEBUG using bare FloxHub token\n",
            ),
            (
                CredentialKind::Bare,
                None,
                "DEBUG using bare FloxHub token\n",
            ),
        ] {
            let mut claims = serde_json::json!({});
            if let Some(expiry) = expiry {
                claims["exp"] = serde_json::json!(expiry);
            }
            if kind == CredentialKind::Auth0 {
                claims["https://flox.dev/handle"] = serde_json::json!("testuser");
            }
            let secret = jsonwebtoken::encode(
                &jsonwebtoken::Header::default(),
                &claims,
                &jsonwebtoken::EncodingKey::from_secret(b"secret"),
            )
            .unwrap();
            let resolved = AuthContext::new_from_token(Some(&secret));
            let mut recorded = resolved.cached_facts();
            // Both the kind and expiry can change before a deferred read.
            recorded.kind = if kind == CredentialKind::Auth0 {
                CredentialKind::Bare
            } else {
                CredentialKind::Auth0
            };
            recorded.expires_at =
                chrono::DateTime::from_timestamp(if expiry == Some(1) { 9999999999 } else { 1 }, 0);
            let calls = Arc::new(AtomicUsize::new(0));
            let counter = Arc::clone(&calls);
            let credential = resolved.clone();
            let deferred = AuthContext::deferred(recorded, move || {
                counter.fetch_add(1, Ordering::SeqCst);
                credential.clone()
            });
            assert_eq!(calls.load(Ordering::SeqCst), 0);

            for context in [resolved, deferred.clone(), deferred] {
                let (flox, _tempdir) = flox_with_auth(context);
                let mut options = GitCommandOptions::default();
                let logs = capture_logs(|| options.authenticate(&flox, &test_url()).unwrap());
                assert_eq!(logs, expected_log);

                let mut expected = GitCommandOptions::default();
                expected.add_env_var(FLOXHUB_TOKEN_ENV_VAR, &secret);
                expected.add_config_flag(
                    &format!("credential.{}.helper", test_url()),
                    format!(
                        r#"!f(){{ echo "username=oauth"; echo "password=${FLOXHUB_TOKEN_ENV_VAR}"; }}; f"#
                    ),
                );
                assert_eq!(options, expected);
            }
            assert_eq!(calls.load(Ordering::SeqCst), 1);
        }
    }

    #[test]
    fn kerberos_git_diagnostics_check_deferred_credentials_once_across_clones() {
        for principal in [Some("user@REALM"), None] {
            let calls = Arc::new(AtomicUsize::new(0));
            let counter = Arc::clone(&calls);
            let auth = AuthContext::deferred(
                CachedFacts {
                    kind: CredentialKind::Kerberos,
                    // Advisory facts must not decide whether a ticket exists.
                    handle: principal.is_none().then(|| "stale@REALM".to_string()),
                    ..Default::default()
                },
                move || {
                    counter.fetch_add(1, Ordering::SeqCst);
                    AuthContext::from_kerberos(principal.map(|principal| KerberosMaterial {
                        principal: principal.to_string(),
                        generate_token: Arc::new(|_| {
                            panic!("git must use native ccache authentication")
                        }),
                    }))
                },
            );
            assert_eq!(calls.load(Ordering::SeqCst), 0);

            for context in [auth.clone(), auth] {
                let (flox, _tempdir) = flox_with_auth(context);
                let mut options = GitCommandOptions::default();
                let logs = capture_logs(|| options.authenticate(&flox, &test_url()).unwrap());
                let expected_log = match principal {
                    Some(_) => "DEBUG Kerberos mode — git auth handled natively via ccache\n",
                    None => {
                        " WARN Kerberos mode but no ticket available — git operations will likely fail; run 'kinit'\n"
                    },
                };
                assert_eq!(logs, expected_log);
                assert_eq!(calls.load(Ordering::SeqCst), 1);

                let mut expected = GitCommandOptions::default();
                expected.add_config_flag("http.emptyAuth", "true");
                assert_eq!(options, expected);
            }
        }
    }

    #[test]
    fn auth0_with_token_sets_credential_helper() {
        let token = create_test_token("testuser");
        let auth = AuthContext::from_auth0_token(Some(token.clone()));
        let mut options = GitCommandOptions::default();

        let mut expected = GitCommandOptions::default();
        expected.add_env_var(FLOXHUB_TOKEN_ENV_VAR, token.secret());
        expected.add_config_flag(
            &format!("credential.{}.helper", test_url()),
            format!(
                r#"!f(){{ echo "username=oauth"; echo "password=${FLOXHUB_TOKEN_ENV_VAR}"; }}; f"#
            ),
        );

        let (flox, _tempdir) = flox_with_auth(auth);
        options.authenticate(&flox, &test_url()).unwrap();
        assert_eq!(options, expected);
    }

    #[test]
    fn auth0_without_token_sets_empty_credential_helper() {
        let auth = AuthContext::from_auth0_token(None);
        let mut options = GitCommandOptions::default();

        let mut expected = GitCommandOptions::default();
        expected.add_env_var(FLOXHUB_TOKEN_ENV_VAR, "");
        expected.add_config_flag(
            &format!("credential.{}.helper", test_url()),
            format!(
                r#"!f(){{ echo "username=oauth"; echo "password=${FLOXHUB_TOKEN_ENV_VAR}"; }}; f"#
            ),
        );

        let (flox, _tempdir) = flox_with_auth(auth);
        options.authenticate(&flox, &test_url()).unwrap();
        assert_eq!(options, expected);
    }

    #[test]
    fn pat_sets_credential_helper_with_secret() {
        let token = floxhub_client::AccessToken::new("flox_pat_secret".to_string());
        let auth = AuthContext::from_access_token(token.clone());
        let mut options = GitCommandOptions::default();

        let mut expected = GitCommandOptions::default();
        expected.add_env_var(FLOXHUB_TOKEN_ENV_VAR, token.secret());
        expected.add_config_flag(
            &format!("credential.{}.helper", test_url()),
            format!(
                r#"!f(){{ echo "username=oauth"; echo "password=${FLOXHUB_TOKEN_ENV_VAR}"; }}; f"#
            ),
        );

        let (flox, _tempdir) = flox_with_auth(auth);
        options.authenticate(&flox, &test_url()).unwrap();
        assert_eq!(options, expected);
    }

    #[test]
    fn kerberos_with_material_sets_empty_auth() {
        let auth = AuthContext::from_kerberos(Some(floxhub_client::KerberosMaterial {
            principal: "user@REALM".to_string(),
            generate_token: std::sync::Arc::new(|_| Ok("token".to_string())),
        }));
        let mut options = GitCommandOptions::default();

        let mut expected = GitCommandOptions::default();
        expected.add_config_flag("http.emptyAuth", "true");

        let (flox, _tempdir) = flox_with_auth(auth);
        options.authenticate(&flox, &test_url()).unwrap();
        assert_eq!(options, expected);
    }

    #[test]
    fn kerberos_without_material_sets_empty_auth() {
        let auth = AuthContext::from_kerberos(None);
        let mut options = GitCommandOptions::default();

        let mut expected = GitCommandOptions::default();
        expected.add_config_flag("http.emptyAuth", "true");

        let (flox, _tempdir) = flox_with_auth(auth);
        options.authenticate(&flox, &test_url()).unwrap();
        assert_eq!(options, expected);
    }

    #[test]
    fn public_floxhub_is_accepted_when_another_floxhub_is_configured() {
        let configured = Url::parse("https://floxhub.example.invalid/git").unwrap();
        let public_git_url = PUBLIC_FLOXHUB.git_url();
        let auth = AuthContext::from_access_token(floxhub_client::AccessToken::new(
            "flox_pat_secret".to_string(),
        ));
        let mut options = GitCommandOptions::default();

        let mut expected = GitCommandOptions::default();
        expected.add_env_var(FLOXHUB_TOKEN_ENV_VAR, "flox_pat_secret");
        expected.add_config_flag(
            &format!("credential.{public_git_url}.helper"),
            format!(
                r#"!f(){{ echo "username=oauth"; echo "password=${FLOXHUB_TOKEN_ENV_VAR}"; }}; f"#
            ),
        );

        let (flox, _tempdir) = flox_configured_for(configured, auth);
        options.authenticate(&flox, public_git_url).unwrap();
        assert_eq!(options, expected);
    }

    #[test]
    fn git_urls_other_than_the_configured_endpoint_are_refused() {
        let configured = Url::parse("https://shared.example.invalid/floxhub/git").unwrap();
        let jwt = AuthContext::from_auth0_token(Some(create_test_token("testuser")));
        let pat = AuthContext::from_access_token(floxhub_client::AccessToken::new(
            "flox_pat_secret".to_string(),
        ));
        let kerberos = AuthContext::from_kerberos(None);
        let logged_out = AuthContext::new_from_token(None);
        for (auth, requested) in [
            (jwt, "https://other.example.invalid/floxhub/git"),
            // Same origin as the configured endpoint, outside its path.
            (pat, "https://shared.example.invalid/other/git"),
            (kerberos, "https://other.example.invalid/floxhub/git"),
            // Hosted like the public FloxHub, but a preview deployment.
            (logged_out, "https://api.preview.flox.dev/git"),
        ] {
            let requested = Url::parse(requested).unwrap();
            let (flox, _tempdir) = flox_configured_for(configured.clone(), auth);
            let mut options = GitCommandOptions::default();

            assert_eq!(
                options.authenticate(&flox, &requested),
                Err(GitAuthError::NotConfiguredFloxhub {
                    requested_git_url: requested.to_string(),
                    configured_floxhub_url: DEFAULT_FLOXHUB_URL.to_string(),
                    configured_git_url: configured.to_string(),
                })
            );
            assert_eq!(options, GitCommandOptions::default());
        }
    }
}
