use std::fmt;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Instant;

use crossterm::style::{ResetColor, Stylize};
use tracing::{debug, error};
use tracing_indicatif::util::FilteredFormatFields;
use tracing_subscriber::fmt::format::Writer;
use tracing_subscriber::fmt::time::FormatTime;
use tracing_subscriber::prelude::*;
use tracing_subscriber::reload::Handle;
use tracing_subscriber::util::SubscriberInitExt;
use tracing_subscriber::{EnvFilter, Registry, filter};

use crate::commands::Verbosity;
use crate::utils::init::logger::indicatif::{PRINT_WHEN_NON_INTERACTIVE_TAG, PROGRESS_TAG};
use crate::utils::message::stderr_supports_color;
use crate::utils::metrics::MetricsLayer;

static LOGGER_HANDLE: OnceLock<Handle<EnvFilter, Registry>> = OnceLock::new();

pub(crate) fn init_logger(verbosity: Option<Verbosity>) {
    let verbosity = verbosity.unwrap_or_default();

    let log_filter = match verbosity {
        // Show only errors
        Verbosity::Quiet => "off,flox=error",
        // Only show warnings, and user facing messages
        Verbosity::Verbose(0) => "warn,flox::utils::message=info",
        // Show internal info logs
        Verbosity::Verbose(1) => {
            "warn,flox=info,flox-rust-sdk=info,flox-core=info,flox::utils::message=debug"
        },
        // Show debug logs from our libraries
        Verbosity::Verbose(2) => "warn,flox=debug,flox-rust-sdk=debug,flox-core=debug",
        // Show trace logs from our libraries
        Verbosity::Verbose(3) => "warn,flox=trace,flox-rust-sdk=trace,flox-core=trace",
        // Show trace for all libraries
        Verbosity::Verbose(_) => "trace",
    };

    let filter_handle = LOGGER_HANDLE.get_or_init(|| {
        let (subscriber, reload_handle) = create_registry_and_filter_reload_handle();
        subscriber.init();
        reload_handle
    });

    update_filters(filter_handle, log_filter);
}

pub fn update_filters(filter_handle: &Handle<EnvFilter, Registry>, log_filter: &str) {
    let result = filter_handle.modify(|layer| {
        match EnvFilter::try_from_default_env().or_else(|_| EnvFilter::try_new(log_filter)) {
            Ok(new_filter) => {
                // Apply last so even an explicit RUST_LOG directive cannot
                // suppress messages emitted by message::unconditional.
                *layer = new_filter.add_directive(
                    "flox::utils::message::unconditional=info"
                        .parse()
                        .expect("valid unconditional message directive"),
                );
            },
            Err(err) => {
                error!("Updating logger filter failed: {}", err);
            },
        };
    });
    if let Err(err) = result {
        error!("Updating logger filter failed: {}", err);
    }
}

/// A timer for the debug log layer that colours the timestamp based on the
/// gap since the previous log line:
///   ≥ 500 ms → red    (significant delay worth investigating)
///   ≥ 100 ms → yellow (noticeable pause)
///   < 100 ms → no colour
///
/// When ANSI is disabled (piped output) the timestamp is written plain.
#[derive(Debug, Clone)]
struct DeltaTimer {
    // TODO: do we need Arc and Mutex?
    last: Arc<Mutex<Option<Instant>>>,
    use_colors: bool,
}

impl DeltaTimer {
    fn new(use_colors: bool) -> Self {
        Self {
            last: Arc::new(Mutex::new(None)),
            use_colors,
        }
    }
}

