use std::collections::BTreeMap;
use std::fmt::Display;

use anyhow::Result;
use bpaf::Bpaf;
use chrono::{DateTime, Utc};
use crossterm::style::Stylize;
use flox_events::{CliEnvironmentGenerationsListPayload, EventKind, EventsHub};
use flox_rust_sdk::flox::Flox;
use flox_rust_sdk::models::environment::generations::{
    AllGenerationsMetadata,
    GenerationId,
    GenerationsEnvironment,
    GenerationsExt,
    SingleGenerationMetadata,
};
use indoc::formatdoc;
use renderdag::{Ancestor, GraphRowRenderer, Renderer as _};
use serde::Serialize;
use tracing::{debug, instrument};

use crate::commands::{EnvironmentSelect, environment_select};
use crate::environment_subcommand_metric;
use crate::utils::events::env_detail_from_concrete;
use crate::utils::message::{page_output, stdout_supports_color};

/// Arguments for the `flox generations list` command
#[derive(Bpaf, Debug, Clone)]
pub struct List {
    #[bpaf(external(environment_select), fallback(Default::default()))]
    environment: EnvironmentSelect,

    #[bpaf(long, short)]
    upstream: bool,

    #[bpaf(external(output_mode))]
    output_mode: OutputMode,

    /// Disable interactive pager
    #[bpaf(long)]
    no_pager: bool,
}

#[derive(Bpaf, Debug, Clone, PartialEq)]
#[bpaf(fallback(OutputMode::Pretty))]
enum OutputMode {
    #[bpaf(skip)]
    Pretty,
    /// Render generations as a tree
    #[bpaf(long, short)]
    Tree,
    /// Render generations as json
    #[bpaf(long)]
    Json,
}

impl List {
    #[instrument(name = "list", skip_all)]
    pub async fn handle(self, mut flox: Flox) -> Result<()> {
        let env = self
            .environment
            .detect_concrete_environment(&mut flox, "List using")
            .await?;
        let request_tree = self.output_mode == OutputMode::Tree;
        environment_subcommand_metric!("generations::list", env, request_tree = request_tree);
        if let Err(err) =
            EventsHub::global().record_event(EventKind::CliEnvironmentGenerationsList(
                CliEnvironmentGenerationsListPayload::new(env_detail_from_concrete(&flox, &env))
                    .with_request_tree(request_tree),
            ))
        {
            debug!(error = %err, "Failed to record v2 event");
        }

        let env: GenerationsEnvironment = env.try_into()?;
        let metadata = if self.upstream {
            env.remote_generations_metadata()?
        } else {
            env.generations_metadata()?
        };

        let output = match self.output_mode {
            OutputMode::Pretty => DisplayAllMetadata {
                metadata: &metadata,
                pretty: stdout_supports_color(),
            }
            .to_string(),
            OutputMode::Tree => render_tree(&metadata),
            OutputMode::Json => render_json(&metadata),
        };

        if self.no_pager {
            println!("{}", output);
            return Ok(());
        }

        page_output(output)
    }
}

/// A generation as printed by `--json`: the generation metadata,
/// plus whether it is the live generation.
///
/// The top level of the output is keyed by generation ID,
/// so the marker is a key of each generation rather than of the top level.
/// `last_live` is `null` for the live generation and for generations
/// that were never live, so it cannot identify the live generation alone.
/// No generation has `live: true` while nothing is live yet.
#[derive(Serialize)]
struct JsonGeneration<'m> {
    #[serde(flatten)]
    generation: &'m SingleGenerationMetadata,
    live: bool,
}

fn render_json(metadata: &AllGenerationsMetadata) -> String {
    let current_gen = metadata.current_gen();
    let generations = metadata.generations();
    let output: BTreeMap<_, _> = generations
        .iter()
        .map(|(id, generation)| {
            (*id, JsonGeneration {
                generation,
                live: Some(*id) == current_gen,
            })
        })
        .collect();
    serde_json::to_string_pretty(&output).expect("derived from valid json")
}

/// A missing `last_live` means the generation is live now,
/// or that it was created without being made live and never was.
fn last_live_label(last_live: Option<DateTime<Utc>>, is_live: bool) -> String {
    match (last_live, is_live) {
        (Some(last_live), _) => last_live.to_string(),
        (None, true) => "Now".to_string(),
        (None, false) => "Never".to_string(),
    }
}

/// Formatter container for [SingleGenerationMetadata].
/// Implements CLI/command specific formatting.
struct DisplayMetadata<'m> {
    metadata: &'m SingleGenerationMetadata,
    /// Whether this is the live generation.
    /// A missing `last_live` alone does not say so:
    /// it is also missing for generations that were never live.
    is_live: bool,
}
impl Display for DisplayMetadata<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let description = &self.metadata.description;
        let created = self.metadata.created;
        let last_live = last_live_label(self.metadata.last_live, self.is_live);

        write!(f, "{}", formatdoc! {"
            Description: {description}
            Created:     {created}
            Last Live:   {last_live}"})
    }
}

