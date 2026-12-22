use std::collections::HashMap;
use std::fmt::Display;
use std::num::NonZeroU8;
use std::path::{Path, PathBuf};

use anyhow::Result;
use flox_core::activate::context::AutoActivateFishMode;
use flox_core::data::environment_ref::RemoteEnvironmentRef;
use flox_core::features::Features;
use flox_core::floxhub::{DEFAULT_FLOXHUB_URL, Floxhub};
use floxhub_client::CatalogFlakeFetcher;
use glob::{MatchOptions, Pattern};
use serde::{Deserialize, Deserializer, Serialize, de};
use toml_edit::Key;
use tracing::debug;
use url::Url;
use xdg::BaseDirectories;

use crate::write::ReadWriteError;
use crate::{load, write};

/// Name of flox managed directories (config, data, cache)
pub const FLOX_DIR_NAME: &str = "flox";
pub const FLOX_CONFIG_FILE: &str = "flox.toml";

/// How many items `flox search` should show by default.
///
/// Mirrors `floxhub_client::SearchLimit`.
pub type SearchLimit = NonZeroU8;

/// Authentication mode for FloxHub.
///
/// Consumers match on this directly to build an `AuthContext` via
/// `AuthContext::new_from_token` / `AuthContext::new_kerberos`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AuthnMode {
    /// Token authentication
    Token,
    /// Kerberos authentication
    Kerberos,
}

impl Default for AuthnMode {
    /// Default authentication mode compiled into this build, set via the
    /// `FLOX_DEFAULT_AUTHN_MODE` build-time environment variable
    /// ("token" or "kerberos"; unset means "token").
    ///
    /// [`Config::effective_authn_mode`] applies explicit configuration and
    /// the hosted FloxHub's token-authentication fallback before this default.
    ///
    /// The Nix interface (`defaultAuthnMode` on `pkgs/flox-cli`) rejects
    /// invalid values before invoking Cargo; a direct Cargo build with an
    /// invalid value fails here on first use instead of silently falling
    /// back to token auth.
    fn default() -> Self {
        match option_env!("FLOX_DEFAULT_AUTHN_MODE") {
            Some("kerberos") => Self::Kerberos,
            Some("token") | None => Self::Token,
            Some(mode) => panic!("invalid FLOX_DEFAULT_AUTHN_MODE: {mode}"),
        }
    }
}

/// Where `flox auth login` stores the FloxHub token.
#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum TokenStorageMode {
    /// Store the token in the OS-native keyring (default).
    #[default]
    Keyring,
    /// Store the token in plain text in flox.toml.
    Plaintext,
}

#[derive(Clone, Debug, Deserialize, Default, Serialize)]
pub struct Config {
    /// flox configuration options
    #[serde(default, flatten)]
    pub flox: FloxConfig,

    /// Feature flags are set from config but more commonly controlled by
    /// `FLOX_FEATURES_` environment variables.
    ///
    /// Accessing from `flox_rust_sdk::flox::Flox.features` should be preferred
    /// over `Config.features` if both are available.
    #[serde(default)]
    #[deprecated(note = "Access `flox_rust_sdk::flox::Flox.features` instead")]
    pub features: Option<Features>,
}

/// Describes the Configuration for the flox library
#[derive(Clone, Debug, Deserialize, Serialize, Default)]
pub struct FloxConfig {
    /// Disable collecting and sending usage metrics
    /// Prefer `Flox.metrics_device_uuid.is_some()` if both are available.
    #[serde(default)]
    pub disable_metrics: bool,
    /// Directory where flox should store ephemeral data (default:
    /// `$XDG_CACHE_HOME/flox` e.g. `~/.cache/flox`)
    pub cache_dir: PathBuf,
    /// Directory where flox should store persistent data (default:
    /// `$XDG_DATA_HOME/flox` e.g. `~/.local/share/flox`)
    pub data_dir: PathBuf,
    /// Directory where flox should store data that's not critical but also
    /// shouldn't be able to be freely deleted like data in the cache directory.
    /// (default: `$XDG_STATE_HOME/flox` e.g. `~/.local/state/flox`)
    pub state_dir: PathBuf,
    /// Directory where flox should load its configuration file (default:
    /// `$XDG_CONFIG_HOME/flox` e.g. `~/.config/flox`)
    pub config_dir: PathBuf,