impl FormatTime for DeltaTimer {
    fn format_time(&self, w: &mut Writer<'_>) -> fmt::Result {
        let now = Instant::now();
        let ts = chrono::Local::now().format("%H:%M:%S%.3f");
        let delta_ms = match self.last.lock() {
            Ok(mut guard) => {
                let ms = guard.map(|prev| now.duration_since(prev).as_millis());
                *guard = Some(now);
                ms
            },
            Err(_) => None,
        };

        if self.use_colors {
            // ResetColor clears dim styling applied by tracing-subscriber so
            // the highlighted timestamps are bright, not faint.
            // It must be a separate write before the colour — chaining .reset()
            // on the same StyledContent puts the Reset attribute before the
            // colour in crossterm's output, which clears the colour.
            match delta_ms {
                Some(ms) if ms >= 500 => {
                    write!(w, "{}{}", ResetColor, ts.to_string().red().bold())
                },
                Some(ms) if ms >= 100 => {
                    write!(w, "{}{}", ResetColor, ts.to_string().yellow().bold())
                },
                _ => write!(w, "{}", ts),
            }
        } else {
            write!(w, "{}", ts)
        }
    }
}

pub fn create_registry_and_filter_reload_handle() -> (
    impl tracing_subscriber::layer::SubscriberExt,
    Handle<EnvFilter, Registry>,
) {
    debug!("Initializing logger (how are you seeing this?)");

    let (progress_layer, writer) = indicatif::progress_layer();
    let progress_message_layer =
        indicatif::spinners_hidden().then(indicatif::progress_message_layer);
    // The first time this layer is set it establishes an upper boundary for `log` verbosity.
    // If you try to `modify` this layer later, `log` will not accept any higher verbosity events.
    //
    // Before we used to replace both the fmt layer _and_ this layer.
    // That purged enough internal state to reset the `log` verbosity filter.
    // For simplicity, we'll now just set the filter to `trace`,
    // and then modify it later to the actual level below.
    // Logs are being passed through by the `log` crate and correctly filtered by `tracing`.
    let filter = tracing_subscriber::filter::EnvFilter::try_new("trace").unwrap();

    let (filter, filter_reload_handle) = tracing_subscriber::reload::Layer::new(filter);
    let use_colors = stderr_supports_color();

    // Tracing layer that handles user facing messages.
    // That is messages that are produced by the `crate::utils::message` module,
    // and target the flox _user_, rather than revealing internals.
    let message_fmt = tracing_subscriber::fmt::format()
        .compact()
        .without_time()
        .with_level(false)
        .with_target(false);
    let message_layer = tracing_subscriber::fmt::layer()
        .with_writer(writer.clone())
        .with_ansi(use_colors)
        // Without this, colored output is broken,
        // see https://github.com/tokio-rs/tracing/issues/3369
        .with_ansi_sanitization(false)
        .event_format(message_fmt)
        .with_filter(filter::filter_fn(|meta| {
            meta.target().starts_with("flox::utils::message")
        }));

    // Tracing layer that handles all other logs.
    //
    // Span data is added to _all_ events within them, and "stack" if multiple spans are active.
    // While the JSON formatter seems to support to suppress this span information,
    // the same is not possible with either of the other builtin formatters.
    //
    // An existing issue on that upstream appears not to have active development:
    // <https://github.com/tokio-rs/tracing/issues/3254>
    //
    // What is possible however is to filter out the _"progress" fields_,
    // so that spans are still printed but we don't repeat the messages.
    // That is using the `FilteredFormatFields` utility from `tracing_indicative`,
    // which is a visitor implementation that just drops fields based on a filter function,
    // here: a test for the names of the fields that control progress output.
    let log_layer = tracing_subscriber::fmt::layer()
        .with_writer(writer.clone())
        .with_ansi(use_colors)
        // Without this, colored output is broken,
        // see https://github.com/tokio-rs/tracing/issues/3369
        .with_ansi_sanitization(false)
        .with_timer(DeltaTimer::new(use_colors))
        .map_fmt_fields(|format| {
            FilteredFormatFields::new(format, |field| {
                ![PROGRESS_TAG, PRINT_WHEN_NON_INTERACTIVE_TAG].contains(&field.name())
            })
        })
        .with_filter(filter::filter_fn(|meta| {
            !meta.target().starts_with("flox::utils::message")
        }));

    // The combined layer that handles tracing events and formats them,
    // either for user facing messages or for internal logs.
    // The verbosity of these logs is controlled by the `filter` env filter.
    let combined_log_layer = log_layer.and_then(message_layer).with_filter(filter);

    let metrics_layer = MetricsLayer::new();
    let sentry_layer = sentry::integrations::tracing::layer().enable_span_attributes();
    // Filtered layer must come first.
    // This appears to be the only way to avoid logs of the `flox_command` trace
    // which is processed by the `log_layer` irrespective of the filter applied to it.
    // My current understanding is, that it because the `metrics_layer` (at least) is
    // registering `Interest` for the event and that somehow bypasses the filter?!
    let registry = tracing_subscriber::registry()
        .with(combined_log_layer)
        .with(progress_layer)
        .with(progress_message_layer)
        .with(metrics_layer)
        .with(sentry_layer);

    (registry, filter_reload_handle)
}

