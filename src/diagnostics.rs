/*! Diagnostic reporting functionality

When enabled with the `diagnostics` feature (default) this module reports each install that succeeds to an endpoint.

The other results of a run are in its trace: see the [`otel`](crate::otel) module.

That endpoint can be a URL such as `https://our.project.org/nix-installer/diagnostics` or `file:///home/$USER/diagnostic.json` which receives a [`DiagnosticReport`] in JSON format.
*/

use std::path::PathBuf;

use detsys_ids_client::{Builder, Map, Recorder, Worker};
use reqwest::Url;

use crate::CertificateError;

/// The static of an action attempt
#[derive(Debug, serde::Deserialize, serde::Serialize, Clone)]
pub enum Status {
    Cancelled,
    Success,
    Pending,
    Failure,
}

/// The action attempted
#[derive(Debug, serde::Deserialize, serde::Serialize, Clone, Copy)]
pub enum Action {
    Plan,
    Install,
    Uninstall,
    SelfTest,
}

/// A report sent to an endpoint
#[derive(serde::Deserialize, serde::Serialize, Clone)]
pub struct Report {
    action: Action,
    status: Status,
    /// Always empty: only a success is reported. The field stays so that the report keeps its shape.
    failure_chain: Option<Vec<String>>,
}

impl Report {
    fn new(action: Action, status: Status) -> Self {
        Report {
            action,
            status,
            failure_chain: None,
        }
    }

    fn into_properties(self) -> Option<Map> {
        match serde_json::to_value(&self) {
            Ok(serde_json::Value::Object(m)) => Some(m),
            _ => None,
        }
    }
}

pub async fn diagnostics(
    attribution: Option<String>,
    endpoint: Option<String>,
    ssl_cert_file: Option<std::path::PathBuf>,
    proxy: Option<url::Url>,
) -> (
    crate::feedback::client::Client,
    crate::feedback::client::Worker,
) {
    DiagnosticData::new(attribution, endpoint, ssl_cert_file, proxy)
        .await
        .map(|(c, w)| {
            (
                crate::feedback::client::Client::DiagnosticsData(c),
                crate::feedback::client::Worker::DiagnosticsData(w),
            )
        })
        .unwrap_or_else(|e| {
            tracing::debug!(%e, "Failed to construct the diagnostic data feedback provider.");
            crate::feedback::devnull::dev_null()
        })
}

/// A preparation of data to be sent to the `endpoint`.
#[derive(Clone)]
pub struct DiagnosticData {
    ids_client: Recorder,
}

impl DiagnosticData {
    pub async fn new(
        attribution: Option<String>,
        endpoint: Option<String>,
        ssl_cert_file: Option<PathBuf>,
        proxy: Option<Url>,
    ) -> Result<(Self, Worker), detsys_ids_client::transport::TransportsError> {
        let mut builder: Builder = detsys_ids_client::builder!()
            .endpoint(endpoint)
            .proxy(proxy);

        if let Some(ssl_cert_file) = ssl_cert_file.and_then(|v| v.canonicalize().ok()) {
            builder.set_certificate(crate::parse_ssl_cert(&ssl_cert_file).await.ok());
        }

        if std::env::var("DETSYS_CORRELATION").ok() != attribution && attribution.is_some() {
            // Don't set the attribution if the attribution was set to the same as DETSYS_CORRELATION
            builder.set_distinct_id(attribution.map(|v| v.into()));
        }
        let (ids_client, ids_worker) = builder.build_or_default().await;

        ids_client
            .wait_for_checkin(Some(std::time::Duration::from_millis(500)))
            .await
            .ok();

        Ok((Self { ids_client }, ids_worker))
    }

    async fn record(&mut self, report: Report) {
        self.ids_client
            .record("diagnostic", report.into_properties())
            .await;
    }
}

#[non_exhaustive]
#[derive(thiserror::Error, Debug, strum::IntoStaticStr)]
pub enum DiagnosticError {
    #[error("Unknown url scheme")]
    UnknownUrlScheme,
    #[error("Request error")]
    Reqwest(
        #[from]
        #[source]
        reqwest::Error,
    ),
    /// Parsing URL
    #[error("Parsing URL")]
    Parse(
        #[source]
        #[from]
        url::ParseError,
    ),
    #[error("Write path `{0}`")]
    Write(std::path::PathBuf, #[source] std::io::Error),
    #[error("Serializing receipt")]
    Serializing(
        #[from]
        #[source]
        serde_json::Error,
    ),
    #[error(transparent)]
    Certificate(#[from] CertificateError),
}

pub use crate::error::ErrorDiagnostic;

impl ErrorDiagnostic for DiagnosticError {
    fn diagnostic(&self) -> String {
        let static_str: &'static str = (self).into();
        static_str.to_string()
    }
}

impl crate::feedback::Feedback for DiagnosticData {
    async fn set_planner(
        &mut self,
        planner: &crate::planner::BuiltinPlanner,
    ) -> Result<(), crate::planner::PlannerError> {
        self.ids_client
            .set_fact("planner", planner.typetag_name().into())
            .await;

        self.ids_client
            .set_fact(
                "install_determinate_nix",
                planner
                    .common_settings()
                    .distribution()
                    .is_determinate()
                    .into(),
            )
            .await;

        if let Ok(ref settings) = planner.configured_settings().await {
            self.ids_client
                .set_fact(
                    "configured_settings",
                    settings.keys().cloned().collect::<Vec<_>>().into(),
                )
                .await;
        }

        Ok(())
    }

    async fn install_succeeded(&mut self) {
        self.record(Report::new(Action::Install, Status::Success))
            .await;
    }
}

impl crate::feedback::FeedbackWorker for Worker {
    async fn submit(self) {
        self.wait().await;
    }
}
