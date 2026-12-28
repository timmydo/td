//! One account over HTTPS: its uploads, its downloads and its JMAP requests. A
//! batch that only changes emails or folders, or sends, makes that change;
//! every other one is answered from one snapshot.
use super::{sending::Sending, service::Service};
use crate::{
    admission::{timers::TimeoutPlan, Plan},
    clock::RuntimeClock,
    device_credentials::Presented,
    http_auth::BasicCredentials,
    https_api::{self, dispatch_error, ApiError, Completion, Exchange, Request},
    https_api_storage::RequestMemory,
    https_download::{self, Failure},
    https_exchange::Sender,
    https_upload::{self, Backend, Response},
    ids::{AccountId, DeviceId},
    jmap_events::Snapshot,
    jmap_request::dispatch,
    jmap_session::Session,
    limits::ResourcePlan,
    ports::{Deadline, Error, Transport, ViewIdentity},
    smtp_receiving::Control,
    store_fs::ResponseCoordinator,
};
use td_crypto::SystemEntropy;

/// How long the methods of one request may take together.
pub(super) const EXECUTION_MS: u64 = 60_000;

/// The HTTPS server and the retained responses use this same `clock`.
pub struct Api<'s, 'sr, 'a> {
    pub service: Service<'s>,
    pub account: AccountId,
    pub responses: &'s ResponseCoordinator<'sr, 'a>,
    pub resources: &'s ResourcePlan,
    pub memory: &'s RequestMemory,
    pub session: &'s Session,
    /// None if the account may not send.
    pub sending: Option<&'s Sending<'s>>,
    pub response_maximum: u64,
    pub admission: &'s Plan,
    pub clock: &'s RuntimeClock,
    pub timeouts: &'s TimeoutPlan,
}

impl Backend for Api<'_, '_, '_> {
    fn account(&self) -> AccountId {
        self.account
    }

    fn session(&self) -> Option<&Session> {
        Some(self.session)
    }

    fn event_snapshot(&self, identity: ViewIdentity) -> Result<Snapshot, Error> {
        if (identity.account, identity.epoch) != (self.account, self.service.epoch) {
            return Err(Error::Forbidden);
        }
        let identities = self
            .sending
            .map(|sending| sending.catalog.state(identity))
            .transpose()?;
        Snapshot::mail(identity, self.sending.is_some(), identities)
    }

    fn receive(
        &self,
        request: https_upload::Request<'_>,
        transport: &mut dyn Transport,
        control: &Control,
    ) -> Result<Response, Error> {
        self.upload(&request, transport, control)
    }

    fn download(
        &self,
        request: https_download::Request<'_>,
        transport: &mut dyn Transport,
        control: &Control,
    ) -> Result<Completion, Failure> {
        self.send(&request, transport, control)
    }

    fn api(
        &self,
        request: Request<'_>,
        transport: &mut dyn Transport,
        control: &Control,
    ) -> Result<Completion, Failure> {
        let deadline = request.deadline;
        let sender = Sender::new(transport, control, self.clock, self.timeouts, deadline)
            .map_err(Failure::Before)?;
        https_api::answer(sender, self.responses, |sender| {
            self.execute(&request, sender)
        })
    }
}

impl Api<'_, '_, '_> {
    /// What the client presented as the device its request names.
    pub(super) fn device(
        &self,
        id: DeviceId,
        credentials: &BasicCredentials,
    ) -> Result<Presented, Error> {
        Presented::parse(credentials.password())
            .filter(|device| device.id() == id)
            .ok_or(Error::Forbidden)
    }

    fn execute(&self, request: &Request<'_>, sender: &mut Sender<'_>) -> Result<(), ApiError> {
        let device = self.device(request.device, request.credentials)?;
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
        let identities = self.sending.map(|sending| sending.catalog);
        let complete = if batch.mutation().is_some() {
            let mut changes = self.service.changes(
                self.account,
                &device,
                self.clock,
                self.resources.limits(),
                end,
                entropy,
            )?;
            changes.sending = self.sending;
            dispatch::store_read::run_set(plan, retention, execution, &changes)
        } else {
            self.service
                .view(self.account, &device, end, &mut entropy, |view| {
                    dispatch::store_read::run(plan, retention, execution, view, identities)
                })?
        }
        .map_err(dispatch_error)?;
        https_api::send_response(complete, sender)
    }
}
