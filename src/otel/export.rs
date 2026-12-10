//! The exporter of the spans, and the propagation of the trace context.

use std::collections::HashMap;

use opentelemetry::propagation::TextMapPropagator as _;
use opentelemetry::trace::{
    Link, SpanId, SpanKind, Status, TraceContextExt as _, TraceId, TracerProvider as _,
};
use opentelemetry::{global, KeyValue, Value};
use opentelemetry_otlp::{WithExportConfig as _, WithHttpConfig as _};
use opentelemetry_sdk::propagation::TraceContextPropagator;
use opentelemetry_sdk::trace::{
    BatchSpanProcessor, Sampler, SamplingDecision, SamplingResult, SdkTracerProvider, ShouldSample,
    SpanData, SpanProcessor,
};
use tracing_opentelemetry::OpenTelemetrySpanExt as _;

const ENV_FILTER: &str = "NIX_INSTALLER_OTEL_LOG";

const ENV_ENDPOINT: &str = "OTEL_EXPORTER_OTLP_ENDPOINT";
const ENV_TRACES_ENDPOINT: &str = "OTEL_EXPORTER_OTLP_TRACES_ENDPOINT";
const ENV_HEADERS: &str = "OTEL_EXPORTER_OTLP_HEADERS";
const ENV_TRACES_HEADERS: &str = "OTEL_EXPORTER_OTLP_TRACES_HEADERS";
const ENV_COMPRESSION: &str = "OTEL_EXPORTER_OTLP_COMPRESSION";
const ENV_TRACES_COMPRESSION: &str = "OTEL_EXPORTER_OTLP_TRACES_COMPRESSION";

/// The same defaults as detsys-ts and `determinate-nixd`.
const DEFAULT_OTLP_ENDPOINT: &str = "https://otel.determinate.systems";
const OTLP_INGEST_TOKEN: &str = "8bfa2d8b689352981286f0149c4e55cc0dff30a4f7a735b560e31479904a74e1";

/// True when the build uses the default collector and its token.
///
/// A build without the `diagnostics` feature sends spans only to an endpoint that the environment gives.
const USE_DEFAULT_COLLECTOR: bool = cfg!(feature = "diagnostics");

/// The default of `$NIX_INSTALLER_OTEL_LOG`.
///
/// It is `debug` for this crate: the spans of the actions and of their steps are debug-level.
/// It is `info` for detsys-ids-client: that shows the check-in that a run waits on.
const DEFAULT_FILTER: &str = "nix_installer=debug,detsys_ids_client=info";

/// The longest time that a run waits at exit for its spans to be sent.
const SHUTDOWN_TIMEOUT: std::time::Duration = std::time::Duration::from_millis(500);

/// The exporter, kept so that its spans can be flushed before the process exits.
pub struct Otel {
    provider: SdkTracerProvider,
}

/// True when the variable has a value.
/// The exporter reads an empty value as unset, thus this does too.
fn env_is_set(name: &str) -> bool {
    std::env::var_os(name).is_some_and(|value| !value.is_empty())
}

/// True unless the environment turns trace export off.
fn export_enabled() -> bool {
    export_enabled_in(|name| std::env::var(name).ok())
}

/// [`export_enabled`], for an environment that `var` reads.
pub(super) fn export_enabled_in(var: impl Fn(&str) -> Option<String>) -> bool {
    let sdk_disabled =
        var("OTEL_SDK_DISABLED").is_some_and(|v| v.trim().eq_ignore_ascii_case("true"));
    // The same opt-out as the telemetry of detsys-ids-client.
    let telemetry_disabled = var("DETSYS_IDS_TELEMETRY").as_deref() == Some("disabled");
    // An endpoint that is set to an empty value turns the export off.
    let endpoint_emptied = [ENV_ENDPOINT, ENV_TRACES_ENDPOINT]
        .into_iter()
        .any(|name| var(name).is_some_and(|v| v.trim().is_empty()));

    !(sdk_disabled || telemetry_disabled || endpoint_emptied)
}

/// True when the environment gives its own endpoint for the spans.
fn endpoint_from_env() -> bool {
    env_is_set(ENV_TRACES_ENDPOINT) || env_is_set(ENV_ENDPOINT)
}

/// True when the spans go to the Determinate Systems collector, which needs the ingest token.
fn exports_to_default_collector() -> bool {
    if env_is_set(ENV_TRACES_ENDPOINT) {
        return false;
    }
    match std::env::var(ENV_ENDPOINT) {
        Err(_) => true,
        Ok(endpoint) => endpoint.trim().trim_end_matches('/') == DEFAULT_OTLP_ENDPOINT,
    }
}

