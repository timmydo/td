//! JMAP requests for one account. A batch that only changes its emails or its
//! folders makes that change; every other one is answered from one snapshot.
use super::service::Service;
use crate::{
    admission::timers::TimeoutPlan,
    clock::RuntimeClock,
    device_credentials::Presented,
    https_api::{self, dispatch_error, ApiError, Completion, Exchange, Request},
    https_api_storage::RequestMemory,
    https_download::Failure,
    https_exchange::Sender,
    ids::AccountId,
    jmap_request::{dispatch, Mutation},
    jmap_session::Session,
    limits::ResourcePlan,
    ports::{Deadline, Error, Transport},
    smtp_receiving::Control,
    store_fs::ResponseCoordinator,
};
use td_crypto::SystemEntropy;

/// How long the methods of one request may take together.
const EXECUTION_MS: u64 = 60_000;

/// The HTTPS server and the retained responses use this same `clock`.
pub struct Api<'s, 'sr, 'a> {
    pub service: Service<'s>,
    pub account: AccountId,
    pub responses: &'s ResponseCoordinator<'sr, 'a>,
    pub resources: &'s ResourcePlan,
    pub memory: &'s RequestMemory,
    pub session: &'s Session,
    pub response_maximum: u64,
    pub clock: &'s RuntimeClock,
    pub timeouts: &'s TimeoutPlan,
}

impl Api<'_, '_, '_> {
    pub fn serve(
        &self,
        request: &Request<'_>,
        transport: &mut dyn Transport,
        control: &Control,
    ) -> Result<Completion, Failure> {
        let deadline = request.deadline;
        let sender = Sender::new(transport, control, self.clock, self.timeouts, deadline)
            .map_err(Failure::Before)?;
        https_api::answer(sender, self.responses, |sender| {
            self.execute(request, sender)
        })
    }

    fn execute(&self, request: &Request<'_>, sender: &mut Sender<'_>) -> Result<(), ApiError> {
        let device = Presented::parse(request.credentials.password())
            .filter(|device| device.id() == request.device)
            .ok_or(Error::Forbidden)?;
        let exchange = Exchange {
            memory: self.memory,
            capabilities: self.session.capabilities(),
            resources: self.resources,
            session: self.session,
            response_maximum: self.response_maximum,
            timeouts: self.timeouts,
        };
        let start = exchange.begin(request, sender)?;
        let mut retention = self
            .responses
            .retain_response(sender.deadline)
            .map_err(https_api::response_error)?;
        let (plan, execution) =
            exchange.receive(request, sender, start, &mut retention, |_| Ok(()))?;
        retention.admit_work_turn()?;
        let execution = execution.min(Deadline::after(sender.last, EXECUTION_MS)?);
        let end = self.clock.deadline_instant(execution)?;
        let mut entropy = SystemEntropy::try_new().map_err(Error::from)?;
        let batch = plan.request().map_err(|_| Error::Invalid)?;
        let complete = if let Some(Mutation::Email | Mutation::Mailbox) = batch.mutation() {
            let changes = self
                .service
                .changes(self.account, &device, self.clock, end, entropy)?;
            dispatch::store_read::run_set(plan, retention, execution, &changes)
        } else {
            self.service
                .view(self.account, &device, end, &mut entropy, |view| {
                    dispatch::store_read::run(plan, retention, execution, view)
                })?
        }
        .map_err(dispatch_error)?;
        https_api::send_response(complete, sender)
    }
}
