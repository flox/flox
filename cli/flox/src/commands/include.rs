use anyhow::Result;
use bpaf::Bpaf;
use flox_events::{CliEnvironmentPayload, EventKind, EventsHub};
use flox_rust_sdk::flox::Flox;
use flox_rust_sdk::models::environment::Environment;
use indoc::indoc;
use tracing::{debug, info_span, instrument};

use super::EnvironmentSelect;
use crate::commands::{
    display_command_help,
    environment_description,
    environment_select,
    prepare_remote_mutation,
};
use crate::environment_subcommand_metric;
use crate::utils::events::env_detail_from_concrete;
use crate::utils::message::{self, print_overridden_manifest_fields};

/// Include Commands.
#[derive(Debug, Clone, Bpaf)]
pub enum IncludeCommands {
    /// Prints help information
    #[bpaf(command, hide)]
    Help,
    /// Upgrade an environment with latest changes to its included environments
    #[bpaf(command, long("update"), header(indoc! {"
        Get the latest contents of included environments and merge them with the
        composing environment.



        If the names of specific included environments are provided,
        only changes for those environments will be fetched.
        If no names are provided, changes will be fetched for all included
        environments.
    "}))]
    Upgrade(#[bpaf(external(upgrade))] Upgrade),
}

#[derive(Bpaf, Debug, Clone)]
pub struct Upgrade {
    #[bpaf(external(environment_select), fallback(Default::default()))]
    environment: EnvironmentSelect,

    /// Keep this remote change local until an explicit push
    #[bpaf(long)]
    local: bool,

    /// Name of included environment to check for changes
    #[bpaf(positional("included environment"))]
    to_upgrade: Vec<String>,
}

impl IncludeCommands {
    #[instrument(name = "include", skip_all)]
    pub async fn handle(self, flox: Flox) -> Result<()> {
        match self {
            IncludeCommands::Help => {
                display_command_help(Some("include".to_string()));
            },
            IncludeCommands::Upgrade(args) => args.handle(flox).await?,
        }

        Ok(())
    }

    pub fn subcommand_name(&self) -> &'static str {
        match self {
            IncludeCommands::Help => "include::help",
            IncludeCommands::Upgrade(_) => "include::upgrade",
        }
    }
}

impl Upgrade {
    #[instrument(name = "upgrade", skip_all)]
    pub async fn handle(self, mut flox: Flox) -> Result<()> {
        let mut environment = self
            .environment
            .detect_concrete_environment(
                &mut flox,
                "Get latest changes to included environments in",
            )
            .await?;

        prepare_remote_mutation(&mut flox, &mut environment, self.local).await?;
        environment_subcommand_metric!("include::upgrade", environment);
        if let Err(err) = EventsHub::global().record_event(EventKind::CliEnvironmentIncludeUpgrade(
            CliEnvironmentPayload::new(env_detail_from_concrete(&flox, &environment)),
        )) {
            debug!(error = %err, "Failed to record v2 event");
        }

        let description = environment_description(&environment)?;

        let span = info_span!(
            "include upgrade",
            progress = format!(
                "Getting latest changes to environments included in environment {description}..."
            )
        );
        let _former_default_systems_notice =
            message::FormerDefaultSystemsNotice::new(&environment, &flox);
        let result =
            span.in_scope(|| environment.include_upgrade(&flox, self.to_upgrade.clone()))?;

        let include_diff = result.include_diff();
        if include_diff.is_empty() {
            if self.to_upgrade.is_empty() {
                message::info("No included environments have changes.");
            } else {
                for name in self.to_upgrade {
                    message::info(format!("Included environment '{name}' has no changes."))
                }
            }
        } else {
            let mut message = format!("Upgraded {description} with latest changes to:");
            for upgraded in &include_diff {
                message.push_str(&format!("\n- '{upgraded}'"));
            }
            message::updated(message);
            print_overridden_manifest_fields(&result.new_lockfile);

            // `store_path` is only set when the upgrade wrote a new lockfile.
            if result.store_path.is_some() {
                message::print_default_systems_changed(
                    result.old_lockfile.as_ref(),
                    &result.new_lockfile,
                );
            }

            for name in self.to_upgrade {
                if !include_diff.contains(&name) {
                    message::info(format!("Included environment '{name}' has no changes."));
                }
            }
        }

        Ok(())
    }
}
