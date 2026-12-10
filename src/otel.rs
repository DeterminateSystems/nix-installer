/*! OpenTelemetry trace export.

The spans of this crate are [`tracing`] spans.
With the `diagnostics` feature (default), [`Otel`] exports them as OpenTelemetry spans.

Export is on by default, to the Determinate Systems collector, with gzip.
The standard `OTEL_*` variables override each default.

Export is off when `OTEL_SDK_DISABLED=true`, when `OTEL_EXPORTER_OTLP_ENDPOINT` or `OTEL_EXPORTER_OTLP_TRACES_ENDPOINT` is set to an empty value, or when `DETSYS_IDS_TELEMETRY=disabled`.

One run of `nix-installer` is one trace.
The parent of the run comes from `$TRACEPARENT` (and `$TRACESTATE`), so a program that runs `nix-installer` sees the run in its own trace.
Each process that `nix-installer` starts gets a `$TRACEPARENT` too.

The spans of a run are sent when the run ends.
When the run failed, each span has `sampling.priority = 1`, so the collector keeps all of the run.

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
#[cfg(feature = "diagnostics")]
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
pub(crate) trait TracedRequest {
    /// The same as `send()`, in a span.
    ///
    /// The span ends when the headers of the response arrive.
    /// The request does not carry the trace context: the server can be a third party.
    async fn traced_send(self) -> Result<reqwest::Response, reqwest::Error>;
}

impl TracedRequest for reqwest::RequestBuilder {
    async fn traced_send(self) -> Result<reqwest::Response, reqwest::Error> {
        let (client, request) = self.build_split();
        let request = request?;
        let span = http_client_span(request.method().as_str(), request.url());

        let response = client.execute(request).instrument(span.clone()).await;
        record_http_response(&span, &response);
        response
    }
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
mod export;

#[cfg(all(test, feature = "diagnostics"))]
mod tests;
