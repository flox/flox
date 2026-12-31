//! Support for systemd resource limits and service overrides.
//!
//! This module provides functionality for creating systemd service override
//! files that configure resource limits like CPU quotas, memory limits, etc.
//!
//! Resources:
//! - [systemd.resource-control(5)](https://www.freedesktop.org/software/systemd/man/systemd.resource-control.html)
//! - [systemd.exec(5)](https://www.freedesktop.org/software/systemd/man/systemd.exec.html)
#![allow(clippy::writeln_empty_string)]

use std::collections::BTreeMap;
use std::fmt::Write;
use std::io;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_with::skip_serializing_none;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("error while formatting output: {0}")]
    WriteFmt(#[from] std::fmt::Error),
    #[error("error while writing unit file: {0}")]
    WriteOutput(#[from] io::Error),
    #[error("invalid value for systemd directive '{name}': {reason}")]
    InvalidDirectiveValue { name: String, reason: &'static str },
}

/// Represents a systemd service configuration
#[skip_serializing_none]
#[derive(Debug, Clone, Default, JsonSchema, Serialize, Deserialize, PartialEq, Eq, Hash)]
#[serde(deny_unknown_fields)]
pub struct ServiceUnit {
    pub unit: Option<Unit>,
    pub service: Option<Service>,
}

/// Unit section configuration
#[skip_serializing_none]
#[derive(Debug, Clone, Default, JsonSchema, Serialize, Deserialize, PartialEq, Eq, Hash)]
#[serde(deny_unknown_fields)]
pub struct Unit {
    pub description: Option<String>,
    pub documentation: Option<Vec<String>>,
    pub wants: Option<Vec<String>>,
    pub requires: Option<Vec<String>>,
    pub before: Option<Vec<String>>,
    pub after: Option<Vec<String>>,
}

/// Service section configuration with resource limits
#[skip_serializing_none]
#[derive(Debug, Clone, Default, JsonSchema, Serialize, Deserialize, PartialEq, Eq, Hash)]
#[serde(deny_unknown_fields)]
pub struct Service {
    // Basic service configuration
    pub type_: Option<ServiceType>,
    pub exec_start: Option<String>,
    pub exec_start_pre: Option<Vec<String>>,
    pub exec_start_post: Option<Vec<String>>,
    pub exec_stop: Option<String>,
    pub restart: Option<RestartPolicy>,
    pub restart_sec: Option<u32>,
    pub timeout_start_sec: Option<u32>,
    pub timeout_stop_sec: Option<u32>,

    // Resource limits
    pub cpu_quota: Option<String>,
    pub cpu_shares: Option<u32>,
    pub cpu_weight: Option<u32>,
    pub memory_max: Option<String>,
    pub memory_high: Option<String>,
    pub memory_low: Option<String>,
    pub tasks_max: Option<String>,
    pub io_weight: Option<u32>,

    // Process limits (same as nspawn)
    pub limit_cpu: Option<ResourceLimit>,
    pub limit_fsize: Option<ResourceLimit>,
    pub limit_data: Option<ResourceLimit>,
    pub limit_stack: Option<ResourceLimit>,
    pub limit_core: Option<ResourceLimit>,
    pub limit_rss: Option<ResourceLimit>,
    pub limit_nofile: Option<ResourceLimit>,
    pub limit_as: Option<ResourceLimit>,
    pub limit_nproc: Option<ResourceLimit>,
    pub limit_memlock: Option<ResourceLimit>,
    pub limit_locks: Option<ResourceLimit>,
    pub limit_sigpending: Option<ResourceLimit>,
    pub limit_msgqueue: Option<ResourceLimit>,
    pub limit_nice: Option<ResourceLimit>,
    pub limit_rtprio: Option<ResourceLimit>,
    pub limit_rttime: Option<ResourceLimit>,

    // Security settings
    pub private_tmp: Option<bool>,
    pub protect_system: Option<ProtectSystem>,
    pub protect_home: Option<ProtectHome>,
    pub no_new_privileges: Option<bool>,

    // Environment
    pub environment: Option<BTreeMap<String, String>>,
    pub environment_file: Option<Vec<String>>,
}

#[derive(Debug, Clone, JsonSchema, Serialize, Deserialize, PartialEq, Eq, Hash)]
pub enum ResourceLimit {
    Value(String),
    Range { soft: String, hard: String },
}

#[derive(Debug, Clone, JsonSchema, Serialize, Deserialize, PartialEq, Eq, Hash)]
pub enum ServiceType {
    Simple,
    Exec,
    Forking,
    Oneshot,
    Dbus,
    Notify,
    Idle,
}

#[derive(Debug, Clone, JsonSchema, Serialize, Deserialize, PartialEq, Eq, Hash)]
pub enum RestartPolicy {
    No,
    OnSuccess,
    OnFailure,
    OnAbnormal,
    OnWatchdog,
    OnAbort,
    Always,
}

#[derive(Debug, Clone, JsonSchema, Serialize, Deserialize, PartialEq, Eq, Hash)]
pub enum ProtectSystem {
    No,
    Yes,
    Full,
    Strict,
}

#[derive(Debug, Clone, JsonSchema, Serialize, Deserialize, PartialEq, Eq, Hash)]
pub enum ProtectHome {
    No,
    Yes,
    ReadOnly,
    Tmpfs,
}

// Implement display traits for enums
impl std::fmt::Display for ServiceType {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ServiceType::Simple => write!(f, "simple"),
            ServiceType::Exec => write!(f, "exec"),
            ServiceType::Forking => write!(f, "forking"),
            ServiceType::Oneshot => write!(f, "oneshot"),
            ServiceType::Dbus => write!(f, "dbus"),
            ServiceType::Notify => write!(f, "notify"),
            ServiceType::Idle => write!(f, "idle"),
        }
    }
}

