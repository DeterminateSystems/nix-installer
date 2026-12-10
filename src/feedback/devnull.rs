use super::client::{Client, Worker};
use super::{Feedback, FeedbackWorker};

pub fn dev_null() -> (Client, Worker) {
    (Client::DevNull(DevNull), Worker::DevNull(DevNullWorker))
}

#[derive(Clone)]
pub struct DevNull;
impl Feedback for DevNull {
    async fn set_planner(
        &mut self,
        _planner: &crate::planner::BuiltinPlanner,
    ) -> Result<(), crate::planner::PlannerError> {
        Ok(())
    }

    async fn install_succeeded(&mut self) {}
}

pub struct DevNullWorker;
impl FeedbackWorker for DevNullWorker {
    async fn submit(self) {}
}