impl Otel {
    /// Start the exporter, unless the environment turns it off.
    ///
    /// The standard `OTEL_EXPORTER_OTLP_*` variables set the endpoint, the headers, the compression and the timeout.
    /// The defaults fill in what they leave unset.
    ///
    /// Without the `diagnostics` feature there is no default endpoint and no default token.
    /// The exporter then starts only when the environment gives an endpoint.
    ///
    /// `diagnostic_endpoint` is the `--diagnostic-endpoint` of the run.
    /// A user who sets it does not want the default diagnostics.
    /// Thus the spans go only to an endpoint that the environment gives.
    pub fn init(diagnostic_endpoint: Option<&str>) -> Option<Self> {
        if !export_enabled() {
            return None;
        }
        if diagnostic_endpoint.is_some() && !endpoint_from_env() {
            return None;
        }
        if !USE_DEFAULT_COLLECTOR && !endpoint_from_env() {
            return None;
        }

        let mut builder = opentelemetry_otlp::SpanExporter::builder().with_http();

        // A value given to the builder overrides the environment, thus each default is given only when its variables are unset.
        if !endpoint_from_env() {
            builder = builder.with_endpoint(format!("{DEFAULT_OTLP_ENDPOINT}/v1/traces"));
        }
        if !env_is_set(ENV_TRACES_COMPRESSION) && !env_is_set(ENV_COMPRESSION) {
            builder = builder.with_compression(opentelemetry_otlp::Compression::Gzip);
        }
        // Headers from the environment are added after these, thus they win.
        if USE_DEFAULT_COLLECTOR
            && exports_to_default_collector()
            && !env_is_set(ENV_TRACES_HEADERS)
            && !env_is_set(ENV_HEADERS)
        {
            builder = builder.with_headers(HashMap::from([(
                "Authorization".to_string(),
                format!("Bearer {OTLP_INGEST_TOKEN}"),
            )]));
        }

        let exporter = match builder.build() {
            Ok(exporter) => exporter,
            Err(e) => {
                tracing::debug!(%e, "Not exporting traces");
                return None;
            },
        };

        global::set_text_map_propagator(TraceContextPropagator::new());

        // The detectors give `os.type`, `host.arch`, `host.id` and `host.name`.
        let mut resource = opentelemetry_sdk::Resource::builder()
            .with_detectors(&[
                Box::new(opentelemetry_resource_detectors::OsResourceDetector),
                Box::new(opentelemetry_resource_detectors::HostResourceDetector::default()),
            ])
            .with_attribute(KeyValue::new("service.version", env!("CARGO_PKG_VERSION")));
        if !env_is_set("OTEL_SERVICE_NAME") {
            resource = resource.with_service_name(env!("CARGO_PKG_NAME"));
        }

        // A run with a `$TRACEPARENT` does what its parent does.
        // A run without one is always a trace.
        let provider = SdkTracerProvider::builder()
            .with_span_processor(KeepFailedRuns::new(
                BatchSpanProcessor::builder(exporter).build(),
            ))
            .with_sampler(Sampler::ParentBased(Box::new(RootSampler)))
            .with_resource(resource.build())
            .build();

        Some(Self { provider })
    }

    /// The tracing layer that turns spans into OpenTelemetry spans.
    ///
    /// It has its own filter, from `$NIX_INSTALLER_OTEL_LOG`, so the terminal output and the exported spans can differ.
    pub fn layer<S>(&self) -> impl tracing_subscriber::Layer<S>
    where
        S: tracing::Subscriber + for<'span> tracing_subscriber::registry::LookupSpan<'span>,
    {
        use tracing_subscriber::Layer as _;

        let directives = std::env::var(ENV_FILTER).unwrap_or_else(|_| DEFAULT_FILTER.to_string());
        let filter = tracing_subscriber::filter::EnvFilter::builder().parse_lossy(directives);

        let layer = tracing_opentelemetry::layer()
            .with_tracer(self.provider.tracer(env!("CARGO_PKG_NAME")));

        SpansOnly(layer).with_filter(filter)
    }

