use super::devnull::{DevNull, DevNullWorker};
use super::{Feedback, FeedbackWorker};

#[derive(Clone)]
pub enum Client {
    DevNull(DevNull),
    #[cfg(feature = "diagnostics")]
    DiagnosticsData(crate::diagnostics::DiagnosticData),
}

impl Feedback for Client {
    async fn set_planner(
        &mut self,
        planner: &crate::planner::BuiltinPlanner,
    ) -> Result<(), crate::planner::PlannerError> {
        match self {
            Self::DevNull(d) => d.set_planner(planner).await,
            #[cfg(feature = "diagnostics")]
            Self::DiagnosticsData(d) => d.set_planner(planner).await,
        }
    }

    async fn install_succeeded(&mut self) {
        match self {
            Self::DevNull(d) => d.install_succeeded().await,
            #[cfg(feature = "diagnostics")]
            Self::DiagnosticsData(d) => d.install_succeeded().await,
        }
    }
}

pub enum Worker {
    DevNull(DevNullWorker),
    #[cfg(feature = "diagnostics")]
    DiagnosticsData(detsys_ids_client::Worker),
}

#[derive(thiserror::Error, Debug)]
pub enum WorkerError {
    #[error("DevNull is infallible.")]
    DevNull(#[from] std::convert::Infallible),

    #[cfg(feature = "diagnostics")]
    #[error("DiagnosticsData backend error: {0}")]
    DiagnosticsData(#[from] crate::diagnostics::DiagnosticError),
}

impl FeedbackWorker for Worker {
    async fn submit(self) {
        match self {
            Self::DevNull(d) => d.submit().await,
            #[cfg(feature = "diagnostics")]
            Self::DiagnosticsData(d) => d.submit().await,
        }
    }
}
