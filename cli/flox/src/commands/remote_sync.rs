use std::io::Write;

use anyhow::{Context, Result, bail};
use flox_core::data::environment_ref::RemoteEnvironmentRef;
use flox_rust_sdk::flox::Flox;
use flox_rust_sdk::models::environment::generations::GenerationsExt;
use flox_rust_sdk::models::environment::managed_environment::ManagedEnvironmentError;
use flox_rust_sdk::models::environment::remote_environment::{RemoteChange, RemoteChangeError};
use flox_rust_sdk::models::environment::{ConcreteEnvironment, EnvironmentError};
use flox_rust_sdk::providers::git::GitRemoteCommandError;
use indoc::formatdoc;

use crate::utils::errors::{format_error, format_managed_error};
use crate::utils::message;

pub(super) fn prepare(flox: &Flox, env: &mut ConcreteEnvironment) -> Result<Option<RemoteChange>> {
    match env {
        ConcreteEnvironment::Remote(remote) if flox.remote_sync => {
            Ok(Some(remote.prepare_change(flox)?))
        },
        _ => Ok(None),
    }
}

pub(super) fn publish(
    flox: &Flox,
    env: &mut ConcreteEnvironment,
    change: Option<RemoteChange>,
    manifest: Option<&str>,
) -> Result<()> {
    let (Some(change), ConcreteEnvironment::Remote(remote)) = (change, env) else {
        return Ok(());
    };
    let name = remote.env_ref();
    let submitted = remote.generation()?.context("Missing local generation.")?;

    // Persist the user's exact input before a rejected push can undo the edit.
    let saved = manifest
        .map(|contents| -> std::io::Result<_> {
            let mut file = tempfile::Builder::new()
                .prefix("manifest-")
                .suffix(".toml")
                .tempfile_in(&flox.cache_dir)?;
            file.write_all(contents.as_bytes())?;
            Ok(file.into_temp_path())
        })
        .transpose()
        .context("Could not save the edited manifest. The change is still local.")?;

    if let Err(err) = change.publish(remote, flox) {
        if let RemoteChangeError::Other(EnvironmentError::ManagedEnvironment(
            ManagedEnvironmentError::PushSyncFailed(_),
        )) = &err
        {
            bail!("{err}\nRun 'flox pull -r {name}'.");
        }
        let saved = saved.map(|file| file.keep()).transpose()?;
        let path = saved
            .as_ref()
            .map(|path| shell_escape::escape(path.to_string_lossy()));
        bail!("{}", recovery_message(&name, &err, path.as_deref()));
    }

    let current = remote
        .generation()?
        .context("Missing current generation.")?;
    if current == submitted {
        message::updated(format!(
            "FloxHub accepted generation {submitted} of {name}."
        ));
    } else {
        message::updated(formatdoc! {"
            FloxHub accepted generation {submitted} of {name}.
            Generation {current} is current."});
    }
    Ok(())
}

fn rejection_reason(err: &ManagedEnvironmentError) -> String {
    // Retrying an explicit push would do nothing after a successful restore.
    match err {
        ManagedEnvironmentError::Push(GitRemoteCommandError::Rejected(Some(reason))) => {
            format!("FloxHub rejected the push.\n{reason}")
        },
        _ => format_managed_error(err),
    }
}

fn recovery_message(
    name: &RemoteEnvironmentRef,
    err: &RemoteChangeError,
    path: Option<&str>,
) -> String {
    let saved = path.map_or_else(String::new, |path| {
        formatdoc! {"
            Saved the edited manifest to {path}.
            Delete this file when you no longer need it.
        "}
    });
    match err {
        RemoteChangeError::Restored(rejection) => {
            let reason = rejection_reason(rejection);
            let next = match (rejection, path) {
                (ManagedEnvironmentError::RemoteChanged, Some(_)) => formatdoc! {"
                    Run 'flox pull -r {name}' to get the latest changes.
                    Run 'flox edit -r {name}' and merge your saved edits
                    into the current manifest."},
                (ManagedEnvironmentError::RemoteChanged, None) => format!(
                    "Run 'flox pull -r {name}' and review the latest changes before retrying."
                ),
                (_, Some(path)) => formatdoc! {"
                    To retry after resolving the problem, run:
                      flox edit -r {name} -f {path}"},
                (_, None) => "Resolve the problem and run the command again.".to_owned(),
            };
            format!("{reason}\nUndid the local change.\n{saved}{next}")
        },
        RemoteChangeError::RestoreFailed { rejection, restore } => {
            let reason = rejection_reason(rejection);
            let cause = match restore.as_ref() {
                EnvironmentError::ManagedEnvironment(ManagedEnvironmentError::Git(err)) => {
                    tracing::debug!(error = %err, "Failed to restore the local branch");
                    "Could not reset the local branch.".to_owned()
                },
                err => err.to_string(),
            };
            formatdoc! {"
                {reason}
                Could not restore the local environment: {cause}
                {saved}Review your local changes before retrying."}
        },
        RemoteChangeError::Other(err) => {
            let reason = format_error(err);
            match err {
                EnvironmentError::ManagedEnvironment(
                    ManagedEnvironmentError::PushUnconfirmed
                    | ManagedEnvironmentError::ChangedDuringPush
                    | ManagedEnvironmentError::PushUnreachable,
                ) => formatdoc! {"
                    {reason}
                    {saved}To send pending local changes, run 'flox push -r {name}'."},
                _ => format!("{reason}\n{saved}").trim_end().to_owned(),
            }
        },
    }
}