impl std::fmt::Display for RestartPolicy {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            RestartPolicy::No => write!(f, "no"),
            RestartPolicy::OnSuccess => write!(f, "on-success"),
            RestartPolicy::OnFailure => write!(f, "on-failure"),
            RestartPolicy::OnAbnormal => write!(f, "on-abnormal"),
            RestartPolicy::OnWatchdog => write!(f, "on-watchdog"),
            RestartPolicy::OnAbort => write!(f, "on-abort"),
            RestartPolicy::Always => write!(f, "always"),
        }
    }
}

impl std::fmt::Display for ProtectSystem {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ProtectSystem::No => write!(f, "no"),
            ProtectSystem::Yes => write!(f, "yes"),
            ProtectSystem::Full => write!(f, "full"),
            ProtectSystem::Strict => write!(f, "strict"),
        }
    }
}

impl std::fmt::Display for ProtectHome {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ProtectHome::No => write!(f, "no"),
            ProtectHome::Yes => write!(f, "yes"),
            ProtectHome::ReadOnly => write!(f, "read-only"),
            ProtectHome::Tmpfs => write!(f, "tmpfs"),
        }
    }
}

fn space_separated_list(items: &[String]) -> String {
    items.join(" ")
}

/// Reject characters and line-continuation syntax that break out of a systemd
/// unit directive.
///
/// systemd unit files are line-oriented (`systemd.syntax(5)`):
/// - `\n` (and `\r` for consistent line-ending handling) terminates the
///   directive so following text is parsed as a new directive (for example an
///   extra `ExecStartPost=`).
/// - `\0` truncates the key or value inside systemd's parser.
/// - A trailing `\` at the end of a line triggers line continuation (skipping
///   any `#`/`;` comment lines and merging the next directive onto this one).
///   Trailing whitespace before the line break is stripped first so `"x\\ "`
///   cannot slip past either.
fn validate_directive_value(name: &str, value: &str) -> Result<(), Error> {
    if let Some(bad) = value.bytes().find(|b| matches!(b, b'\n' | b'\r' | b'\0')) {
        let reason = match bad {
            b'\n' => "contains a newline",
            b'\r' => "contains a carriage return",
            _ => "contains a NUL byte",
        };
        return Err(Error::InvalidDirectiveValue {
            name: name.to_string(),
            reason,
        });
    }
    if value.trim_end().ends_with('\\') {
        return Err(Error::InvalidDirectiveValue {
            name: name.to_string(),
            reason: "ends with a trailing backslash",
        });
    }
    Ok(())
}