/// Formatter container for [AllGenerationsMetadata].
/// List formatting of generation data, following the template
///
/// Current version:
/// ```text
/// Generation: <generation id> (live)
/// <generation metadata>          # implemented by [DisplayMetadata] above
/// ```
///
/// Other versions:
/// ```text
/// Generation: <generation id>
/// <generation metadata>
/// ```
struct DisplayAllMetadata<'m> {
    metadata: &'m AllGenerationsMetadata,
    // Whether to use pretty formatting (bold text and color)
    pretty: bool,
}
impl Display for DisplayAllMetadata<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let mut iter = self.metadata.generations().into_iter().rev().peekable();
        while let (Some((id, metadata)), peek) = (iter.next(), iter.peek()) {
            let generation = format!("Generation:  {id}");
            let current = if Some(id) == self.metadata.current_gen() {
                " (live)"
            } else {
                ""
            };
            if self.pretty {
                write!(f, "{}{}", generation.bold(), current.bold().yellow())?;
            } else {
                write!(f, "{}{}", generation, current)?;
            }
            writeln!(f)?;

            let next = DisplayMetadata {
                metadata: &metadata,
                is_live: Some(id) == self.metadata.current_gen(),
            };
            write!(f, "{}", next)?;
            if peek.is_some() {
                writeln!(f)?;
                writeln!(f)?;
            }
        }
        Ok(())
    }
}