    /// Token to authenticate on FloxHub
    // Note: This does _not_ use `flox_rust_sdk::flox::FloxhubToken` because
    // parsing the token -- and thus parsing the config -- fails if the token is expired.
    // Instead parse as String (or some specialized enum to support keychains in the future)
    // and then validate the token as we build the `flox_rust_sdk::flox::Flox` instance.
    pub floxhub_token: Option<String>,

    /// How many items `flox search` should show by default
    pub search_limit: Option<SearchLimit>,

    /// Remote environments that are trusted for activation
    #[serde(default)]
    pub trusted_environments: HashMap<RemoteEnvironmentRef, EnvironmentTrust>,

    /// Validate publications on FloxHub and synchronize remote mutations.
    pub remote_sync: Option<bool>,

    /// The URL of the FloxHub instance to use
    pub floxhub_url: Option<Url>,

    /// The URL of the catalog instance to use
    // TODO: hide this as an internal switch,
    // api/catalog urls should be derived from floxhub_url.
    // Manually setting derived urls should be an internal knob (see _FLOX_FLOXHUB_GIT_URL).
    pub catalog_url: Option<Url>,

    /// Nixpkgs fetcher for build and publish: git (default), github, or gitlab.
    #[serde(default)]
    pub catalog_flake_fetcher: CatalogFlakeFetcher,

    /// Configuration for the Nix processes started by Flox.
    pub nix: Option<NixConfig>,

    /// Authentication mode for FloxHub.
    /// Unset means the consumer's compiled-in default.
    pub floxhub_authn_mode: Option<AuthnMode>,

    /// Where new FloxHub tokens are stored: the OS keyring (default) or plain
    /// text in flox.toml. Set to `plaintext` by
    /// `flox auth login --insecure-storage`; cleared with
    /// `flox config --delete floxhub_token_storage`.
    #[serde(default)]
    pub floxhub_token_storage: TokenStorageMode,

    /// Rule whether to change the shell prompt in activated environments.
    ///
    /// Deprecated in favor of set_prompt and hide_default_prompt.
    pub shell_prompt: Option<EnvironmentPromptConfig>,

    /// Set shell prompt when activating an environment
    pub set_prompt: Option<bool>,

    /// Hide environments named 'default' from the shell prompt
    pub hide_default_prompt: Option<bool>,

    /// Print notification if upgrades are available on `flox activate`.
    /// The notification message is:
    ///
    /// ```text
    /// Upgrades are available for packages in 'environment-name'.
    /// Use 'flox upgrade --dry-run' for details.
    /// ```
    ///
    /// (default: true)
    pub upgrade_notifications: Option<bool>,

    /// Print the advisory FloxHub authentication message: the login
    /// reminder shown when not logged in ("You are not logged in to
    /// FloxHub. Run 'flox auth login' to log in."). Authentication
    /// *errors* — from commands that require a login, such as 'flox push'
    /// or any command that resolves packages — are unaffected.
    ///
    /// (default: true)
    pub auth_notifications: Option<bool>,

    /// Configuration for 'flox publish'.
    pub publish: Option<PublishConfig>,

    /// Release channel to use when checking for updates to Flox.
    pub installer_channel: Option<InstallerChannel>,

    /// Flox creates a single tempdir for each process in
    /// `$FLOX_CACHE_HOME/process`.
    /// Flox will delete this tempdir upon conclusion of the process
    /// unless `keep_tempdir == true` AND verbose logs are enabled.
    pub keep_tempdir: Option<bool>,

