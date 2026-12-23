use std::io::Write;

use anyhow::{Context, Result, bail};
use flox_rust_sdk::flox::Flox;
use flox_rust_sdk::models::environment::ConcreteEnvironment;
use flox_rust_sdk::models::environment::generations::GenerationsExt;
use flox_rust_sdk::models::environment::remote_environment::RemoteChange;
use indoc::formatdoc;

use crate::utils::errors::format_error;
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
        let reason = format_error(&err);
        if let Some(saved) = saved {
            let path = saved.keep()?;
            let path = shell_escape::escape(path.to_string_lossy());
            bail!(formatdoc! {"
                {reason}
                Saved the edited manifest to {path}.
                To retry after resolving the problem, run:
                  flox edit -r {name} -f {path}"});
        }
        bail!("{reason}");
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
