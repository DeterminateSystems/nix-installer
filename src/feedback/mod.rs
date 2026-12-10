pub mod client;
pub mod devnull;

pub trait Feedback: Clone + Send + Sync {
    fn set_planner(
        &mut self,
        planner: &crate::planner::BuiltinPlanner,
    ) -> impl std::future::Future<Output = Result<(), crate::planner::PlannerError>> + Send;

    fn install_succeeded(&mut self) -> impl std::future::Future<Output = ()> + Send;
}

pub trait FeedbackWorker {
    fn submit(self) -> impl std::future::Future<Output = ()> + Send;
}