    /// Whether to automatically activate environments.
    /// Possible values: `prompt` (default), `allowlist`, `disabled`.
    pub auto_activate: Option<AutoActivate>,

    /// Controls how the fish shell hook responds to directory changes.
    /// Possible values: `eval_on_arrow` (default), `eval_after_arrow`, `disable_arrow`.
    pub auto_activate_fish_mode: Option<AutoActivateFishMode>,

    /// Per-directory auto-activation preferences.
    ///
    /// Keys are absolute project directories (the parent of `.flox`) or
    /// shell-style glob patterns over such directories (`*` matches one path
    /// component, `**` any depth), each mapping to an explicit allow/deny
    /// decision. See [`resolve_auto_activation_preference`] for how a
    /// directory is matched against the entries.
    #[serde(default)]
    pub auto_activate_environments: HashMap<PathBuf, AutoActivationPreference>,

    /// Remembered package choices for `flox run`.
    /// Maps a command name (`vi`) to the attr-path of the package the user
    /// chose to provide it (`vim`, `python311Packages.pip`).
    ///
    /// Only selections made at the interactive disambiguation prompt are
    /// stored. A command that resolves to exactly one package is never
    /// recorded, so an absent entry means "nothing to remember", not
    /// "not yet resolved".
    #[serde(default)]
    pub run_preferences: HashMap<String, String>,

    /// Don't setup the Flox prompt hook as part of activation.
    /// This disables auto-activation as well as features like `flox deactivate`
    /// without `--print-script` (default: false)
    pub disable_hook: Option<bool>,
}

#[derive(Clone, Debug, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum EnvironmentTrust {
    Trust,
    Deny,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum EnvironmentPromptConfig {
    /// Change the shell prompt to show all active environments
    ShowAll,
    /// Do not change the shell prompt
    HideAll,
    /// Change the shell prompt to show the active environments,
    /// but omit 'default' environments
    HideDefault,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct NixConfig {
    /// Absolute cache path used when NIX_CACHE_HOME is unset.
    #[serde(default, deserialize_with = "deserialize_nix_cache_home")]
    pub cache_home: Option<PathBuf>,
}

fn deserialize_nix_cache_home<'de, D>(deserializer: D) -> Result<Option<PathBuf>, D::Error>
where
    D: Deserializer<'de>,
{
    let path = Option::<PathBuf>::deserialize(deserializer)?;
    if path.as_ref().is_some_and(|path| !path.is_absolute()) {
        return Err(de::Error::custom("nix.cache_home must be an absolute path"));
    }
    Ok(path)
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct PublishConfig {
    /// Default path of the signing key used by 'flox publish'
    pub signing_private_key: Option<PathBuf>,
}

/// Channels must match: https://downloads.flox.dev/?prefix=by-env/
#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[cfg_attr(test, derive(proptest_derive::Arbitrary))]
#[serde(rename_all = "lowercase")]
pub enum InstallerChannel {
    #[default]
    Stable,
    Nightly,
    Qa,
}

/// Whether to automatically activate environments
#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum AutoActivate {
    /// Only auto-activate environments the user has already allowed (via the
    /// prompt or `flox activate allow`). Walking past an unregistered `.flox`
    /// does nothing — no prompt.
    #[serde(alias = "allowed")]
    Allowlist,
    /// Auto-activate allowed environments, and prompt before activating an
    /// environment that has not yet been allowed or denied.
    #[default]
    Prompt,
    /// Auto-activation off entirely: never activate (not even allowed
    /// environments) and never prompt.
    Disabled,
}

/// Auto-activation preference for a specific directory
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum AutoActivationPreference {
    Allow,
    Deny,
}

/// Whether `path` contains a character that
/// [`resolve_auto_activation_preference`] reads as glob syntax in a key.
///
/// A key for such a directory would also apply to every other directory the
/// key matches as a pattern, so Flox never writes one itself.
pub fn contains_glob_character(path: &Path) -> bool {
    path.to_string_lossy().contains(['*', '?', '[', ']'])
}

/// Resolve the auto-activation preference for `path` (a canonical project
/// directory) from the `auto_activate_environments` config.
///
/// An exact key always wins. Otherwise every key is tried as a shell-style
/// glob against `path`: `*` matches exactly one path component and `**`
/// matches any depth, so `/home/me/work/*` covers the repositories directly
/// under `work` but not `work` itself or anything nested deeper. When several
/// patterns match and disagree, the result is `Deny`: auto-activation runs
/// hooks, so an ambiguous configuration must not activate. Exact keys (as
/// written by `flox activate allow`/`deny` and the consent prompt) remain the
/// way to carve out a single directory from a pattern.
///
/// Keys that aren't valid UTF-8 or don't compile as a pattern are skipped so
/// that one bad hand-edited entry can't fail every shell prompt.
pub fn resolve_auto_activation_preference(
    preferences: &HashMap<PathBuf, AutoActivationPreference>,
    path: &Path,
) -> Option<AutoActivationPreference> {
    if let Some(preference) = preferences.get(path) {
        return Some(preference.clone());
    }

    // A literal directory name containing a glob metacharacter is still
    // served by the exact lookup above; it may additionally match siblings
    // as a pattern, which is accepted rather than escaping keys on write.
    let options = MatchOptions {
        case_sensitive: true,
        require_literal_separator: true,
        require_literal_leading_dot: false,
    };
    let matching = preferences.iter().filter(|(key, _)| {
        let Some(key) = key.to_str() else {
            debug!(?key, "skipping non-UTF-8 auto_activate_environments key");
            return false;
        };
        match Pattern::new(key) {
            Ok(pattern) => pattern.matches_path_with(path, options),
            Err(err) => {
                debug!(key, %err, "skipping invalid auto_activate_environments pattern");
                false
            },
        }
    });

    matching.fold(None, |resolved, (_, preference)| {
        match (resolved, preference) {
            (_, AutoActivationPreference::Deny) | (Some(AutoActivationPreference::Deny), _) => {
                Some(AutoActivationPreference::Deny)
            },
            (_, AutoActivationPreference::Allow) => Some(AutoActivationPreference::Allow),
        }
    })
}

impl Display for InstallerChannel {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            InstallerChannel::Stable => write!(f, "stable"),
            InstallerChannel::Nightly => write!(f, "nightly"),
            InstallerChannel::Qa => write!(f, "qa"),
        }
    }
}