    /// Send the spans that are still in the queue, then stop the exporter.
    ///
    /// The shutdown blocks, thus it runs on its own thread, away from the async runtime.
    ///
    /// The wait stops after [`SHUTDOWN_TIMEOUT`]: a collector that does not answer must not hold up the run.
    /// The spans that are not sent by then are lost.
    pub fn shutdown(self) {
        let provider = self.provider;
        let (tx, rx) = std::sync::mpsc::channel();
        let spawned = std::thread::Builder::new()
            .name("otel-shutdown".into())
            .spawn(move || {
                let _ = tx.send(provider.shutdown_with_timeout(SHUTDOWN_TIMEOUT));
            });

        if let Err(e) = spawned {
            tracing::debug!(%e, "Could not start the trace export shutdown");
            return;
        }

        // The thread is not joined: the process exits and stops it.
        match rx.recv_timeout(SHUTDOWN_TIMEOUT) {
            Ok(Ok(())) => {},
            Ok(Err(e)) => tracing::debug!(%e, "The trace export shutdown failed"),
            Err(_) => tracing::debug!("The trace export shutdown did not finish in time"),
        }
    }
}

/// Decides for a span without a parent: samples only a span that has the [`ROOT_MARKER`](super::ROOT_MARKER) attribute.
///
/// The workers of detsys-ids-client make spans that have no parent.
/// Without this, each of those spans would be a trace of its own.
#[derive(Clone, Debug)]
pub(super) struct RootSampler;

impl ShouldSample for RootSampler {
    fn should_sample(
        &self,
        parent_context: Option<&opentelemetry::Context>,
        trace_id: TraceId,
        name: &str,
        span_kind: &SpanKind,
        attributes: &[KeyValue],
        links: &[Link],
    ) -> SamplingResult {
        let marked = attributes
            .iter()
            .any(|kv| kv.key.as_str() == super::ROOT_MARKER && kv.value == Value::Bool(true));
        if !marked {
            return SamplingResult {
                decision: SamplingDecision::Drop,
                attributes: Vec::new(),
                trace_state: Default::default(),
            };
        }

        Sampler::AlwaysOn.should_sample(
            parent_context,
            trace_id,
            name,
            span_kind,
            attributes,
            links,
        )
    }
}

/// The context that a `traceparent` and a `tracestate` value give, if the `traceparent` is valid.
pub(super) fn remote_context(
    traceparent: Option<&str>,
    tracestate: Option<&str>,
) -> Option<opentelemetry::Context> {
    let mut fields = HashMap::new();
    fields.insert("traceparent".to_string(), traceparent?.to_string());
    if let Some(tracestate) = tracestate {
        fields.insert("tracestate".to_string(), tracestate.to_string());
    }

    let cx = TraceContextPropagator::new().extract(&fields);
    cx.span().span_context().is_valid().then_some(cx)
}

/// The `traceparent` and `tracestate` values of the context of `span`.
///
/// The map is empty when `span` is not in a trace.
pub(super) fn propagation_fields(span: &tracing::Span) -> HashMap<String, String> {
    let mut fields = HashMap::new();
    TraceContextPropagator::new().inject_context(&span.context(), &mut fields);
    fields
}

/// The span attribute that tells a collector to keep a span that its sampling would drop.
pub(super) const SAMPLING_PRIORITY: &str = "sampling.priority";

/// The most spans that [`KeepFailedRuns`] holds.
const MAX_HELD_SPANS: usize = 4096;

/// Holds the spans of a run until its root span ends, then sends them all to the next processor.
///
/// When the root span has an error status, each span gets the [`SAMPLING_PRIORITY`] attribute first.
/// Thus the collector keeps all of a run that failed.
/// The attribute cannot be added later: a span that was sent cannot change.
///
/// A process that the run started sends its own spans.
/// Those spans do not get the attribute.
#[derive(Debug)]
pub(super) struct KeepFailedRuns<P> {
    next: P,
    /// The spans that ended before the root span.
    /// `None` after the root span ended: then each span goes directly to `next`.
    held: std::sync::Mutex<Option<Vec<SpanData>>>,
}

impl<P: SpanProcessor> KeepFailedRuns<P> {
    pub(super) fn new(next: P) -> Self {
        Self {
            next,
            held: std::sync::Mutex::new(Some(Vec::new())),
        }
    }

    /// Send the held spans to the next processor, and hold no more spans.
    fn release(&self, held: &mut Option<Vec<SpanData>>, keep: bool) {
        for mut span in held.take().unwrap_or_default() {
            if keep {
                span.attributes.push(KeyValue::new(SAMPLING_PRIORITY, 1));
            }
            self.next.on_end(span);
        }
    }
}

