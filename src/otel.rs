/*! OpenTelemetry trace export.

The spans of this crate are [`tracing`] spans.
[`Otel`] exports them as OpenTelemetry spans.

Export is on by default, to the Determinate Systems collector, with gzip.
The standard `OTEL_*` variables override each default.
A build without the `diagnostics` feature has no default collector: it exports only when `OTEL_EXPORTER_OTLP_ENDPOINT` or `OTEL_EXPORTER_OTLP_TRACES_ENDPOINT` is set.

Export is off when `OTEL_SDK_DISABLED=true`, when `OTEL_EXPORTER_OTLP_ENDPOINT` or `OTEL_EXPORTER_OTLP_TRACES_ENDPOINT` is set to an empty value, or when `DETSYS_IDS_TELEMETRY=disabled`.

One run of `nix-installer` is one trace.
The parent of the run comes from `$TRACEPARENT` (and `$TRACESTATE`), so a program that runs `nix-installer` sees the run in its own trace.
Each process that `nix-installer` starts gets a `$TRACEPARENT` too.

The spans of a run are sent when the run ends.
When the run failed, each span has `sampling.priority = 1`, so the collector keeps all of the run.

The debug-level spans of this crate are exported, with their fields.
Log messages are not exported: a message can have a secret in it.
For the same reason, an error is recorded as its type name and its [`ErrorDiagnostic`](crate::error::ErrorDiagnostic) text, and not as its message.
*/

#[cfg(test)]
mod tests;

use std::collections::HashMap;
use std::process::{ExitStatus, Output};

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
use tracing::Instrument as _;
use tracing_opentelemetry::OpenTelemetrySpanExt as _;

const ENV_TRACEPARENT: &str = "TRACEPARENT";
const ENV_TRACESTATE: &str = "TRACESTATE";

/// The attribute that lets a span without a parent start a trace.
/// Give it to a root span as a field: `detsys.trace_root = true`.
pub(crate) const ROOT_MARKER: &str = "detsys.trace_root";

/// The attribute that has the operation of an action span: `plan`, `execute`, or `revert`.
pub(crate) const ACTION_OPERATION: &str = "nix_installer.action.operation";

/// The value of `error.type` for an error that has no known type.
pub(crate) const ERROR_TYPE_OTHER: &str = "_OTHER";

/// Set an attribute on the exported span of `span`.
///
/// The span does not need to have a field with this name.
pub(crate) fn set_attribute(
    span: &tracing::Span,
    key: &'static str,
    value: impl Into<opentelemetry::Value>,
) {
    span.set_attribute(key, value);
}

/// Set the status of `span` to an error of the type `error_type`.
pub(crate) fn record_error(span: &tracing::Span, error_type: &str) {
    span.set_status(opentelemetry::trace::Status::error(""));
    set_attribute(span, "error.type", error_type.to_string());
}

/// Set the status of `span` to an error, if `result` is an error.
pub(crate) fn record_result<T, E: crate::error::ErrorDiagnostic>(
    span: &tracing::Span,
    result: &Result<T, E>,
) {
    if let Err(err) = result {
        record_diagnostic(span, err);
    }
}

/// Run `future` in `span`, and set the status of `span` to an error if the result is an error.
pub(crate) async fn in_span<T, E: crate::error::ErrorDiagnostic>(
    span: tracing::Span,
    future: impl std::future::Future<Output = Result<T, E>>,
) -> Result<T, E> {
    let result = future.instrument(span.clone()).await;
    record_result(&span, &result);
    result
}

/// Set the status of `span` to the error `err`.
pub(crate) fn record_diagnostic<E: crate::error::ErrorDiagnostic + ?Sized>(
    span: &tracing::Span,
    err: &E,
) {
    record_error(span, &err.error_type());
    set_attribute(span, "nix_installer.error.diagnostic", err.diagnostic());
}