impl Config {
    pub fn remote_sync(&self, floxhub: &Floxhub) -> bool {
        let build_default = match option_env!("FLOX_DEFAULT_REMOTE_SYNC") {
            None => None,
            Some("true") => Some(true),
            Some("false") => Some(false),
            Some(value) => panic!("invalid FLOX_DEFAULT_REMOTE_SYNC: {value}"),
        };
        self.resolve_remote_sync(floxhub, &DEFAULT_FLOXHUB_URL, build_default)
    }

    fn resolve_remote_sync(
        &self,
        floxhub: &Floxhub,
        built_in: &Url,
        build_default: Option<bool>,
    ) -> bool {
        // A build that ships its own hub defaults to online edits at that hub.
        // Pointing a standard binary at a different URL must not enable publication.
        self.flox.remote_sync.unwrap_or_else(|| {
            !floxhub.is_hosted() && build_default.unwrap_or_else(|| floxhub.base_url() == built_in)
        })
    }

    /// The authn mode to use against `floxhub`.
    ///
    /// An explicit `floxhub_authn_mode` always wins. When it is unset, the
    /// hosted FloxHub authenticates via token (it supports nothing else);
    /// other deployments get the default compiled into this build.
    pub fn effective_authn_mode(&self, floxhub: &Floxhub) -> AuthnMode {
        match &self.flox.floxhub_authn_mode {
            Some(mode) => mode.clone(),
            None if floxhub.is_hosted() => AuthnMode::Token,
            None => AuthnMode::default(),
        }
    }

