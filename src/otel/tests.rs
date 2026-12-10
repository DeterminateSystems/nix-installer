use super::{
    export_enabled_in, propagation_fields, remote_context, KeepFailedRuns, RootSampler,
    SAMPLING_PRIORITY,
};
use opentelemetry::trace::{Status, TraceContextExt as _, TracerProvider as _};
use opentelemetry_sdk::trace::{
    InMemorySpanExporter, Sampler, SdkTracerProvider, SimpleSpanProcessor, SpanData,
};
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
        .with_span_processor(KeepFailedRuns::new(SimpleSpanProcessor::new(
            exporter.clone(),
        )))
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
            let child = tracing::debug_span!("create_user");
            super::record_error(&child, "Command");
        });
    });

    assert_eq!(spans.len(), 2);
    let child = spans.iter().find(|span| span.name == "create_user");
    let child = child.expect("the action span is exported");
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

#[test]
fn a_run_that_failed_is_kept() {
    let spans = exported_spans(|| {
        let root = super::command_span("install");
        root.in_scope(|| {
            let _child = tracing::debug_span!("plan").entered();
        });
        super::record_error(&root, "Planner");
    });

    assert_eq!(spans.len(), 2);
    for span in &spans {
        assert_eq!(attribute(span, SAMPLING_PRIORITY).as_deref(), Some("1"));
    }
}

#[test]
fn a_run_that_succeeded_is_sampled_as_usual() {
    let spans = exported_spans(|| {
        let root = super::command_span("install");
        root.in_scope(|| {
            let child = tracing::debug_span!("create_user");
            // An error in one step is not a run that failed.
            super::record_error(&child, "Command");
        });
    });

    assert_eq!(spans.len(), 2);
    for span in &spans {
        assert_eq!(attribute(span, SAMPLING_PRIORITY), None);
    }
}

#[test]
fn only_determinate_systems_servers_get_the_trace_context() {
    let is_detsys = |url: &str| super::is_detsys_url(&url::Url::parse(url).unwrap());

    assert!(is_detsys("https://install.determinate.systems/nix"));
    assert!(is_detsys("https://determinate.systems/"));
    assert!(is_detsys("https://api.flakehub.com/f/x"));

    assert!(!is_detsys("http://install.determinate.systems/nix"));
    assert!(!is_detsys("https://releases.nixos.org/nix"));
    assert!(!is_detsys("https://notdeterminate.systems/"));
    assert!(!is_detsys("https://flakehub.com.example.org/"));
    assert!(!is_detsys("file:///tmp/nix.tar.xz"));
}

#[test]
fn a_process_that_fails_is_an_error() {
    use super::TracedStdCommand as _;

    let spans = exported_spans(|| {
        let root = super::command_span("install");
        root.in_scope(|| {
            let _ = std::process::Command::new("false").traced_output();
            let _ = std::process::Command::new("true").traced_output();
        });
    });

    let failed = spans.iter().find(|span| span.name == "false").unwrap();
    assert!(matches!(failed.status, Status::Error { .. }));
    assert_eq!(attribute(failed, "error.type").as_deref(), Some("1"));
    assert_eq!(attribute(failed, "process.exit.code").as_deref(), Some("1"));

    let passed = spans.iter().find(|span| span.name == "true").unwrap();
    assert_eq!(passed.status, Status::Unset);
}

#[tokio::test]
async fn a_spawned_process_has_a_span() {
    use super::TracedCommand as _;

    let spans = {
        let exporter = InMemorySpanExporter::default();
        let provider = SdkTracerProvider::builder()
            .with_span_processor(KeepFailedRuns::new(SimpleSpanProcessor::new(
                exporter.clone(),
            )))
            .with_sampler(Sampler::ParentBased(Box::new(RootSampler)))
            .build();
        let subscriber = tracing_subscriber::registry()
            .with(tracing_opentelemetry::layer().with_tracer(provider.tracer("test")));
        let _guard = tracing::subscriber::set_default(subscriber);

        let root = super::command_span("install");
        let child = root
            .in_scope(|| tokio::process::Command::new("false").traced_spawn())
            .unwrap();
        let output = child.wait_with_output().await.unwrap();
        assert!(!output.status.success());
        drop(root);

        exporter.get_finished_spans().unwrap()
    };

    let span = spans.iter().find(|span| span.name == "false").unwrap();
    assert!(matches!(span.status, Status::Error { .. }));
    assert_eq!(attribute(span, "process.exit.code").as_deref(), Some("1"));
}

#[test]
fn an_action_span_has_its_operation_in_its_name() {
    let spans = exported_spans(|| {
        let root = super::command_span("install");
        root.in_scope(|| {
            let action = tracing::debug_span!("create_user");
            super::set_attribute(&action, super::ACTION_OPERATION, "execute");
            let _other = tracing::debug_span!("write_receipt").entered();
        });
    });

    assert!(spans.iter().any(|span| span.name == "execute create_user"));
    assert!(spans.iter().any(|span| span.name == "write_receipt"));
}

#[test]
fn an_empty_diagnostic_endpoint_turns_the_export_off() {
    assert!(super::diagnostics_turned_off(Some("")));
    assert!(super::diagnostics_turned_off(Some(" ")));

    assert!(!super::diagnostics_turned_off(None));
    assert!(!super::diagnostics_turned_off(Some(
        "https://example.org/diagnostics"
    )));
}

#[test]
fn a_url_is_recorded_without_its_secret_parts() {
    let url = url::Url::parse("https://user:pass@proxy.example.org:8080/path?token=abc#frag");

    assert_eq!(
        super::url_without_credentials(&url.unwrap()),
        "https://proxy.example.org:8080/path"
    );
}
