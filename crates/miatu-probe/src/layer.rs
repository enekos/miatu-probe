//! A `tracing` layer that labels samples with the operation of the span a
//! thread is in (feature `tracing`).

use std::fmt;

use tracing_core::field::{Field, Visit};
use tracing_core::span::{Attributes, Id, Record};
use tracing_core::{Event, Subscriber};
use tracing_subscriber::layer::Context;
use tracing_subscriber::registry::LookupSpan;

use crate::labels;

/// Labels CPU samples with the operation of the outermost span the sampled
/// thread has entered: the span's `operation` or `otel.name` field when it
/// has one, else the span's name.
///
/// ```no_run
/// use tracing_subscriber::prelude::*;
/// tracing_subscriber::registry()
///     .with(miatu_probe::OperationLayer::new())
///     .init();
/// let span = tracing::info_span!("request", operation = "GET /jobs");
/// let _entered = span.enter();
/// // samples taken here carry `operation=GET /jobs`
/// ```
///
/// Spans follow a future from thread to thread (`Instrument`), and so does
/// the label: it is set when a span is entered and cleared when it is left.
/// Only the outermost entered span counts, so an inner `db.query` span does
/// not relabel the request it runs in. [`OperationLayer::fields_only`]
/// restricts labels to spans that name an `operation`, for applications whose
/// outermost spans are not requests.
#[derive(Debug, Clone, Copy, Default)]
pub struct OperationLayer {
    fields_only: bool,
}

impl OperationLayer {
    /// Every span may label; its name stands in when it has no `operation` field.
    #[must_use]
    pub fn new() -> Self {
        Self { fields_only: false }
    }

    /// Only spans with an `operation` or `otel.name` field label samples.
    #[must_use]
    pub fn fields_only(mut self) -> Self {
        self.fields_only = true;
        self
    }
}

/// The interned operation of a span, kept in its extensions.
#[derive(Debug, Clone, Copy)]
struct OperationId(u64);

#[derive(Default)]
struct Named(Option<String>);

impl Visit for Named {
    fn record_str(&mut self, field: &Field, value: &str) {
        if matches!(field.name(), "operation" | "otel.name") {
            self.0 = Some(value.to_owned());
        }
    }

    fn record_debug(&mut self, field: &Field, value: &dyn fmt::Debug) {
        if matches!(field.name(), "operation" | "otel.name") {
            self.0 = Some(format!("{value:?}"));
        }
    }
}

impl<S> tracing_subscriber::Layer<S> for OperationLayer
where
    S: Subscriber + for<'a> LookupSpan<'a>,
{
    fn on_new_span(&self, attrs: &Attributes<'_>, id: &Id, ctx: Context<'_, S>) {
        let mut named = Named::default();
        attrs.record(&mut named);
        let name = match named.0 {
            Some(name) => name,
            None if self.fields_only => return,
            None => attrs.metadata().name().to_owned(),
        };
        if let Some(span) = ctx.span(id) {
            span.extensions_mut()
                .insert(OperationId(labels::intern(&name)));
        }
    }

    fn on_record(&self, id: &Id, values: &Record<'_>, ctx: Context<'_, S>) {
        let mut named = Named::default();
        values.record(&mut named);
        if let (Some(name), Some(span)) = (named.0, ctx.span(id)) {
            let mut extensions = span.extensions_mut();
            extensions.remove::<OperationId>();
            extensions.insert(OperationId(labels::intern(&name)));
        }
    }

    fn on_enter(&self, id: &Id, ctx: Context<'_, S>) {
        if let Some(operation) = operation_of(id, &ctx) {
            labels::enter(operation);
        }
    }

    fn on_exit(&self, id: &Id, ctx: Context<'_, S>) {
        if let Some(operation) = operation_of(id, &ctx) {
            labels::exit(operation);
        }
    }

    fn on_event(&self, _event: &Event<'_>, _ctx: Context<'_, S>) {}
}

fn operation_of<S>(id: &Id, ctx: &Context<'_, S>) -> Option<u64>
where
    S: Subscriber + for<'a> LookupSpan<'a>,
{
    let span = ctx.span(id)?;
    let extensions = span.extensions();
    extensions.get::<OperationId>().map(|operation| operation.0)
}

#[cfg(all(
    test,
    any(target_os = "linux", target_os = "macos"),
    any(target_arch = "x86_64", target_arch = "aarch64")
))]
mod tests {
    use tracing_subscriber::prelude::*;

    use super::*;

    #[test]
    fn the_outermost_span_labels_the_thread() {
        let subscriber = tracing_subscriber::registry().with(OperationLayer::new());
        tracing::subscriber::with_default(subscriber, || {
            let request = tracing::info_span!("request", operation = "layer-test GET /a");
            let entered = request.enter();
            let current = labels::name(labels::current_in_handler());
            assert_eq!(current.as_deref(), Some("layer-test GET /a"));
            {
                let _query = tracing::info_span!("layer-test-query").entered();
                let current = labels::name(labels::current_in_handler());
                assert_eq!(current.as_deref(), Some("layer-test GET /a"));
            }
            drop(entered);
            assert_eq!(labels::current_in_handler(), 0);

            let _plain = tracing::info_span!("layer-test-plain").entered();
            let current = labels::name(labels::current_in_handler());
            assert_eq!(current.as_deref(), Some("layer-test-plain"));
        });
    }

    #[test]
    fn fields_only_ignores_unnamed_spans() {
        let subscriber = tracing_subscriber::registry().with(OperationLayer::new().fields_only());
        tracing::subscriber::with_default(subscriber, || {
            let _plain = tracing::info_span!("layer-test-unnamed").entered();
            assert_eq!(labels::current_in_handler(), 0);
            let _named = tracing::info_span!("x", otel.name = "layer-test-otel").entered();
            let current = labels::name(labels::current_in_handler());
            assert_eq!(current.as_deref(), Some("layer-test-otel"));
        });
    }
}