    /// Creates a [Config] from the environment and config files
    pub fn parse() -> Result<Config> {
        load::parse()
    }

    /// Like [Config::parse], with explicit directories and environment.
    pub fn parse_with(
        flox_dirs: &BaseDirectories,
        user_config_dir: &Path,
        system_config_dir: Option<&Path>,
        env: impl IntoIterator<Item = (String, String)>,
    ) -> Result<Config> {
        load::parse_with(flox_dirs, user_config_dir, system_config_dir, env)
    }

    /// get a value from the config
    ///
    /// **intended for human consumption/introspection of config only**
    ///
    /// Values in the context should be read from the [Config] type instead!
    pub fn get_verbatim(&self, path: &[Key]) -> Result<String, ReadWriteError> {
        write::get(self, path)
    }

    /// Append or update a key value paring in the toml representation of a partial config
    ///
    /// Validate using [Self]
    pub fn write_to<V: Serialize>(
        config_file: Option<String>,
        path: &[Key],
        value: Option<V>,
    ) -> Result<String, ReadWriteError> {
        write::write_to(config_file, path, value)
    }

    pub fn write_to_in<V: Serialize>(
        config_file_path: impl AsRef<Path>,
        query: &[Key],
        value: Option<V>,
    ) -> Result<(), ReadWriteError> {
        write::write_to_in(config_file_path, query, value)
    }
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::*;

    proptest! {
        #[test]
        fn installer_channel_display_matches_serialized(channel in any::<InstallerChannel>()) {
            let display_quoted = format!("\"{}\"", channel);
            let serialized = serde_json::to_string(&channel).unwrap();
            prop_assert_eq!(display_quoted, serialized);
        }
    }

    #[test]
    fn remote_sync_defaults_to_the_bundled_private_hub() {
        let hosted = Floxhub::new("https://hub.flox.dev".parse().unwrap(), None, None).unwrap();
        let private =
            Floxhub::new("https://hub.example.internal".parse().unwrap(), None, None).unwrap();
        let mut config = Config::default();
        assert!(!config.resolve_remote_sync(&hosted, hosted.base_url(), None));
        assert!(!config.resolve_remote_sync(&hosted, private.base_url(), Some(true)));
        assert!(!config.resolve_remote_sync(&private, hosted.base_url(), None));
        assert!(config.resolve_remote_sync(&private, private.base_url(), None));
        assert!(!config.resolve_remote_sync(&private, private.base_url(), Some(false)));
        assert!(config.resolve_remote_sync(&private, hosted.base_url(), Some(true)));

        config.flox.remote_sync = Some(false);
        assert!(!config.resolve_remote_sync(&private, private.base_url(), Some(true)));
        config.flox.remote_sync = Some(true);
        assert!(config.resolve_remote_sync(&private, private.base_url(), Some(false)));
    }

    /// An explicit mode wins everywhere, the hosted FloxHub is token-only,
    /// and only other deployments see the compiled-in default.
    #[test]
    fn effective_authn_mode_resolution_order() {
        let hosted = Floxhub::new("https://hub.flox.dev".parse().unwrap(), None, None).unwrap();
        let on_prem = Floxhub::new(
            "https://floxhub.example.internal".parse().unwrap(),
            None,
            None,
        )
        .unwrap();
        let explicit = |mode: AuthnMode| {
            let mut config = Config::default();
            config.flox.floxhub_authn_mode = Some(mode);
            config
        };
        let unset = Config::default();

        assert_eq!(
            [
                explicit(AuthnMode::Kerberos).effective_authn_mode(&hosted),
                explicit(AuthnMode::Token).effective_authn_mode(&on_prem),
                unset.effective_authn_mode(&hosted),
                unset.effective_authn_mode(&on_prem),
            ],
            [
                AuthnMode::Kerberos,
                AuthnMode::Token,
                AuthnMode::Token,
                AuthnMode::default(),
            ]
        );
    }