/// The root span of a run, named for its subcommand, like `nix-installer install`.
///
/// Its parent is the context that `$TRACEPARENT` gives, if there is one.
pub fn command_span(subcommand: &str) -> tracing::Span {
    let span = tracing::debug_span!(
        parent: None,
        "command",
        detsys.trace_root = true,
        otel.name = %format!("{} {subcommand}", env!("CARGO_PKG_NAME")),
        nix_installer.command = subcommand,
        detsys.invocation_id = tracing::field::Empty,
    );
    if let Ok(invocation_id) = std::env::var("DETSYS_INVOCATION_ID") {
        span.record("detsys.invocation_id", invocation_id);
    }
    set_parent_from_env(&span);

    span
}

/// Record the result of the run on its root span.
///
/// The run failed when it returned an error or a failure exit code.
#[cfg(feature = "cli")]
pub fn record_command_result(span: &tracing::Span, result: &eyre::Result<std::process::ExitCode>) {
    match result {
        Ok(code) if *code == std::process::ExitCode::SUCCESS => {},
        Ok(_) => record_error(span, ERROR_TYPE_OTHER),
        Err(err) => match err.downcast_ref::<crate::NixInstallerError>() {
            Some(err) => record_diagnostic(span, err),
            None => record_error(span, ERROR_TYPE_OTHER),
        },
    }
}

/// Make `$TRACEPARENT` (and `$TRACESTATE`) the parent of `span`.
///
/// Nothing changes when the variable is absent or is not valid.
fn set_parent_from_env(span: &tracing::Span) {
    let cx = remote_context(
        std::env::var(ENV_TRACEPARENT).ok().as_deref(),
        std::env::var(ENV_TRACESTATE).ok().as_deref(),
    );
    if let Some(cx) = cx {
        let _ = span.set_parent(cx);
    }
}

/// The `$TRACEPARENT` and `$TRACESTATE` values that make `span` the parent of a process.
///
/// The list is empty when `span` is not in a trace.
pub(crate) fn propagation_env(span: &tracing::Span) -> Vec<(&'static str, String)> {
    propagation(span, [ENV_TRACEPARENT, ENV_TRACESTATE])
}

/// The `traceparent` and `tracestate` headers that make `span` the parent of an HTTP request.
///
/// The list is empty when `span` is not in a trace.
fn propagation_headers(span: &tracing::Span) -> Vec<(&'static str, String)> {
    propagation(span, ["traceparent", "tracestate"])
}

