/*! OpenTelemetry trace export.

The spans of this crate are [`tracing`] spans.
With the `diagnostics` feature (default), [`Otel`] exports them as OpenTelemetry spans.

Export is on by default, to the Determinate Systems collector, with gzip.
The standard `OTEL_*` variables override each default.

Export is off when `OTEL_SDK_DISABLED=true`, when `OTEL_EXPORTER_OTLP_ENDPOINT` or `OTEL_EXPORTER_OTLP_TRACES_ENDPOINT` is set to an empty value, or when `DETSYS_IDS_TELEMETRY=disabled`.

One run of `nix-installer` is one trace.
The parent of the run comes from `$TRACEPARENT` (and `$TRACESTATE`), so a program that runs `nix-installer` sees the run in its own trace.
Each process that `nix-installer` starts gets a `$TRACEPARENT` too.

The exported spans have the [`TARGET`] target.
They do not show in the terminal output.
An error is recorded as its type name, in `error.type`, and as its [`ErrorDiagnostic`](crate::error::ErrorDiagnostic) text.
The message of an error can have a secret in it, so it stays on the machine.
*/

use std::process::{ExitStatus, Output};

use tracing::Instrument as _;

/// The `tracing` target of the spans that are made for export.
///
/// The name does not start with the name of the crate, so the filter of the terminal output does not match it.
pub const TARGET: &str = "otel::nix_installer";

#[cfg(feature = "diagnostics")]
const ENV_TRACEPARENT: &str = "TRACEPARENT";
#[cfg(feature = "diagnostics")]
const ENV_TRACESTATE: &str = "TRACESTATE";

/// The attribute that lets a span without a parent start a trace.
/// Give it to a root span as a field: `detsys.trace_root = true`.
pub(crate) const ROOT_MARKER: &str = "detsys.trace_root";

/// The value of `error.type` for an error that has no known type.
pub(crate) const ERROR_TYPE_OTHER: &str = "_OTHER";

/// Make a span for export.
///
/// Each span has the fields of an error, empty, so [`record_error`](crate::otel::record_error) can fill them.
macro_rules! otel_span {
    ($name:expr) => {
        tracing::info_span!(
            target: $crate::otel::TARGET,
            $name,
            otel.status_code = tracing::field::Empty,
            error.type = tracing::field::Empty,
            nix_installer.error.diagnostic = tracing::field::Empty,
        )
    };
    ($name:expr, $($fields:tt)+) => {
        tracing::info_span!(
            target: $crate::otel::TARGET,
            $name,
            otel.status_code = tracing::field::Empty,
            error.type = tracing::field::Empty,
            nix_installer.error.diagnostic = tracing::field::Empty,
            $($fields)+
        )
    };
}
pub(crate) use otel_span;

/// Set the status of `span` to an error of the type `error_type`.
pub(crate) fn record_error(span: &tracing::Span, error_type: &str) {
    span.record("otel.status_code", "ERROR");
    span.record("error.type", error_type);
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
    span.record("nix_installer.error.diagnostic", err.diagnostic());
}

