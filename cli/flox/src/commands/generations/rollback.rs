use anyhow::{Result, bail};
use bpaf::Bpaf;
use flox_events::{CliEnvironmentPayload, EventKind, EventsHub};
use flox_rust_sdk::flox::Flox;
use flox_rust_sdk::models::environment::generations::{
    AllGenerationsMetadata,
    GenerationId,
    GenerationsEnvironment,
    GenerationsExt,
    SingleGenerationMetadata,
};
use tracing::{debug, instrument};

use crate::commands::{EnvironmentSelect, environment_select};
use crate::environment_subcommand_metric;
use crate::utils::events::env_detail_from_concrete;
use crate::utils::message;

/// Arguments for the `flox generations rollback` command
#[derive(Bpaf, Debug, Clone)]
pub struct Rollback {
    #[bpaf(external(environment_select), fallback(Default::default()))]
    environment: EnvironmentSelect,
}

impl Rollback {
    #[instrument(name = "rollback", skip_all)]
    pub async fn handle(self, mut flox: Flox) -> Result<()> {
        // TODO(zmitchell, 2025-20-12): `detect_concrete_environment` will prompt
        // which environment to use even when one of the choices is a path
        // environment (which fails when selected). We could be smarter about
        // this in the future.
        let env = self
            .environment
            .detect_concrete_environment(&mut flox, "Rollback using")
            .await?;

        environment_subcommand_metric!("generations::rollback", env);
        if let Err(err) =
            EventsHub::global().record_event(EventKind::CliEnvironmentGenerationsRollback(
                CliEnvironmentPayload::new(env_detail_from_concrete(&flox, &env)),
            ))
        {
            debug!(error = %err, "Failed to record v2 event");
        }
        let mut env: GenerationsEnvironment = env.try_into()?;

        debug!("determining previous generation");
        let metadata = env.generations_metadata()?;

        // (0, is the current active)
        let Some((previously_active_generation_id, _meta)) =
            determine_previous_generation(&metadata)
        else {
            bail!("No previous generation to rollback to.");
        };

        debug!(%previously_active_generation_id, "target generation determined, attempting rollback");
        env.switch_generation(&flox, previously_active_generation_id)?;
        message::updated(format!(
            "Switched to generation {previously_active_generation_id}"
        ));

        Ok(())
    }
}

/// "previous generation" currently means "previously live"
/// (as opposed to e.g. originating generation or generation N-1).
/// That implies that switching to the "previous generation",
/// i.e. rollback, returns at the original generation.
///
///   3 -rollback-> 2 -rollback-> 3
fn determine_previous_generation(
    metadata: &AllGenerationsMetadata,
) -> Option<(GenerationId, SingleGenerationMetadata)> {
    // The live generation and generations that were never live
    // (created with `switch: false`) have no `last_live`,
    // so only generations that have been live and were replaced remain.
    metadata
        .generations()
        .into_iter()
        .filter(|(_id, meta)| meta.last_live.is_some())
        .max_by_key(|(_id, meta)| meta.last_live)
}

#[cfg(test)]
mod tests {

    use flox_rust_sdk::models::environment::generations::test_helpers::{
        default_add_generation_options,
        default_switch_generation_options,
    };

    use super::*;

    #[test]
    fn rollback_uses_previously_active() {
        // last created active
        let mut metadata = AllGenerationsMetadata::default();
        metadata.add_generation(default_add_generation_options());
        let (expected_prev_id, ..) = metadata.add_generation(default_add_generation_options());
        metadata.add_generation(default_add_generation_options());

        let Some((previous_generation, _metadata)) = determine_previous_generation(&metadata)
        else {
            panic!("expected to find previous generation")
        };

        assert_eq!(previous_generation, expected_prev_id)
    }

    /// Use mock generations that were rolled back once from generation 3 -> generation 2.
    /// By our current definition of "previous generation" we expect another rollback
    /// to "roll forward" to generation 3, as thats the one previously live.
    #[test]
    fn rollback_rolls_back_to_newer_generation_if_previously_live() {
        // e.g. rolled back once 3->2
        // last created live
        let mut metadata = AllGenerationsMetadata::default();
        metadata.add_generation(default_add_generation_options());
        metadata.add_generation(default_add_generation_options());
        let (third_generation, ..) = metadata.add_generation(default_add_generation_options());
        metadata
            .switch_generation(default_switch_generation_options(
                determine_previous_generation(&metadata).unwrap().0,
            ))
            .unwrap();

        let Some((previous_generation, _metadata)) = determine_previous_generation(&metadata)
        else {
            panic!("expected to find previous generation")
        };

        assert_eq!(previous_generation, third_generation)
    }

    #[test]
    fn no_previous_generation_for_single_generation() {
        let mut metadata = AllGenerationsMetadata::default();
        metadata.add_generation(default_add_generation_options());
        assert!(determine_previous_generation(&metadata).is_none());
    }

    fn history_entry(
        kind: &str,
        generation: usize,
        previous: Option<usize>,
        switch: Option<bool>,
    ) -> serde_json::Value {
        let mut entry = serde_json::json!({
            "kind": kind,
            "author": "author",
            "hostname": "host",
            "timestamp": 100 + generation,
            "current_generation": generation.to_string(),
        });
        if let Some(previous) = previous {
            entry["previous_generation"] = previous.to_string().into();
        }
        if let Some(switch) = switch {
            entry["switch"] = switch.into();
        }
        entry
    }

    fn metadata_from(history: Vec<serde_json::Value>) -> AllGenerationsMetadata {
        serde_json::from_value(serde_json::json!({
            "version": 2,
            "total_generations": history.len(),
            "history": history,
        }))
        .unwrap()
    }

    /// A generation created with `switch: false` was never live,
    /// so it is not something to roll back to.
    #[test]
    fn rollback_ignores_generations_that_were_never_live() {
        let metadata = metadata_from(vec![
            history_entry("initialize", 1, None, None),
            history_entry("edit", 2, Some(1), Some(false)),
        ]);
        assert!(determine_previous_generation(&metadata).is_none());
    }

    /// Of 1 (replaced), 2 and 3 (never live) and 4 (live),
    /// rollback goes to 1.
    #[test]
    fn rollback_goes_to_the_previously_live_generation_past_deferred_ones() {
        let metadata = metadata_from(vec![
            history_entry("initialize", 1, None, None),
            history_entry("edit", 2, Some(1), Some(false)),
            history_entry("edit", 3, Some(1), Some(false)),
            history_entry("edit", 4, Some(1), None),
        ]);
        let (previous, _) = determine_previous_generation(&metadata).unwrap();
        assert_eq!(previous, GenerationId::from(1));
    }
}