/// The trace context of `span`, with the given names for `traceparent` and `tracestate`.
fn propagation(span: &tracing::Span, names: [&'static str; 2]) -> Vec<(&'static str, String)> {
    let fields = propagation_fields(span);

    names
        .into_iter()
        .zip(["traceparent", "tracestate"])
        .filter_map(|(name, field)| Some((name, fields.get(field)?.clone())))
        .filter(|(_, value)| !value.is_empty())
        .collect()
}

/// Tells if a URL is for a server of Determinate Systems.
///
/// Only those servers get the trace context of a request.
fn is_detsys_url(url: &url::Url) -> bool {
    const DOMAINS: [&str; 2] = ["determinate.systems", "flakehub.com"];

    let Some(host) = url.host_str() else {
        return false;
    };

    url.scheme() == "https"
        && DOMAINS.iter().any(|domain| {
            host == *domain
                || host
                    .strip_suffix(domain)
                    .is_some_and(|prefix| prefix.ends_with('.'))
        })
}

/// The name of the program of a command, without its directory, like `launchctl`.
pub(crate) fn program_name(program: &std::ffi::OsStr) -> String {
    std::path::Path::new(program)
        .file_name()
        .unwrap_or(program)
        .to_string_lossy()
        .to_string()
}

/// The span of one process, named for its program, like `launchctl`.
///
/// The arguments are not recorded: they can have a secret in them.
fn process_span(program: &std::ffi::OsStr) -> tracing::Span {
    let name = program_name(program);

    tracing::debug_span!(
        "process",
        otel.name = %name,
        process.executable.name = %name,
    )
}

/// Record how the process ended.
///
/// The span has an error status when the process does not start, or does not exit with zero.
/// The type of the error is the exit code, or `signal` when a signal stopped the process.
pub(crate) fn record_exit(span: &tracing::Span, status: Result<&ExitStatus, &std::io::Error>) {
    match status {
        Ok(status) => {
            if let Some(code) = status.code() {
                set_attribute(span, "process.exit.code", i64::from(code));
            }
            if !status.success() {
                match status.code() {
                    Some(code) => record_error(span, &code.to_string()),
                    None => record_error(span, "signal"),
                }
            }
        },
        Err(err) => record_error(span, &format!("{:?}", err.kind())),
    }
}

/// Run a process in a span, and give the process the context of that span.
pub(crate) trait TracedCommand {
    /// The same as `output()`, in a span.
    async fn traced_output(&mut self) -> std::io::Result<Output>;
    /// The same as `status()`, in a span.
    async fn traced_status(&mut self) -> std::io::Result<ExitStatus>;
    /// The same as `spawn()`, in a span that ends when the process ends.
    fn traced_spawn(&mut self) -> std::io::Result<TracedChild>;
}

impl TracedCommand for tokio::process::Command {
    async fn traced_output(&mut self) -> std::io::Result<Output> {
        let span = process_span(self.as_std().get_program());
        self.envs(propagation_env(&span));

        let output = self.output().instrument(span.clone()).await;
        record_exit(&span, output.as_ref().map(|output| &output.status));
        output
    }

    async fn traced_status(&mut self) -> std::io::Result<ExitStatus> {
        let span = process_span(self.as_std().get_program());
        self.envs(propagation_env(&span));

        let status = self.status().instrument(span.clone()).await;
        record_exit(&span, status.as_ref());
        status
    }

    fn traced_spawn(&mut self) -> std::io::Result<TracedChild> {
        let span = process_span(self.as_std().get_program());
        self.envs(propagation_env(&span));

        match span.in_scope(|| self.spawn()) {
            Ok(child) => Ok(TracedChild { child, span }),
            Err(err) => {
                record_exit(&span, Err(&err));
                Err(err)
            },
        }
    }
}

/// A process that runs in a span.
///
/// The span ends when the process ends, or when this value is dropped.
pub(crate) struct TracedChild {
    /// The process.
    pub(crate) child: tokio::process::Child,
    span: tracing::Span,
}

impl TracedChild {
    /// The same as `wait_with_output()`, and it records how the process ended.
    pub(crate) async fn wait_with_output(self) -> std::io::Result<Output> {
        let Self { child, span } = self;

        let output = child.wait_with_output().instrument(span.clone()).await;
        record_exit(&span, output.as_ref().map(|output| &output.status));
        output
    }
}

/// [`TracedCommand`], for a process that blocks the thread.
pub(crate) trait TracedStdCommand {
    /// The same as `output()`, in a span.
    fn traced_output(&mut self) -> std::io::Result<Output>;
}

impl TracedStdCommand for std::process::Command {
    fn traced_output(&mut self) -> std::io::Result<Output> {
        let span = process_span(self.get_program());
        self.envs(propagation_env(&span));

        let output = span.in_scope(|| self.output());
        record_exit(&span, output.as_ref().map(|output| &output.status));
        output
    }
}

/// Send an HTTP request in a client span.
pub(crate) trait TracedRequest {
    /// The same as `send()`, in a span.
    ///
    /// The span ends when the headers of the response arrive.
    /// The request carries the trace context only when the server is one of Determinate Systems.
    async fn traced_send(self) -> Result<reqwest::Response, reqwest::Error>;
}

impl TracedRequest for reqwest::RequestBuilder {
    async fn traced_send(self) -> Result<reqwest::Response, reqwest::Error> {
        let (client, request) = self.build_split();
        let mut request = request?;
        let span = http_client_span(request.method().as_str(), request.url());

        if is_detsys_url(request.url()) {
            for (name, value) in propagation_headers(&span) {
                if let Ok(value) = reqwest::header::HeaderValue::from_str(&value) {
                    request.headers_mut().insert(name, value);
                }
            }
        }

        let response = client.execute(request).instrument(span.clone()).await;
        record_http_response(&span, &response);
        response
    }
}

/// The span of one HTTP request, as a client.
///
/// The query of the URL is not recorded: it can have a secret in it.
fn http_client_span(method: &str, url: &url::Url) -> tracing::Span {
    let span = tracing::debug_span!(
        "http.client",
        otel.name = method,
        otel.kind = "client",
        http.request.method = method,
        url.scheme = url.scheme(),
        url.path = url.path(),
        server.address = tracing::field::Empty,
        server.port = tracing::field::Empty,
        http.response.status_code = tracing::field::Empty,
    );
    if let Some(host) = url.host_str() {
        span.record("server.address", host);
    }
    if let Some(port) = url.port_or_known_default() {
        span.record("server.port", port);
    }

    span
}

/// Record the response of an HTTP request on its span.
///
/// A response with a status of 400 or more is an error for a client.
fn record_http_response(
    span: &tracing::Span,
    response: &Result<reqwest::Response, reqwest::Error>,
) {
    match response {
        Ok(response) => {
            let status = response.status();
            span.record("http.response.status_code", status.as_u16());
            if status.is_client_error() || status.is_server_error() {
                record_error(span, status.as_str());
            }
        },
        Err(err) => {
            let error_type = if err.is_timeout() {
                "timeout"
            } else if err.is_connect() {
                "connect"
            } else {
                ERROR_TYPE_OTHER
            };
            record_error(span, error_type);
        },
    }
}

/// The text of a URL, without its user name and its password.
pub(crate) fn url_without_credentials(url: &url::Url) -> String {
    let mut url = url.clone();
    let _ = url.set_username("");
    let _ = url.set_password(None);
    url.to_string()
}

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
fn export_enabled_in(var: impl Fn(&str) -> Option<String>) -> bool {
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

/// Decides for a span without a parent: samples only a span that has the [`ROOT_MARKER`](ROOT_MARKER) attribute.
///
/// The workers of detsys-ids-client make spans that have no parent.
/// Without this, each of those spans would be a trace of its own.
#[derive(Clone, Debug)]
struct RootSampler;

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
            .any(|kv| kv.key.as_str() == ROOT_MARKER && kv.value == Value::Bool(true));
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
fn remote_context(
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
fn propagation_fields(span: &tracing::Span) -> HashMap<String, String> {
    let mut fields = HashMap::new();
    TraceContextPropagator::new().inject_context(&span.context(), &mut fields);
    fields
}

/// Put the operation of an action span in its name, like `execute create_user`.
///
/// The span of an action has the name of the action, and one action has a span for each operation.
/// The name of a `tracing` span cannot change after the span starts, thus the exported name is set here.
fn with_operation_in_name(mut span: SpanData) -> SpanData {
    let operation = span
        .attributes
        .iter()
        .find(|kv| kv.key.as_str() == ACTION_OPERATION)
        .map(|kv| kv.value.as_str().into_owned());
    if let Some(operation) = operation {
        span.name = format!("{operation} {}", span.name).into();
    }

    span
}

/// The span attribute that tells a collector to keep a span that its sampling would drop.
const SAMPLING_PRIORITY: &str = "sampling.priority";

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
struct KeepFailedRuns<P> {
    next: P,
    /// The spans that ended before the root span.
    /// `None` after the root span ended: then each span goes directly to `next`.
    held: std::sync::Mutex<Option<Vec<SpanData>>>,
}

impl<P: SpanProcessor> KeepFailedRuns<P> {
    fn new(next: P) -> Self {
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
        let span = with_operation_in_name(span);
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
