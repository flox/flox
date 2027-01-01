use std::fmt::Display;
use std::path::PathBuf;
use std::str::FromStr;

use derive_more::{AsRef, Deref, Display};
use schemars::{JsonSchema, json_schema};
use serde_with::{DeserializeFromStr, SerializeDisplay};
use shell_escape::escape;
use thiserror::Error;

pub static DEFAULT_NAME: &str = "default";
pub static DEFAULT_OWNER: &str = "local";

fn is_valid_ref_component(s: &str) -> bool {
    !s.is_empty() && !s.chars().any(|c| c.is_whitespace() || c == '/')
}

#[derive(
    Debug,
    Clone,
    PartialEq,
    Eq,
    PartialOrd,
    Ord,
    Hash,
    AsRef,
    Deref,
    Display,
    DeserializeFromStr,
    SerializeDisplay,
    JsonSchema,
)]
pub struct EnvironmentOwner(String);

impl FromStr for EnvironmentOwner {
    type Err = RemoteEnvironmentRefError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        if !is_valid_ref_component(s) {
            return Err(RemoteEnvironmentRefError::InvalidOwner(s.to_string()));
        }

        Ok(EnvironmentOwner(s.to_string()))
    }
}

#[cfg(any(test, feature = "tests"))]
impl proptest::arbitrary::Arbitrary for EnvironmentName {
    type Parameters = ();
    type Strategy = proptest::strategy::BoxedStrategy<Self>;

    fn arbitrary_with(_: Self::Parameters) -> Self::Strategy {
        use proptest::prelude::Strategy;

        r"[^\s/]"
            .prop_map(|s| EnvironmentName(s.to_string()))
            .boxed()
    }
}

#[derive(
    Debug,
    Clone,
    PartialEq,
    Eq,
    PartialOrd,
    Ord,
    Hash,
    AsRef,
    Display,
    DeserializeFromStr,
    SerializeDisplay,
    JsonSchema,
)]
pub struct EnvironmentName(String);

impl FromStr for EnvironmentName {
    type Err = RemoteEnvironmentRefError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        if !is_valid_ref_component(s) {
            return Err(RemoteEnvironmentRefError::InvalidName(s.to_string()));
        }

        Ok(EnvironmentName(s.to_string()))
    }
}

#[cfg(any(test, feature = "tests"))]
impl proptest::arbitrary::Arbitrary for EnvironmentOwner {
    type Parameters = ();
    type Strategy = proptest::strategy::BoxedStrategy<Self>;

    fn arbitrary_with(_: Self::Parameters) -> Self::Strategy {
        use proptest::prelude::Strategy;

        r"[^\s/]"
            .prop_map(|s| EnvironmentOwner(s.to_string()))
            .boxed()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, SerializeDisplay, DeserializeFromStr)]
#[cfg_attr(any(test, feature = "tests"), derive(proptest_derive::Arbitrary))]
pub struct RemoteEnvironmentRef {
    owner: EnvironmentOwner,
    name: EnvironmentName,
}

impl RemoteEnvironmentRef {
    pub fn from_parts(owner: EnvironmentOwner, name: EnvironmentName) -> Self {
        Self { owner, name }
    }
}

impl Display for RemoteEnvironmentRef {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}/{}", self.owner, self.name)
    }
}

impl FromStr for RemoteEnvironmentRef {
    type Err = RemoteEnvironmentRefError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let (owner, name) = s
            .split_once('/')
            .ok_or(RemoteEnvironmentRefError::InvalidRef(s.to_string()))?;
        Ok(Self {
            owner: EnvironmentOwner::from_str(owner)?,
            name: EnvironmentName::from_str(name)?,
        })
    }
}

impl JsonSchema for RemoteEnvironmentRef {
    fn schema_name() -> std::borrow::Cow<'static, str> {
        "EnvironmentRef".into()
    }

    fn json_schema(_generator: &mut schemars::SchemaGenerator) -> schemars::Schema {
        json_schema!({
            "description": "Environment Reference",
            "type": "string",
        })
    }
}

#[derive(Error, Debug, Clone, PartialEq, Eq)]
pub enum RemoteEnvironmentRefError {
    #[error(
        "Name '{0}' is invalid.\nEnvironment names must not be empty or contain whitespace or '/'."
    )]
    InvalidName(String),

    #[error(
        "Owner '{0}' is invalid.\nEnvironment owners must not be empty or contain whitespace or '/'."
    )]
    InvalidOwner(String),

    #[error(
        "Environment reference '{0}' is invalid.\nEnvironment references must have the format '<owner>/<name>'."
    )]
    InvalidRef(String),
}