// region: indicatif
mod indicatif {
    use std::fmt::{self, Display, Write};

    use indicatif::{ProgressDrawTarget, ProgressState, ProgressStyle};
    use tracing::field::{Field, Visit};
    use tracing::span::{Attributes, Id};
    use tracing::{Metadata, Subscriber, info};
    use tracing_indicatif::IndicatifWriter;
    use tracing_subscriber::field::RecordFields;
    use tracing_subscriber::fmt::FormatFields;
    use tracing_subscriber::fmt::format::Writer;
    use tracing_subscriber::layer::{Context, Layer};
    use tracing_subscriber::registry;

    pub(super) const PROGRESS_TAG: &str = "progress";
    /// Prints the progress of a span as a message when spinners are hidden, so
    /// that, for example, agents and CI logs show what is taking so long.
    ///
    /// The message is read when the span is created, so it has to be set then
    /// rather than recorded later.
    ///
    /// Only set this on spans that are very likely to be slow.
    /// Printing quick ones adds noise to scripts, and breaks those that merge
    /// stderr into stdout.
    pub(super) const PRINT_WHEN_NON_INTERACTIVE_TAG: &str = "print_when_non_interactive";
    /// Under `flox::utils::message` so the message layer shows it.
    const PROGRESS_MESSAGE_TARGET: &str = "flox::utils::message::progress";