/// The root span of a run, named for its subcommand, like `nix-installer install`.
///
/// Its parent is the context that `$TRACEPARENT` gives, if there is one.
pub fn command_span(subcommand: &str) -> tracing::Span {
    let span = tracing::info_span!(
        target: TARGET,
        parent: None,
        "command",
        detsys.trace_root = true,
        otel.name = %format!("{} {subcommand}", env!("CARGO_PKG_NAME")),
        otel.status_code = tracing::field::Empty,
        error.type = tracing::field::Empty,
        nix_installer.error.diagnostic = tracing::field::Empty,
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
#[cfg(feature = "diagnostics")]
fn set_parent_from_env(span: &tracing::Span) {
    use tracing_opentelemetry::OpenTelemetrySpanExt as _;

    let cx = export::remote_context(
        std::env::var(ENV_TRACEPARENT).ok().as_deref(),
        std::env::var(ENV_TRACESTATE).ok().as_deref(),
    );
    if let Some(cx) = cx {
        let _ = span.set_parent(cx);
    }
}

#[cfg(not(feature = "diagnostics"))]
fn set_parent_from_env(_span: &tracing::Span) {}

/// The `$TRACEPARENT` and `$TRACESTATE` values that make `span` the parent of a process.
///
/// The list is empty when `span` is not in a trace.
#[cfg(feature = "diagnostics")]
fn propagation_env(span: &tracing::Span) -> Vec<(&'static str, String)> {
    let fields = export::propagation_fields(span);

    [
        (ENV_TRACEPARENT, "traceparent"),
        (ENV_TRACESTATE, "tracestate"),
    ]
    .into_iter()
    .filter_map(|(env, field)| Some((env, fields.get(field)?.clone())))
    .filter(|(_, value)| !value.is_empty())
    .collect()
}

#[cfg(not(feature = "diagnostics"))]
fn propagation_env(_span: &tracing::Span) -> Vec<(&'static str, String)> {
    Vec::new()
}

/// The span of one process, named for its program, like `launchctl`.
///
/// The arguments are not recorded: they can have a path or a secret in them.
fn process_span(program: &std::ffi::OsStr) -> tracing::Span {
    let name = std::path::Path::new(program)
        .file_name()
        .unwrap_or(program)
        .to_string_lossy()
        .to_string();

    otel_span!(
        "process",
        otel.name = %name,
        process.executable.name = %name,
        process.exit.code = tracing::field::Empty,
    )
}

/// Record how the process ended.
///
/// An exit code other than zero is not an error here: many commands are a test of the system.
/// The caller sets the status when the exit code is a failure.
fn record_exit(span: &tracing::Span, status: Result<&ExitStatus, &std::io::Error>) {
    match status {
        Ok(status) => {
            if let Some(code) = status.code() {
                span.record("process.exit.code", code);
            }
        },
        Err(err) => {
            span.record("error.type", tracing::field::debug(err.kind()));
        },
    }
}

/// Run a process in a span, and give the process the context of that span.
pub(crate) trait TracedCommand {
    /// The same as `output()`, in a span.
    async fn traced_output(&mut self) -> std::io::Result<Output>;
    /// The same as `status()`, in a span.
    async fn traced_status(&mut self) -> std::io::Result<ExitStatus>;
    /// The same as [`traced_output`](Self::traced_output), for a process that must succeed.
    /// The span has an error status when the process does not start, or exits with a failure.
    async fn traced_output_checked(&mut self) -> std::io::Result<Output>;
}

impl TracedCommand for tokio::process::Command {
    async fn traced_output_checked(&mut self) -> std::io::Result<Output> {
        let span = process_span(self.as_std().get_program());
        self.envs(propagation_env(&span));

        let output = self.output().instrument(span.clone()).await;
        record_exit(&span, output.as_ref().map(|output| &output.status));
        match &output {
            Ok(output) if output.status.success() => {},
            // The type of the error is the exit code, or `signal` when a signal stopped the process.
            Ok(output) => match output.status.code() {
                Some(code) => record_error(&span, &code.to_string()),
                None => record_error(&span, "signal"),
            },
            // `record_exit` recorded the type of the error.
            Err(_) => {
                span.record("otel.status_code", "ERROR");
            },
        }
        output
    }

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
///
/// The span ends when the headers of the response arrive.
/// The request does not carry the trace context: the server can be a third party.
pub(crate) async fn traced_request(
    client: &reqwest::Client,
    request: reqwest::Request,
) -> Result<reqwest::Response, reqwest::Error> {
    let span = http_client_span(request.method().as_str(), request.url());

    let response = client.execute(request).instrument(span.clone()).await;
    record_http_response(&span, &response);
    response
}

/// The span of one HTTP request, as a client.
///
/// Only the parts of the URL that cannot have a secret in them are recorded.
fn http_client_span(method: &str, url: &url::Url) -> tracing::Span {
    let span = otel_span!(
        "http.client",
        otel.name = method,
        otel.kind = "client",
        http.request.method = method,
        url.scheme = url.scheme(),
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

#[cfg(feature = "diagnostics")]
pub use export::Otel;

#[cfg(feature = "diagnostics")]
mod export {
    use std::collections::HashMap;

    use opentelemetry::propagation::TextMapPropagator as _;
    use opentelemetry::trace::{
        Link, SpanKind, TraceContextExt as _, TraceId, TracerProvider as _,
    };
    use opentelemetry::{global, KeyValue, Value};
    use opentelemetry_otlp::{WithExportConfig as _, WithHttpConfig as _};
    use opentelemetry_sdk::propagation::TraceContextPropagator;
    use opentelemetry_sdk::trace::{
        Sampler, SamplingDecision, SamplingResult, SdkTracerProvider, ShouldSample,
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
    const OTLP_INGEST_TOKEN: &str =
        "8bfa2d8b689352981286f0149c4e55cc0dff30a4f7a735b560e31479904a74e1";

    /// The default of `$NIX_INSTALLER_OTEL_LOG`.
    ///
    /// It is `info` for this crate: a debug message can have a path or a URL in it, and those stay on the machine.
    /// It is `info` for detsys-ids-client too: that shows the check-in that a run waits on, and its debug spans have the path of the home directory in them.
    const DEFAULT_FILTER: &str =
        "otel::nix_installer=info,nix_installer=info,detsys_ids_client=info";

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

    /// The `os.type` of this build, in the words of the semantic conventions.
    fn os_type() -> &'static str {
        match std::env::consts::OS {
            "macos" => "darwin",
            other => other,
        }
    }

    /// The `host.arch` of this build, in the words of the semantic conventions.
    fn host_arch() -> &'static str {
        match std::env::consts::ARCH {
            "x86_64" => "amd64",
            "aarch64" => "arm64",
            other => other,
        }
    }

    impl Otel {
        /// Start the exporter, unless the environment turns it off.
        ///
        /// The standard `OTEL_EXPORTER_OTLP_*` variables set the endpoint, the headers, the compression and the timeout.
        /// The defaults fill in what they leave unset.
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

            let mut builder = opentelemetry_otlp::SpanExporter::builder().with_http();

            // A value given to the builder overrides the environment, thus each default is given only when its variables are unset.
            if !endpoint_from_env() {
                builder = builder.with_endpoint(format!("{DEFAULT_OTLP_ENDPOINT}/v1/traces"));
            }
            if !env_is_set(ENV_TRACES_COMPRESSION) && !env_is_set(ENV_COMPRESSION) {
                builder = builder.with_compression(opentelemetry_otlp::Compression::Gzip);
            }
            // Headers from the environment are added after these, thus they win.
            if exports_to_default_collector()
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

            // The name and the ID of the host are not in the resource: the diagnostics are anonymous.
            let mut resource = opentelemetry_sdk::Resource::builder()
                .with_attribute(KeyValue::new("service.version", env!("CARGO_PKG_VERSION")))
                .with_attribute(KeyValue::new("os.type", os_type()))
                .with_attribute(KeyValue::new("host.arch", host_arch()));
            if !env_is_set("OTEL_SERVICE_NAME") {
                resource = resource.with_service_name(env!("CARGO_PKG_NAME"));
            }

            // A run with a `$TRACEPARENT` does what its parent does.
            // A run without one is always a trace.
            let provider = SdkTracerProvider::builder()
                .with_batch_exporter(exporter)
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

            let directives =
                std::env::var(ENV_FILTER).unwrap_or_else(|_| DEFAULT_FILTER.to_string());
            let filter = tracing_subscriber::filter::EnvFilter::builder().parse_lossy(directives);

            tracing_opentelemetry::layer()
                .with_tracer(self.provider.tracer(env!("CARGO_PKG_NAME")))
                .with_filter(filter)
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
}

#[cfg(all(test, feature = "diagnostics"))]
mod tests {
    use super::export::{export_enabled_in, propagation_fields, remote_context, RootSampler};
    use opentelemetry::trace::{Status, TraceContextExt as _, TracerProvider as _};
    use opentelemetry_sdk::trace::{InMemorySpanExporter, Sampler, SdkTracerProvider, SpanData};
    use tracing_subscriber::layer::SubscriberExt as _;

    const TRACEPARENT: &str = "00-0af7651916cd43dd8448eb211c80319c-b7ad6b7169203331-01";

    fn env<'a>(vars: &'a [(&'a str, &'a str)]) -> impl Fn(&str) -> Option<String> + 'a {
        move |name| {
            vars.iter()
                .find(|(key, _)| *key == name)
                .map(|(_, value)| value.to_string())
        }
    }

    #[test]
    fn export_is_on_by_default() {
        assert!(export_enabled_in(env(&[])));
    }

    #[test]
    fn export_is_off_when_the_environment_says_so() {
        assert!(!export_enabled_in(env(&[("OTEL_SDK_DISABLED", "TRUE")])));
        assert!(!export_enabled_in(env(&[(
            "DETSYS_IDS_TELEMETRY",
            "disabled"
        )])));
        assert!(!export_enabled_in(env(&[(
            "OTEL_EXPORTER_OTLP_ENDPOINT",
            ""
        )])));
        assert!(!export_enabled_in(env(&[(
            "OTEL_EXPORTER_OTLP_TRACES_ENDPOINT",
            " "
        )])));
    }

    #[test]
    fn export_stays_on_for_other_values() {
        assert!(export_enabled_in(env(&[("OTEL_SDK_DISABLED", "false")])));
        assert!(export_enabled_in(env(&[(
            "OTEL_EXPORTER_OTLP_ENDPOINT",
            "http://localhost:4318"
        )])));
    }

    #[test]
    fn a_valid_traceparent_gives_a_remote_context() {
        let cx = remote_context(Some(TRACEPARENT), Some("vendor=value")).unwrap();
        let span = cx.span();
        let span_context = span.span_context();

        assert!(span_context.is_remote());
        assert!(span_context.is_sampled());
        assert_eq!(
            span_context.trace_id().to_string(),
            "0af7651916cd43dd8448eb211c80319c"
        );
        assert_eq!(span_context.span_id().to_string(), "b7ad6b7169203331");
        assert_eq!(span_context.trace_state().get("vendor"), Some("value"));
    }

    #[test]
    fn no_traceparent_gives_no_context() {
        assert!(remote_context(None, Some("vendor=value")).is_none());
        assert!(remote_context(Some("not-a-traceparent"), None).is_none());
    }

    /// Run `f` with a subscriber that exports spans the same way as a run does, and give the spans that were exported.
    fn exported_spans(f: impl FnOnce()) -> Vec<SpanData> {
        let exporter = InMemorySpanExporter::default();
        let provider = SdkTracerProvider::builder()
            .with_simple_exporter(exporter.clone())
            .with_sampler(Sampler::ParentBased(Box::new(RootSampler)))
            .build();
        let subscriber = tracing_subscriber::registry()
            .with(tracing_opentelemetry::layer().with_tracer(provider.tracer("test")));

        tracing::subscriber::with_default(subscriber, f);

        exporter.get_finished_spans().unwrap()
    }

    fn attribute(span: &SpanData, key: &str) -> Option<String> {
        span.attributes
            .iter()
            .find(|kv| kv.key.as_str() == key)
            .map(|kv| kv.value.to_string())
    }

    #[test]
    fn a_run_is_one_trace_with_its_errors() {
        let spans = exported_spans(|| {
            let root = super::command_span("install");
            root.in_scope(|| {
                let child = super::otel_span!("action", otel.name = "execute create_user");
                super::record_error(&child, "Command");
            });
        });

        assert_eq!(spans.len(), 2);
        let child = spans.iter().find(|span| span.name == "execute create_user");
        let child = child.expect("the action span is exported under its `otel.name`");
        let root = spans
            .iter()
            .find(|span| span.name == "nix-installer install");
        let root = root.expect("the root span is exported under its `otel.name`");

        assert_eq!(child.parent_span_id, root.span_context.span_id());
        assert!(matches!(child.status, Status::Error { .. }));
        assert_eq!(attribute(child, "error.type").as_deref(), Some("Command"));
        assert_eq!(root.status, Status::Unset);
        assert_eq!(
            attribute(root, "nix_installer.command").as_deref(),
            Some("install")
        );
    }

    #[test]
    fn a_span_with_no_parent_and_no_marker_is_not_a_trace() {
        let spans = exported_spans(|| {
            let orphan = tracing::info_span!("worker");
            orphan.in_scope(|| {
                let _child = tracing::info_span!("work").entered();
            });
        });

        assert!(spans.is_empty());
    }

    #[test]
    fn a_process_gets_the_context_of_its_span() {
        exported_spans(|| {
            let root = super::command_span("install");
            let fields = propagation_fields(&root);
            let traceparent = fields
                .get("traceparent")
                .expect("a sampled span has a traceparent");
            let cx = remote_context(Some(traceparent), None).unwrap();

            assert!(cx.span().span_context().is_sampled());

            // A span that is not in an exported trace tells its process not to sample.
            let fields = propagation_fields(&tracing::info_span!("worker"));
            let cx = remote_context(fields.get("traceparent").map(String::as_str), None).unwrap();
            assert!(!cx.span().span_context().is_sampled());
        });
    }
}