impl RemoteEnvironmentRef {
    pub fn owner(&self) -> &EnvironmentOwner {
        &self.owner
    }

    pub fn name(&self) -> &EnvironmentName {
        &self.name
    }

    pub fn new(
        owner: impl AsRef<str>,
        name: impl AsRef<str>,
    ) -> Result<Self, RemoteEnvironmentRefError> {
        Ok(Self {
            owner: EnvironmentOwner::from_str(owner.as_ref())?,
            name: EnvironmentName::from_str(name.as_ref())?,
        })
    }

    pub fn new_from_parts(owner: EnvironmentOwner, name: EnvironmentName) -> Self {
        Self { owner, name }
    }
}

/// An environment that can be activated.
/// ConcreteEnvironment::{Path,Managed} uses a local path that's the parent of `.flox`
/// ConcreteEnvironment::Remote uses a remote reference on FloxHub
//
// TODO: Support pinned generation for managed and remote environments?
#[derive(Debug, Clone)]
pub enum ActivateEnvironmentRef {
    Local(PathBuf),
    Remote(RemoteEnvironmentRef),
}

impl ActivateEnvironmentRef {
    /// Render the activation arguments (`-d`/`-r`) used by `flox activate`.
    pub fn activate_target_arg(&self) -> String {
        match self {
            ActivateEnvironmentRef::Local(path) => {
                format!("-d {}", escape(path.to_string_lossy()))
            },
            ActivateEnvironmentRef::Remote(remote) => {
                format!("-r {}", escape(remote.to_string().into()))
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn remote_env_ref_from_str_classifies_missing_slash_owner_and_name_errors() {
        assert_eq!(
            RemoteEnvironmentRef::from_str("myenv"),
            Err(RemoteEnvironmentRefError::InvalidRef("myenv".to_string()))
        );
        assert_eq!(
            RemoteEnvironmentRef::from_str(""),
            Err(RemoteEnvironmentRefError::InvalidRef("".to_string()))
        );
        assert_eq!(
            RemoteEnvironmentRef::from_str("/"),
            Err(RemoteEnvironmentRefError::InvalidOwner("".to_string()))
        );
        assert_eq!(
            RemoteEnvironmentRef::from_str("/env"),
            Err(RemoteEnvironmentRefError::InvalidOwner("".to_string()))
        );
        assert_eq!(
            RemoteEnvironmentRef::from_str("alice/"),
            Err(RemoteEnvironmentRefError::InvalidName("".to_string()))
        );
        assert_eq!(
            RemoteEnvironmentRef::from_str("alice /env"),
            Err(RemoteEnvironmentRefError::InvalidOwner(
                "alice ".to_string()
            ))
        );
        assert_eq!(
            RemoteEnvironmentRef::from_str("alice\n/env"),
            Err(RemoteEnvironmentRefError::InvalidOwner(
                "alice\n".to_string()
            ))
        );
        assert_eq!(
            RemoteEnvironmentRef::from_str("alice/my env"),
            Err(RemoteEnvironmentRefError::InvalidName("my env".to_string()))
        );
        assert_eq!(
            RemoteEnvironmentRef::from_str("alice/\t"),
            Err(RemoteEnvironmentRefError::InvalidName("\t".to_string()))
        );
        assert_eq!(
            RemoteEnvironmentRef::from_str("alice/a/b"),
            Err(RemoteEnvironmentRefError::InvalidName("a/b".to_string()))
        );
    }

    #[test]
    fn env_owner_and_name_from_str_reject_empty_and_whitespace() {
        for invalid in ["", " ", "\t", "\n", "a b", "a/b"] {
            assert_eq!(
                EnvironmentOwner::from_str(invalid),
                Err(RemoteEnvironmentRefError::InvalidOwner(invalid.to_string()))
            );
            assert_eq!(
                EnvironmentName::from_str(invalid),
                Err(RemoteEnvironmentRefError::InvalidName(invalid.to_string()))
            );
        }
    }

    #[test]
    fn remote_env_ref_from_str_accepts_non_alphanumeric_without_whitespace_or_slash() {
        let parsed = RemoteEnvironmentRef::from_str("alice+1/my.env_2-*").unwrap();
        assert_eq!(
            parsed,
            RemoteEnvironmentRef::from_parts(
                EnvironmentOwner::from_str("alice+1").unwrap(),
                EnvironmentName::from_str("my.env_2-*").unwrap(),
            )
        );
    }
}
