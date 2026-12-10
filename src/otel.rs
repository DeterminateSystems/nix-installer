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

mod export;
#[cfg(test)]
mod tests;

use std::process::{ExitStatus, Output};

use tracing::Instrument as _;

pub use export::Otel;

const ENV_TRACEPARENT: &str = "TRACEPARENT";
const ENV_TRACESTATE: &str = "TRACESTATE";

/// The attribute that lets a span without a parent start a trace.
/// Give it to a root span as a field: `detsys.trace_root = true`.
pub(crate) const ROOT_MARKER: &str = "detsys.trace_root";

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
    use tracing_opentelemetry::OpenTelemetrySpanExt as _;

    span.set_attribute(key, value);
}

/// Set the status of `span` to an error of the type `error_type`.
pub(crate) fn record_error(span: &tracing::Span, error_type: &str) {
    use tracing_opentelemetry::OpenTelemetrySpanExt as _;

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
    use tracing_opentelemetry::OpenTelemetrySpanExt as _;

    let cx = export::remote_context(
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
    let fields = export::propagation_fields(span);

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