    fn preferences(
        entries: &[(&str, AutoActivationPreference)],
    ) -> HashMap<PathBuf, AutoActivationPreference> {
        entries
            .iter()
            .map(|(key, preference)| (PathBuf::from(key), preference.clone()))
            .collect()
    }

    fn resolve(
        entries: &[(&str, AutoActivationPreference)],
        path: &str,
    ) -> Option<AutoActivationPreference> {
        resolve_auto_activation_preference(&preferences(entries), Path::new(path))
    }

    #[test]
    fn exact_key_matches() {
        let entries = [("/w/a", AutoActivationPreference::Allow)];
        assert_eq!(
            resolve(&entries, "/w/a"),
            Some(AutoActivationPreference::Allow)
        );
    }

    #[test]
    fn no_match_is_unregistered() {
        let entries = [
            ("/w/a", AutoActivationPreference::Allow),
            ("/w/b/*", AutoActivationPreference::Deny),
        ];
        assert_eq!(resolve(&entries, "/w/c"), None);
    }

    #[test]
    fn star_matches_single_component_only() {
        let entries = [("/w/*", AutoActivationPreference::Allow)];
        assert_eq!(
            resolve(&entries, "/w/a"),
            Some(AutoActivationPreference::Allow)
        );
        assert_eq!(resolve(&entries, "/w/a/b"), None);
        assert_eq!(resolve(&entries, "/w"), None);
    }

    #[test]
    fn double_star_matches_any_depth() {
        let entries = [("/w/**", AutoActivationPreference::Allow)];
        assert_eq!(
            resolve(&entries, "/w/a"),
            Some(AutoActivationPreference::Allow)
        );
        assert_eq!(
            resolve(&entries, "/w/a/b/c"),
            Some(AutoActivationPreference::Allow)
        );
    }

    #[test]
    fn exact_allow_beats_pattern_deny() {
        let entries = [
            ("/w/*", AutoActivationPreference::Deny),
            ("/w/a", AutoActivationPreference::Allow),
        ];
        assert_eq!(
            resolve(&entries, "/w/a"),
            Some(AutoActivationPreference::Allow)
        );
        assert_eq!(
            resolve(&entries, "/w/b"),
            Some(AutoActivationPreference::Deny)
        );
    }

    #[test]
    fn exact_deny_beats_pattern_allow() {
        let entries = [
            ("/w/*", AutoActivationPreference::Allow),
            ("/w/a", AutoActivationPreference::Deny),
        ];
        assert_eq!(
            resolve(&entries, "/w/a"),
            Some(AutoActivationPreference::Deny)
        );
        assert_eq!(
            resolve(&entries, "/w/b"),
            Some(AutoActivationPreference::Allow)
        );
    }

    #[test]
    fn glob_characters_are_detected_anywhere_in_a_path() {
        assert!(contains_glob_character(Path::new("/w/test-*")));
        assert!(contains_glob_character(Path::new("/w/test-?")));
        assert!(contains_glob_character(Path::new("/w/test[1")));
        assert!(contains_glob_character(Path::new("/w/test1]")));
        assert!(contains_glob_character(Path::new("/w/te*st/app")));
        assert!(!contains_glob_character(Path::new("/w/test-a")));
    }

    #[test]
    fn conflicting_patterns_deny() {
        let entries = [
            ("/w/**", AutoActivationPreference::Allow),
            ("/w/vendor/*", AutoActivationPreference::Deny),
        ];
        assert_eq!(
            resolve(&entries, "/w/vendor/x"),
            Some(AutoActivationPreference::Deny)
        );
        assert_eq!(
            resolve(&entries, "/w/app"),
            Some(AutoActivationPreference::Allow)
        );
    }

    #[test]
    fn invalid_pattern_is_skipped() {
        let entries = [
            ("/w/[", AutoActivationPreference::Deny),
            ("/w/*", AutoActivationPreference::Allow),
        ];
        assert_eq!(
            resolve(&entries, "/w/a"),
            Some(AutoActivationPreference::Allow)
        );
    }
}