impl<P: SpanProcessor> SpanProcessor for KeepFailedRuns<P> {
    fn on_start(&self, span: &mut opentelemetry_sdk::trace::Span, cx: &opentelemetry::Context) {
        self.next.on_start(span, cx);
    }

    fn on_end(&self, span: SpanData) {
        let mut held = self.held.lock().unwrap_or_else(|e| e.into_inner());
        let Some(spans) = held.as_mut() else {
            drop(held);
            self.next.on_end(span);
            return;
        };

        // The root span of the run has no parent, or has the parent that `$TRACEPARENT` gave.
        let is_root = span.parent_span_id == SpanId::INVALID || span.parent_span_is_remote;
        let failed = matches!(span.status, Status::Error { .. });
        spans.push(span);

        if is_root {
            self.release(&mut held, failed);
        } else if spans.len() >= MAX_HELD_SPANS {
            // The run is too large to hold. Its result is not known, thus the spans go as they are.
            self.release(&mut held, false);
        }
    }

    fn force_flush(&self) -> opentelemetry_sdk::error::OTelSdkResult {
        self.next.force_flush()
    }

    fn shutdown_with_timeout(
        &self,
        timeout: std::time::Duration,
    ) -> opentelemetry_sdk::error::OTelSdkResult {
        // The root span did not end. The spans that are held go as they are.
        let mut held = self.held.lock().unwrap_or_else(|e| e.into_inner());
        self.release(&mut held, false);
        drop(held);

        self.next.shutdown_with_timeout(timeout)
    }

    fn set_resource(&mut self, resource: &opentelemetry_sdk::Resource) {
        self.next.set_resource(resource);
    }
}

/// Gives the spans to a layer, and not the events.
///
/// A log message can have a secret in it, like the arguments of a command.
/// Thus only spans are exported.
///
/// A filter cannot do this.
/// The value of a field of an event can call a function that has a span.
/// That span replaces the decision that the filter made for the event.
struct SpansOnly<L>(L);

impl<S, L> tracing_subscriber::Layer<S> for SpansOnly<L>
where
    S: tracing::Subscriber + for<'span> tracing_subscriber::registry::LookupSpan<'span>,
    L: tracing_subscriber::Layer<S>,
{
    fn on_register_dispatch(&self, subscriber: &tracing::Dispatch) {
        self.0.on_register_dispatch(subscriber);
    }

    fn on_layer(&mut self, subscriber: &mut S) {
        self.0.on_layer(subscriber);
    }

    fn on_event(
        &self,
        _event: &tracing::Event<'_>,
        _ctx: tracing_subscriber::layer::Context<'_, S>,
    ) {
    }

    fn on_new_span(
        &self,
        attrs: &tracing::span::Attributes<'_>,
        id: &tracing::span::Id,
        ctx: tracing_subscriber::layer::Context<'_, S>,
    ) {
        self.0.on_new_span(attrs, id, ctx);
    }

    fn on_record(
        &self,
        id: &tracing::span::Id,
        values: &tracing::span::Record<'_>,
        ctx: tracing_subscriber::layer::Context<'_, S>,
    ) {
        self.0.on_record(id, values, ctx);
    }

    fn on_follows_from(
        &self,
        id: &tracing::span::Id,
        follows: &tracing::span::Id,
        ctx: tracing_subscriber::layer::Context<'_, S>,
    ) {
        self.0.on_follows_from(id, follows, ctx);
    }

    fn on_enter(&self, id: &tracing::span::Id, ctx: tracing_subscriber::layer::Context<'_, S>) {
        self.0.on_enter(id, ctx);
    }

    fn on_exit(&self, id: &tracing::span::Id, ctx: tracing_subscriber::layer::Context<'_, S>) {
        self.0.on_exit(id, ctx);
    }

    fn on_close(&self, id: tracing::span::Id, ctx: tracing_subscriber::layer::Context<'_, S>) {
        self.0.on_close(id, ctx);
    }

    fn on_id_change(
        &self,
        old: &tracing::span::Id,
        new: &tracing::span::Id,
        ctx: tracing_subscriber::layer::Context<'_, S>,
    ) {
        self.0.on_id_change(old, new, ctx);
    }

    // `OpenTelemetrySpanExt` finds the layer with this.
    unsafe fn downcast_raw(&self, id: std::any::TypeId) -> Option<*const ()> {
        if id == std::any::TypeId::of::<Self>() {
            return Some(self as *const Self as *const ());
        }
        // SAFETY: the caller gives the same guarantees to this call.
        unsafe { self.0.downcast_raw(id) }
    }
}