    #[derive(Clone, Debug, Default)]
    struct ProgressVisitor {
        message: Option<String>,
        print_when_non_interactive: bool,
    }
    impl Display for ProgressVisitor {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            if let Some(message) = &self.message {
                write!(f, "{message}")
            } else {
                write!(f, "👻 How can you see me?")
            }
        }
    }
    impl Visit for ProgressVisitor {
        fn record_debug(&mut self, field: &Field, value: &dyn fmt::Debug) {
            self.record_str(field, &format!("{:?}", value));
        }

        fn record_bool(&mut self, field: &Field, value: bool) {
            if field.name() == PRINT_WHEN_NON_INTERACTIVE_TAG {
                self.print_when_non_interactive = value;
            }
        }

        fn record_str(&mut self, field: &Field, value: &str) {
            if field.name() == PROGRESS_TAG {
                self.message = Some(value.to_string());
            }
        }
    }

    fn has_progress(meta: &Metadata<'_>) -> bool {
        meta.fields().field(PROGRESS_TAG).is_some()
    }

    pub fn progress_layer<S>() -> (impl tracing_subscriber::Layer<S>, IndicatifWriter)
    where
        S: Subscriber + for<'span> registry::LookupSpan<'span> + 'static,
    {
        struct Formatter;
        impl<'writer> FormatFields<'writer> for Formatter {
            /// Format the provided `fields` to the provided [`Writer`], returning a result.
            fn format_fields<R: RecordFields>(
                &self,
                mut writer: Writer<'writer>,
                fields: R,
            ) -> fmt::Result {
                let mut visitor = ProgressVisitor::default();
                fields.record(&mut visitor);

                write!(&mut writer, "{visitor}")?;

                Ok(())
            }
        }

        // The progress bar style, a spinner the progress message
        // and the elapsed time if it's running longer than 1 second.
        let style =
            ProgressStyle::with_template("{span_child_prefix}{spinner} {span_fields} {wide_msg}")
                .unwrap()
                .with_key(
                    "elapsed",
                    |state: &ProgressState, writer: &mut dyn Write| {
                        if state.elapsed() > std::time::Duration::from_secs(1) {
                            let seconds = state.elapsed().as_secs();
                            let sub_seconds = (state.elapsed().as_millis() % 1000) / 100;
                            let _ = writer.write_str(&format!("{}.{}s", seconds, sub_seconds));
                        }
                    },
                );

        let layer = tracing_indicatif::IndicatifLayer::new()
            .with_progress_style(style)
            .with_span_field_formatter(Formatter);

        let writer = layer.get_stderr_writer();

        let filtered = layer.with_filter(tracing_subscriber::filter::FilterFn::new(has_progress));

        (filtered, writer)
    }

    /// Whether indicatif hides spinners, e.g. because stderr isn't a terminal.
    pub fn spinners_hidden() -> bool {
        ProgressDrawTarget::stderr().is_hidden()
    }

    /// Progress text of a span that has not been entered yet.
    #[derive(Clone, Debug)]
    struct PendingProgress(String);

    /// Prints progress marked with [PRINT_WHEN_NON_INTERACTIVE_TAG] as a message
    /// when its span is first entered.
    #[derive(Clone, Debug)]
    struct ProgressMessageLayer;

    impl<S> Layer<S> for ProgressMessageLayer
    where
        S: Subscriber + for<'span> registry::LookupSpan<'span>,
    {
        fn on_new_span(&self, attrs: &Attributes<'_>, id: &Id, ctx: Context<'_, S>) {
            let mut visitor = ProgressVisitor::default();
            attrs.record(&mut visitor);
            if !visitor.print_when_non_interactive {
                return;
            }
            if let (Some(message), Some(span)) = (visitor.message, ctx.span(id)) {
                span.extensions_mut().insert(PendingProgress(message));
            }
        }

        fn on_enter(&self, id: &Id, ctx: Context<'_, S>) {
            // Async spans are entered on every poll, so the text is removed.
            // Bound separately to release the lock on the extensions,
            // which the layers that handle the event need.
            let pending = ctx
                .span(id)
                .and_then(|span| span.extensions_mut().remove::<PendingProgress>());

            if let Some(PendingProgress(message)) = pending {
                info!(target: PROGRESS_MESSAGE_TARGET, "{message}");
            }
        }
    }

    pub fn progress_message_layer<S>() -> impl Layer<S>
    where
        S: Subscriber + for<'span> registry::LookupSpan<'span>,
    {
        ProgressMessageLayer.with_filter(tracing_subscriber::filter::FilterFn::new(has_progress))
    }

    #[cfg(test)]
    mod tests {
        use flox_rust_sdk::utils::logging::test_helpers::CollectingWriter;
        use tracing::info_span;
        use tracing_subscriber::Layer;
        use tracing_subscriber::filter::filter_fn;
        use tracing_subscriber::layer::SubscriberExt;

        use super::{PROGRESS_MESSAGE_TARGET, progress_message_layer};

        #[test]
        fn prints_marked_progress_once_per_span() {
            let writer = CollectingWriter::default();
            let message_layer = tracing_subscriber::fmt::layer()
                .with_writer(writer.clone())
                .compact()
                .without_time()
                .with_level(false)
                .with_target(false)
                .with_filter(filter_fn(|meta| meta.target() == PROGRESS_MESSAGE_TARGET));
            let subscriber = tracing_subscriber::registry()
                .with(message_layer)
                .with(progress_message_layer());

            tracing::subscriber::with_default(subscriber, || {
                let outer = info_span!(
                    "outer",
                    progress = "Outer",
                    print_when_non_interactive = true
                );
                let unmarked = info_span!("unmarked", progress = "Unmarked");
                outer.in_scope(|| {
                    unmarked.in_scope(|| {
                        info_span!(
                            "inner",
                            progress = format!("Inner {}", 1),
                            print_when_non_interactive = true
                        )
                        .in_scope(|| {});
                    })
                });
                outer.in_scope(|| {});
                let _never_entered = info_span!(
                    "never_entered",
                    progress = "Never entered",
                    print_when_non_interactive = true
                );
            });

            assert_eq!(writer.to_string(), "Outer\nInner 1\n");
        }
    }
}
// endregion: indicatif