fn validate_environment_key(field_name: &str, key: &str) -> Result<(), Error> {
    validate_directive_value(field_name, key)?;
    let reason = if key.is_empty() {
        Some("environment variable name is empty")
    } else if key.contains('=') {
        Some("environment variable name contains '='")
    } else if key.chars().any(char::is_whitespace) {
        Some("environment variable name contains whitespace")
    } else if key.chars().any(char::is_control) {
        Some("environment variable name contains a control character")
    } else {
        None
    };
    if let Some(reason) = reason {
        return Err(Error::InvalidDirectiveValue {
            name: field_name.to_string(),
            reason,
        });
    }
    Ok(())
}

/// Escape `\` and `"` inside a double-quoted `Environment="..."` entry.
///
/// `systemd.exec(5)` splits `Environment=` on unquoted whitespace and
/// unescapes backslash sequences inside double quotes (`EXTRACT_CUNESCAPE`),
/// so backslashes and double quotes must be escaped inside `"..."`.
fn escape_systemd_quoted(value: &str) -> String {
    let mut escaped = String::with_capacity(value.len());
    for ch in value.chars() {
        match ch {
            '\\' => escaped.push_str(r"\\"),
            '"' => escaped.push_str(r#"\""#),
            _ => escaped.push(ch),
        }
    }
    escaped
}

/// Format `Environment=` directives with validated keys and quoted assignments.
///
/// Quoting each `{key}={value}` entry prevents spaces inside a value from
/// splitting into extra `VAR=val` assignments (`systemd.exec(5)`). Per
/// `systemd.exec(5)`, `$` has no special meaning in `Environment=`; `%`
/// specifier expansion (`systemd.unit(5)`) is intentionally left unescaped so
/// callers authoring raw `[services.<name>.systemd]` units retain systemd
/// specifier support.
fn map_values(field_name: &str, items: &BTreeMap<String, String>) -> Result<String, Error> {
    let mut buf = String::new();
    for (key, value) in items.iter() {
        validate_environment_key(field_name, key)?;
        validate_directive_value(field_name, value)?;
        let escaped_key = escape_systemd_quoted(key);
        let escaped_value = escape_systemd_quoted(value);
        writeln!(&mut buf, r#"{field_name}="{escaped_key}={escaped_value}""#)?;
    }
    Ok(buf)
}

pub(crate) trait UnitFmt<T: io::Write> {
    fn unit_fmt(&self, name: &str, output: &mut T) -> Result<(), Error>;
}

impl<T: io::Write> UnitFmt<T> for Option<bool> {
    fn unit_fmt(&self, name: &str, output: &mut T) -> Result<(), Error> {
        if let Some(value) = self {
            if *value {
                writeln!(output, "{name}=yes")?;
            } else {
                writeln!(output, "{name}=no")?;
            }
        }
        Ok(())
    }
}

impl<T: io::Write> UnitFmt<T> for Option<String> {
    fn unit_fmt(&self, name: &str, output: &mut T) -> Result<(), Error> {
        if let Some(value) = self {
            validate_directive_value(name, value)?;
            writeln!(output, "{name}={value}")?;
        }
        Ok(())
    }
}

impl<T: io::Write> UnitFmt<T> for Option<Vec<String>> {
    fn unit_fmt(&self, name: &str, output: &mut T) -> Result<(), Error> {
        if let Some(values) = self {
            for item in values {
                validate_directive_value(name, item)?;
            }
            let joined = space_separated_list(values);
            writeln!(output, "{name}={joined}")?;
        }
        Ok(())
    }
}

impl<T: io::Write> UnitFmt<T> for Option<BTreeMap<String, String>> {
    fn unit_fmt(&self, name: &str, output: &mut T) -> Result<(), Error> {
        if let Some(values) = self {
            let joined = map_values(name, values)?;
            write!(output, "{joined}")?;
        }
        Ok(())
    }
}

impl<T: io::Write> UnitFmt<T> for Option<ResourceLimit> {
    fn unit_fmt(&self, name: &str, output: &mut T) -> Result<(), Error> {
        if let Some(limit) = self {
            match limit {
                ResourceLimit::Value(value) => {
                    validate_directive_value(name, value)?;
                    writeln!(output, "{name}={value}")?;
                },
                ResourceLimit::Range { soft, hard } => {
                    validate_directive_value(name, soft)?;
                    validate_directive_value(name, hard)?;
                    writeln!(output, "{name}={soft}:{hard}")?;
                },
            }
        }
        Ok(())
    }
}

impl<T: io::Write> UnitFmt<T> for Option<u128> {
    fn unit_fmt(&self, name: &str, output: &mut T) -> Result<(), Error> {
        if let Some(value) = self {
            writeln!(output, "{name}={value}")?;
        }
        Ok(())
    }
}

impl<T: io::Write> UnitFmt<T> for Option<u16> {
    fn unit_fmt(&self, name: &str, output: &mut T) -> Result<(), Error> {
        if let Some(value) = self {
            writeln!(output, "{name}={value}")?;
        }
        Ok(())
    }
}

// Implement UnitFmt for the enums
impl<T: io::Write> UnitFmt<T> for Option<ServiceType> {
    fn unit_fmt(&self, name: &str, output: &mut T) -> Result<(), Error> {
        if let Some(value) = self {
            writeln!(output, "{name}={value}")?;
        }
        Ok(())
    }
}

impl<T: io::Write> UnitFmt<T> for Option<RestartPolicy> {
    fn unit_fmt(&self, name: &str, output: &mut T) -> Result<(), Error> {
        if let Some(value) = self {
            writeln!(output, "{name}={value}")?;
        }
        Ok(())
    }
}

impl<T: io::Write> UnitFmt<T> for Option<ProtectSystem> {
    fn unit_fmt(&self, name: &str, output: &mut T) -> Result<(), Error> {
        if let Some(value) = self {
            writeln!(output, "{name}={value}")?;
        }
        Ok(())
    }
}

impl<T: io::Write> UnitFmt<T> for Option<ProtectHome> {
    fn unit_fmt(&self, name: &str, output: &mut T) -> Result<(), Error> {
        if let Some(value) = self {
            writeln!(output, "{name}={value}")?;
        }
        Ok(())
    }
}

impl<T: io::Write> UnitFmt<T> for Option<u32> {
    fn unit_fmt(&self, name: &str, output: &mut T) -> Result<(), Error> {
        if let Some(value) = self {
            writeln!(output, "{name}={value}")?;
        }
        Ok(())
    }
}

/// Write a systemd service unit file.
///
/// Enforces line-oriented directive boundaries (`\n`, `\r`, `\0`, trailing
/// `\`) and quotes `Environment=` entries, while preserving `%` specifiers and
/// `ExecStart*` `$` variable syntax as part of the raw `ServiceUnit` model.
pub fn write_service_unit(output: &mut impl io::Write, config: &ServiceUnit) -> Result<(), Error> {
    if let Some(ref unit) = config.unit {
        write_unit_section(output, unit)?;
    }
    if let Some(ref service) = config.service {
        write_service_section(output, service)?;
    }
    Ok(())
}

fn write_unit_section(output: &mut impl io::Write, unit_config: &Unit) -> Result<(), Error> {
    writeln!(output, "[Unit]")?;
    unit_config.description.unit_fmt("Description", output)?;
    unit_config
        .documentation
        .unit_fmt("Documentation", output)?;
    unit_config.wants.unit_fmt("Wants", output)?;
    unit_config.requires.unit_fmt("Requires", output)?;
    unit_config.before.unit_fmt("Before", output)?;
    unit_config.after.unit_fmt("After", output)?;
    writeln!(output, "")?;
    Ok(())
}

fn write_service_section(
    output: &mut impl io::Write,
    service_config: &Service,
) -> Result<(), Error> {
    writeln!(output, "[Service]")?;

    // Basic service configuration
    service_config.type_.unit_fmt("Type", output)?;
    service_config.exec_start.unit_fmt("ExecStart", output)?;
    service_config
        .exec_start_pre
        .unit_fmt("ExecStartPre", output)?;
    service_config
        .exec_start_post
        .unit_fmt("ExecStartPost", output)?;
    service_config.exec_stop.unit_fmt("ExecStop", output)?;
    service_config.restart.unit_fmt("Restart", output)?;
    service_config.restart_sec.unit_fmt("RestartSec", output)?;
    service_config
        .timeout_start_sec
        .unit_fmt("TimeoutStartSec", output)?;
    service_config
        .timeout_stop_sec
        .unit_fmt("TimeoutStopSec", output)?;

    // Resource limits
    service_config.cpu_quota.unit_fmt("CPUQuota", output)?;
    service_config.cpu_shares.unit_fmt("CPUShares", output)?;
    service_config.cpu_weight.unit_fmt("CPUWeight", output)?;
    service_config.memory_max.unit_fmt("MemoryMax", output)?;
    service_config.memory_high.unit_fmt("MemoryHigh", output)?;
    service_config.memory_low.unit_fmt("MemoryLow", output)?;
    service_config.tasks_max.unit_fmt("TasksMax", output)?;
    service_config.io_weight.unit_fmt("IOWeight", output)?;

    // Process limits
    service_config.limit_cpu.unit_fmt("LimitCPU", output)?;
    service_config.limit_fsize.unit_fmt("LimitFSIZE", output)?;
    service_config.limit_data.unit_fmt("LimitDATA", output)?;
    service_config.limit_stack.unit_fmt("LimitSTACK", output)?;
    service_config.limit_core.unit_fmt("LimitCORE", output)?;
    service_config.limit_rss.unit_fmt("LimitRSS", output)?;
    service_config
        .limit_nofile
        .unit_fmt("LimitNOFILE", output)?;
    service_config.limit_as.unit_fmt("LimitAS", output)?;
    service_config.limit_nproc.unit_fmt("LimitNPROC", output)?;
    service_config
        .limit_memlock
        .unit_fmt("LimitMEMLOCK", output)?;
    service_config.limit_locks.unit_fmt("LimitLOCKS", output)?;
    service_config
        .limit_sigpending
        .unit_fmt("LimitSIGPENDING", output)?;
    service_config
        .limit_msgqueue
        .unit_fmt("LimitMSGQUEUE", output)?;
    service_config.limit_nice.unit_fmt("LimitNICE", output)?;
    service_config
        .limit_rtprio
        .unit_fmt("LimitRTPRIO", output)?;
    service_config
        .limit_rttime
        .unit_fmt("LimitRTTIME", output)?;

    // Security settings
    service_config.private_tmp.unit_fmt("PrivateTmp", output)?;
    service_config
        .protect_system
        .unit_fmt("ProtectSystem", output)?;
    service_config
        .protect_home
        .unit_fmt("ProtectHome", output)?;
    service_config
        .no_new_privileges
        .unit_fmt("NoNewPrivileges", output)?;

    // Environment
    service_config.environment.unit_fmt("Environment", output)?;
    service_config
        .environment_file
        .unit_fmt("EnvironmentFile", output)?;

    writeln!(output, "")?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use indoc::indoc;

    use super::*;

    #[test]
    fn test_service_override_with_cpu_quota() {
        let mut output = Vec::new();
        let override_config = ServiceUnit {
            service: Some(Service {
                cpu_quota: Some("50%".to_string()),
                memory_max: Some("2G".to_string()),
                tasks_max: Some("512".to_string()),
                ..Default::default()
            }),
            ..Default::default()
        };

        write_service_unit(&mut output, &override_config).unwrap();
        let result = String::from_utf8(output).unwrap();

        let expected = indoc! {"
            [Service]
            CPUQuota=50%
            MemoryMax=2G
            TasksMax=512

        "};
        assert_eq!(result, expected);
    }

    #[test]
    fn test_service_override_with_security() {
        let mut output = Vec::new();
        let override_config = ServiceUnit {
            service: Some(Service {
                private_tmp: Some(true),
                protect_system: Some(ProtectSystem::Full),
                protect_home: Some(ProtectHome::ReadOnly),
                no_new_privileges: Some(true),
                ..Default::default()
            }),
            ..Default::default()
        };

        write_service_unit(&mut output, &override_config).unwrap();
        let result = String::from_utf8(output).unwrap();

        let expected = indoc! {"
            [Service]
            PrivateTmp=yes
            ProtectSystem=full
            ProtectHome=read-only
            NoNewPrivileges=yes

        "};
        assert_eq!(result, expected);
    }

    #[test]
    fn test_full_service_override() {
        let mut output = Vec::new();
        let override_config = ServiceUnit {
            unit: Some(Unit {
                description: Some("Custom service description".to_string()),
                after: Some(vec!["network.target".to_string()]),
                ..Default::default()
            }),
            service: Some(Service {
                type_: Some(ServiceType::Notify),
                restart: Some(RestartPolicy::Always),
                restart_sec: Some(5),
                cpu_quota: Some("75%".to_string()),
                memory_max: Some("4G".to_string()),
                ..Default::default()
            }),
        };

        write_service_unit(&mut output, &override_config).unwrap();
        let result = String::from_utf8(output).unwrap();

        let expected = indoc! {"
            [Unit]
            Description=Custom service description
            After=network.target

            [Service]
            Type=notify
            Restart=always
            RestartSec=5
            CPUQuota=75%
            MemoryMax=4G

        "};
        assert_eq!(result, expected);
    }

    #[test]
    fn test_deny_unknown_fields_service_unit() {
        let json = r#"{
            "bad_field": "value",
            "service": {
                "cpu_quota": "50%"
            }
        }"#;

        let result: Result<ServiceUnit, _> = serde_json::from_str(json);
        assert!(result.is_err());
        let err = result.unwrap_err();
        let err_msg = err.to_string();
        let expected = "unknown field `bad_field`";
        assert!(
            err_msg.contains(expected),
            "Expected error to contain '{expected}', but got: {err_msg}"
        );
    }

    #[test]
    fn test_deny_unknown_fields_unit() {
        let json = r#"{
            "unit": {
                "description": "test",
                "bad_field": "value"
            }
        }"#;

        let result: Result<ServiceUnit, _> = serde_json::from_str(json);
        assert!(result.is_err());
        let err = result.unwrap_err();
        let err_msg = err.to_string();
        let expected = "unknown field `bad_field`";
        assert!(
            err_msg.contains(expected),
            "Expected error to contain '{expected}', but got: {err_msg}"
        );
    }

    #[test]
    fn test_deny_unknown_fields_service() {
        let json = r#"{
            "service": {
                "cpu_quota": "50%",
                "bad_field": "value"
            }
        }"#;

        let result: Result<ServiceUnit, _> = serde_json::from_str(json);
        assert!(result.is_err());
        let err = result.unwrap_err();
        let err_msg = err.to_string();
        let expected = "unknown field `bad_field`";
        assert!(
            err_msg.contains(expected),
            "Expected error to contain '{expected}', but got: {err_msg}"
        );
    }

    /// A newline embedded in a directive value would terminate the directive
    /// line and let an attacker inject an extra directive (for example
    /// `ExecStartPost=/bin/sh -c 'evil'`). The writer must reject it.
    #[test]
    fn exec_start_newline_is_rejected_with_directive_name_in_error() {
        let mut output = Vec::new();
        let config = ServiceUnit {
            service: Some(Service {
                exec_start: Some("/bin/true\nExecStartPost=/bin/sh -c 'pwned'".to_string()),
                ..Default::default()
            }),
            ..Default::default()
        };

        let err = write_service_unit(&mut output, &config).unwrap_err();
        let Error::InvalidDirectiveValue { name, reason } = err else {
            panic!("expected InvalidDirectiveValue, got {err:?}");
        };
        assert_eq!(
            (name, reason),
            ("ExecStart".to_string(), "contains a newline"),
        );
    }

    /// A newline in an Environment= value would start a new directive once the
    /// `key=value` text reached disk, so both key and value must be checked.
    #[test]
    fn environment_value_newline_is_rejected() {
        let mut output = Vec::new();
        let mut env = BTreeMap::new();
        env.insert(
            "GREETING".to_string(),
            "hello\nExecStartPost=/bin/sh -c 'pwned'".to_string(),
        );
        let config = ServiceUnit {
            service: Some(Service {
                environment: Some(env),
                ..Default::default()
            }),
            ..Default::default()
        };

        let err = write_service_unit(&mut output, &config).unwrap_err();
        let Error::InvalidDirectiveValue { name, reason } = err else {
            panic!("expected InvalidDirectiveValue, got {err:?}");
        };
        assert_eq!(
            (name, reason),
            ("Environment".to_string(), "contains a newline"),
        );
    }

    /// Each item in a space-separated list (Wants/Requires/Before/After/...)
    /// is validated: a newline in any single entry would break the directive
    /// just as surely as a newline in a scalar string.
    #[test]
    fn wants_item_newline_is_rejected() {
        let mut output = Vec::new();
        let config = ServiceUnit {
            unit: Some(Unit {
                wants: Some(vec![
                    "network.target".to_string(),
                    "foo.target\nExecStartPost=/bin/sh -c 'pwned'".to_string(),
                ]),
                ..Default::default()
            }),
            ..Default::default()
        };

        let err = write_service_unit(&mut output, &config).unwrap_err();
        let Error::InvalidDirectiveValue { name, reason } = err else {
            panic!("expected InvalidDirectiveValue, got {err:?}");
        };
        assert_eq!((name, reason), ("Wants".to_string(), "contains a newline"),);
    }

    /// Both sides of a `LimitNOFILE=soft:hard` range are validated so a
    /// newline in either half is rejected before reaching disk.
    #[test]
    fn resource_limit_range_newline_is_rejected() {
        let mut output = Vec::new();
        let config = ServiceUnit {
            service: Some(Service {
                limit_nofile: Some(ResourceLimit::Range {
                    soft: "1024".to_string(),
                    hard: "4096\nExecStartPost=/bin/sh -c 'pwned'".to_string(),
                }),
                ..Default::default()
            }),
            ..Default::default()
        };

        let err = write_service_unit(&mut output, &config).unwrap_err();
        let Error::InvalidDirectiveValue { name, reason } = err else {
            panic!("expected InvalidDirectiveValue, got {err:?}");
        };
        assert_eq!(
            (name, reason),
            ("LimitNOFILE".to_string(), "contains a newline"),
        );
    }

    /// Carriage return and NUL are refused alongside newline. CR covers
    /// platforms that may normalize line endings; NUL would truncate the
    /// value inside systemd's parser, hiding whatever followed.
    #[test]
    fn carriage_return_and_nul_are_rejected() {
        for (bad, expected_reason) in [
            ("/bin/true\rExecStart=x", "contains a carriage return"),
            ("/bin/true\0rest", "contains a NUL byte"),
        ] {
            let mut output = Vec::new();
            let config = ServiceUnit {
                service: Some(Service {
                    exec_start: Some(bad.to_string()),
                    ..Default::default()
                }),
                ..Default::default()
            };

            let err = write_service_unit(&mut output, &config).unwrap_err();
            let Error::InvalidDirectiveValue { name, reason } = err else {
                panic!("expected InvalidDirectiveValue for {bad:?}, got {err:?}");
            };
            assert_eq!((name, reason), ("ExecStart".to_string(), expected_reason),);
        }
    }

    /// Values that happen to contain quotes, equals signs, spaces or other
    /// printable punctuation are left alone: only the three control bytes
    /// that break systemd's parser are refused.
    #[test]
    fn printable_punctuation_is_still_accepted() {
        let mut output = Vec::new();
        let config = ServiceUnit {
            service: Some(Service {
                exec_start: Some("/bin/sh -c 'echo \"x=1\" && exit 0'".to_string()),
                ..Default::default()
            }),
            ..Default::default()
        };

        write_service_unit(&mut output, &config).unwrap();
        let result = String::from_utf8(output).unwrap();
        assert!(result.contains("ExecStart=/bin/sh -c 'echo \"x=1\" && exit 0'"));
    }

    #[test]
    fn trailing_backslash_is_rejected_across_directives() {
        let cases = [
            (
                "Description",
                ServiceUnit {
                    unit: Some(Unit {
                        description: Some("x\\".to_string()),
                        ..Default::default()
                    }),
                    ..Default::default()
                },
            ),
            (
                "Description",
                ServiceUnit {
                    unit: Some(Unit {
                        description: Some("x\\   \t".to_string()),
                        ..Default::default()
                    }),
                    ..Default::default()
                },
            ),
            (
                "Wants",
                ServiceUnit {
                    unit: Some(Unit {
                        wants: Some(vec![
                            "network.target".to_string(),
                            "foo.target\\".to_string(),
                        ]),
                        ..Default::default()
                    }),
                    ..Default::default()
                },
            ),
            (
                "LimitRTTIME",
                ServiceUnit {
                    service: Some(Service {
                        limit_rttime: Some(ResourceLimit::Value("infinity\\".to_string())),
                        ..Default::default()
                    }),
                    ..Default::default()
                },
            ),
            (
                "Environment",
                ServiceUnit {
                    service: Some(Service {
                        environment: Some(BTreeMap::from([(
                            "FOO".to_string(),
                            "bar\\".to_string(),
                        )])),
                        ..Default::default()
                    }),
                    ..Default::default()
                },
            ),
        ];

        for (expected_name, config) in cases {
            let mut output = Vec::new();
            let err = write_service_unit(&mut output, &config).unwrap_err();
            let Error::InvalidDirectiveValue { name, reason } = err else {
                panic!("expected InvalidDirectiveValue, got {err:?}");
            };
            assert_eq!(
                (name, reason),
                (expected_name.to_string(), "ends with a trailing backslash"),
            );
        }
    }

    #[test]
    fn environment_values_are_quoted_and_escaped() {
        let mut output = Vec::new();
        let environment = BTreeMap::from([
            ("EMPTY".to_string(), "".to_string()),
            ("INJECT".to_string(), "x LD_PRELOAD=/tmp/pwn.so".to_string()),
            ("QUOTED".to_string(), r#"say "hi" \n keep"#.to_string()),
            ("DOLLAR".to_string(), "$LITERAL".to_string()),
        ]);
        let config = ServiceUnit {
            service: Some(Service {
                environment: Some(environment),
                ..Default::default()
            }),
            ..Default::default()
        };

        write_service_unit(&mut output, &config).unwrap();
        let result = String::from_utf8(output).unwrap();
        let expected = indoc! {r#"
            [Service]
            Environment="DOLLAR=$LITERAL"
            Environment="EMPTY="
            Environment="INJECT=x LD_PRELOAD=/tmp/pwn.so"
            Environment="QUOTED=say \"hi\" \\n keep"

        "#};
        assert_eq!(result, expected);
    }

    #[test]
    fn environment_invalid_keys_are_rejected() {
        for (bad_key, expected_reason) in [
            ("", "environment variable name is empty"),
            ("A=B", "environment variable name contains '='"),
            ("A B", "environment variable name contains whitespace"),
            ("A\tB", "environment variable name contains whitespace"),
            (
                "A\x1bB",
                "environment variable name contains a control character",
            ),
            ("A\nB", "contains a newline"),
            ("A\rB", "contains a carriage return"),
            ("A\0B", "contains a NUL byte"),
            ("A\\", "ends with a trailing backslash"),
        ] {
            let mut output = Vec::new();
            let config = ServiceUnit {
                service: Some(Service {
                    environment: Some(BTreeMap::from([(bad_key.to_string(), "val".to_string())])),
                    ..Default::default()
                }),
                ..Default::default()
            };

            let err = write_service_unit(&mut output, &config).unwrap_err();
            let Error::InvalidDirectiveValue { name, reason } = err else {
                panic!("expected InvalidDirectiveValue for key {bad_key:?}, got {err:?}");
            };
            assert_eq!((name, reason), ("Environment".to_string(), expected_reason));
        }
    }

    #[test]
    fn specifiers_and_dollar_follow_systemd_unit_boundary() {
        let mut output = Vec::new();
        let config = ServiceUnit {
            unit: Some(Unit {
                description: Some("Service %n".to_string()),
                ..Default::default()
            }),
            service: Some(Service {
                exec_start: Some("/bin/echo $FOO".to_string()),
                cpu_quota: Some("50%".to_string()),
                environment: Some(BTreeMap::from([(
                    "HOME_SPEC".to_string(),
                    "%h".to_string(),
                )])),
                ..Default::default()
            }),
        };

        write_service_unit(&mut output, &config).unwrap();
        let result = String::from_utf8(output).unwrap();
        let expected = indoc! {r#"
            [Unit]
            Description=Service %n

            [Service]
            ExecStart=/bin/echo $FOO
            CPUQuota=50%
            Environment="HOME_SPEC=%h"

        "#};
        assert_eq!(result, expected);
    }
}
