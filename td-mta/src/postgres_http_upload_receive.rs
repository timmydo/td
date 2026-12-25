//! Bounded completed-ingress upload handoff on the fixed HTTPS body worker.
use crate::{
    device_credentials::Presented,
    https_exchange::Sender,
    https_upload::{Request, Response},
    ports::{Error, Transport},
    postgres_http_api::Service,
    postgres_http_uploads::{self as owner, Input, Uploads},
    postgres_probe, postgres_uploads as changes,
    smtp_receiving::Control,
};

pub(crate) fn receive(
    service: &Service<'_, '_, '_>,
    request: Request<'_>,
    transport: &mut dyn Transport,
    control: &Control,
) -> Result<Response, Error> {
    if request.account != service.binding.account()
        || !service.binding.roles().jmap()
        || service.loaded.bootstrap.profile() != service.binding.profile()
        || Presented::parse(request.credentials.password()).is_none_or(|p| p.id() != request.device)
    {
        return Err(Error::Forbidden);
    }
    let maximum = service
        .binding
        .upload_maximum()
        .min(service.resources.limits().message_bytes)
        .min(changes::MAX_BYTES) as u64;
    let (plan, mut meter) = crate::https_upload_body::Plan::start(
        &request,
        service.clock,
        control,
        service.admission.work(),
        maximum,
    )?;
    let body_deadline = plan.body_deadline;
    let uploads = Uploads {
        loaded: service.loaded,
        binding: service.binding,
        slots: service.slots,
        clock: service.clock,
        pending: &service.pending.uploads,
        password: request.credentials.password(),
    };
    let ingress = uploads.admit(&mut meter, body_deadline)?;
    let limit = usize::try_from(plan.maximum)
        .ok()
        .and_then(|n| n.checked_add(td_alloc::Budget::metadata_bytes()))
        .ok_or(Error::Capacity)?;
    let budget = td_alloc::Budget::new(limit).map_err(|_| Error::Busy)?;
    let mut sender = Sender::new(
        transport,
        control,
        service.clock,
        service.timeouts,
        body_deadline,
    )?;
    let bytes = plan.read(&request, &mut sender, &mut meter, &budget)?;
    match uploads.create_admitted(
        Input {
            account: request.account,
            device: request.device,
            bytes: &bytes,
            deadline: request.deadline,
        },
        &mut meter,
        &ingress,
    ) {
        Ok(outcome) => Response::created(
            request.account,
            outcome.blob,
            outcome.length,
            request.content_type,
            false,
        ),
        Err(owner::Error::Publication(changes::Error::Indeterminate)) => Ok(Response::uncertain()),
        Err(error) => Err(publication_error(error)),
    }
}

fn publication_error(error: owner::Error) -> Error {
    match error {
        owner::Error::Admission(error) => error,
        owner::Error::Publication(error) => match error {
            changes::Error::Unauthenticated | changes::Error::Policy => Error::Forbidden,
            changes::Error::Quota => Error::Quota,
            changes::Error::Capacity | changes::Error::Database | changes::Error::Credential(_) => {
                Error::Busy
            }
            changes::Error::Connection(postgres_probe::Error::Deadline) => Error::Deadline,
            changes::Error::Connection(postgres_probe::Error::Transport) => Error::Io {
                kind: std::io::ErrorKind::ConnectionReset,
                os_code: None,
            },
            _ => Error::Corrupt,
        },
    }
}