/// Render generations as a tree, clearly showing the parent generation,
/// and construction of the current state.
///
/// ## Example
///
/// ```text
/// 7  (live) installed package 'gum (gum)'
/// │  created:   2025-09-19 15:27:44 UTC
/// │  last live: Now
/// │ 6  installed package 'jq (jq)'
/// │ │  created:   2025-09-19 15:22:33 UTC
/// │ │  last live: 2025-09-19 15:27:18 UTC
/// │ │ 5  installed packages 'jq (jq)', 'htop (htop)'
/// │ │ │  created:   2025-09-19 15:21:57 UTC
/// │ │ │  last live: 2025-09-19 15:22:22 UTC
/// 4 │ │  installed package 'lolcat (lolcat)'
/// │ │ │  created:   2025-09-19 15:19:10 UTC
/// │ │ │  last live: 2025-09-19 15:27:44 UTC
/// │ 3 │  installed package 'htop (htop)'
/// ├─╯ │  created:   2025-09-18 15:53:59 UTC
/// │   │  last live: 2025-09-19 15:22:33 UTC
/// 2   │  installed package 'hello (hello)'
/// ├───╯  created:   2025-09-18 15:53:49 UTC
/// │      last live: 2025-09-19 15:19:10 UTC
/// 1  manually edited the manifest [metadata migrated]
/// │  created:   2025-08-07 16:02:02 UTC
/// ~  last live: 2025-09-19 15:21:57 UTC
/// ```
fn render_tree(metadata: &AllGenerationsMetadata) -> String {
    let mut graph_nodes: Vec<(GenerationId, SingleGenerationMetadata)> = Vec::new();

    for (id, generation) in metadata.generations() {
        graph_nodes.push((id, generation))
    }

    let current_gen = metadata.current_gen();

    let mut renderer = GraphRowRenderer::new()
        .output()
        .with_min_row_height(2)
        .build_box_drawing();

    graph_nodes
        .into_iter()
        .rev()
        .map(|(id, generation)| {
            let glyph = id.to_string();

            let live_prefix = if Some(id) == current_gen {
                "(live) "
            } else {
                ""
            };

            let description = format!("{live_prefix}{}", generation.description.bold());
            let created = generation.created;
            let last_live = last_live_label(generation.last_live, Some(id) == current_gen);

            let message = formatdoc! {"
                {description}
                created:   {created}
                last live: {last_live}"};
            let parents = match generation.parent {
                None => vec![Ancestor::Anonymous],
                Some(parent) => vec![Ancestor::Parent(parent)],
            };

            renderer.next_row(id, parents, glyph, message)
        })
        .collect()
}

#[cfg(test)]
mod tests {

    use chrono::{DateTime, Duration};
    use flox_rust_sdk::models::environment::generations::test_helpers::{
        default_add_generation_options,
        default_switch_generation_options,
    };
    use flox_rust_sdk::models::environment::generations::{
        AddGenerationOptions,
        SingleGenerationMetadata,
        SwitchGenerationOptions,
    };
    use indoc::indoc;
    use pretty_assertions::assert_eq;

    use super::*;

    #[test]
    fn test_fmt_single_generation() {
        let actual = DisplayMetadata {
            metadata: &SingleGenerationMetadata {
                parent: None,
                created: DateTime::default(),
                last_live: Some(DateTime::default()),
                description: "Generation description".to_string(),
            },
            is_live: false,
        }
        .to_string();

        let expected = indoc! {"
            Description: Generation description
            Created:     1970-01-01 00:00:00 UTC
            Last Live:   1970-01-01 00:00:00 UTC"
        };

        assert_eq!(actual, expected);
    }

    #[test]
    fn test_fmt_single_generation_live_now() {
        let actual = DisplayMetadata {
            metadata: &SingleGenerationMetadata {
                parent: None,
                created: DateTime::default(),
                last_live: None,
                description: "Generation description".to_string(),
            },
            is_live: true,
        }
        .to_string();

        let expected = indoc! {"
            Description: Generation description
            Created:     1970-01-01 00:00:00 UTC
            Last Live:   Now"
        };

        assert_eq!(actual, expected);
    }

    /// A generation created with `switch: false` has no `last_live`
    /// and is not live either.
    #[test]
    fn test_fmt_single_generation_never_live() {
        let actual = DisplayMetadata {
            metadata: &SingleGenerationMetadata {
                parent: None,
                created: DateTime::default(),
                last_live: None,
                description: "Generation description".to_string(),
            },
            is_live: false,
        }
        .to_string();

        let expected = indoc! {"
            Description: Generation description
            Created:     1970-01-01 00:00:00 UTC
            Last Live:   Never"
        };

        assert_eq!(actual, expected);
    }

    #[test]
    fn test_fmt_generations() {
        let mut metadata = AllGenerationsMetadata::default();
        metadata.add_generation(AddGenerationOptions {
            timestamp: DateTime::default() + Duration::hours(1),
            ..default_add_generation_options()
        });
        let (id, ..) = metadata.add_generation(AddGenerationOptions {
            timestamp: DateTime::default() + Duration::hours(2),
            ..default_add_generation_options()
        });
        metadata.add_generation(AddGenerationOptions {
            timestamp: DateTime::default() + Duration::hours(3),
            ..default_add_generation_options()
        });
        metadata
            .switch_generation(SwitchGenerationOptions {
                timestamp: DateTime::default() + Duration::hours(4),
                ..default_switch_generation_options(id)
            })
            .unwrap();

        let actual = DisplayAllMetadata {
            metadata: &metadata,
            pretty: false,
        }
        .to_string();

        let expected = indoc! {"
            Generation:  3
            Description: mock
            Created:     1970-01-01 03:00:00 UTC
            Last Live:   1970-01-01 04:00:00 UTC

            Generation:  2 (live)
            Description: mock
            Created:     1970-01-01 02:00:00 UTC
            Last Live:   Now

            Generation:  1
            Description: mock
            Created:     1970-01-01 01:00:00 UTC
            Last Live:   1970-01-01 02:00:00 UTC"
        };

        assert_eq!(actual, expected);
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

    /// Which generations the JSON output marks as live.
    fn live_ids(json: &str) -> Vec<String> {
        let value: serde_json::Value = serde_json::from_str(json).unwrap();
        value
            .as_object()
            .unwrap()
            .iter()
            .filter(|(_, generation)| generation["live"] == true)
            .map(|(id, _)| id.clone())
            .collect()
    }

    /// 10 is live and 11 to 13 are deferred: only 10 is marked,
    /// although 10 to 13 all have `last_live: null`.
    #[test]
    fn json_marks_only_the_live_generation() {
        let mut history = vec![history_entry("initialize", 1, None, None)];
        for n in 2..=10 {
            history.push(history_entry("edit", n, Some(n - 1), None));
        }
        for n in 11..=13 {
            history.push(history_entry("edit", n, Some(10), Some(false)));
        }
        let mut metadata = metadata_from(history);

        let json = render_json(&metadata);
        assert_eq!(live_ids(&json), vec!["10"]);
        let value: serde_json::Value = serde_json::from_str(&json).unwrap();
        for n in ["10", "11", "12", "13"] {
            assert_eq!(value[n]["last_live"], serde_json::Value::Null);
        }
        assert_eq!(value.as_object().unwrap().len(), 13);

        metadata
            .switch_generation(default_switch_generation_options(13.into()))
            .unwrap();
        assert_eq!(live_ids(&render_json(&metadata)), vec!["13"]);
    }

    /// Existing keys keep their place and values; `live` is the only addition.
    #[test]
    fn json_without_deferred_generations_only_adds_live() {
        let metadata = metadata_from(vec![
            history_entry("initialize", 1, None, None),
            history_entry("edit", 2, Some(1), None),
        ]);
        let actual: serde_json::Value = serde_json::from_str(&render_json(&metadata)).unwrap();
        assert_eq!(
            actual,
            serde_json::json!({
                "1": {"parent": null, "created": "1970-01-01T00:01:41Z",
                      "last_live": "1970-01-01T00:01:42Z",
                      "description": "initialized new environment", "live": false},
                "2": {"parent": "1", "created": "1970-01-01T00:01:42Z", "last_live": null,
                      "description": "manually edited the manifest", "live": true},
            })
        );
    }

    /// With only a deferred first generation nothing is live,
    /// and the output says so with `live: false` on every generation.
    #[test]
    fn json_marks_no_generation_live_without_a_live_generation() {
        let metadata = metadata_from(vec![history_entry("initialize", 1, None, Some(false))]);
        let json = render_json(&metadata);
        assert!(live_ids(&json).is_empty());
        let value: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(value["1"]["live"], false);
    }
}
