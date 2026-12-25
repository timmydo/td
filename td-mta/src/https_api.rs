//! Authenticated td-mail API work on the fixed HTTPS body worker.
use crate::{
    admission::timers::{self, TimeoutPlan},
    bounded::TextBuffer,
    http_request::{self, BodyReader, Framing, QUANTUM},
    https_download::Failure,
    https_exchange::Sender,
    ids::DeviceId,
    jmap_request::{self, dispatch, response},
    jmap_session::Session,
    limits::ResourcePlan,
    ports::{Deadline, Error, IoProgress},
    store_fs::{ResponseError, ResponseRetention},
};
use std::{thread, time::Duration};
use td_json::arena;

pub use crate::https_exchange::Completion;

pub struct Request<'a> {
    /// The backend may honor this only after complete body framing and flush.
    pub keep_alive: bool,
    pub device: DeviceId,
    pub credentials: &'a crate::http_auth::BasicCredentials,
    pub framing: Framing,
    pub prefix: &'a [u8],
    pub expect_continue: bool,
    pub deadline: Deadline,
}

/// State created, maintained and dropped by one bounded HTTPS body worker.
/// It must establish fresh request authority before each operation.
pub trait Worker {
    fn download(
        &mut self,
        _request: &crate::https_download::Request<'_>,
        _transport: &mut dyn crate::ports::Transport,
        _control: &crate::smtp_receiving::Control,
    ) -> Option<Result<Completion, crate::https_download::Failure>> {
        None
    }

    fn maintain(&mut self) -> Result<(), Error> {
        Ok(())
    }
    fn api(
        &mut self,
        request: Request<'_>,
        transport: &mut dyn crate::ports::Transport,
        control: &crate::smtp_receiving::Control,
    ) -> Result<Completion, crate::https_download::Failure>;
}

#[derive(Debug)]
pub(crate) enum ApiError {
    Request(jmap_request::Error),
    Io(Error),
}
impl From<Error> for ApiError {
    fn from(value: Error) -> Self {
        Self::Io(value)
    }
}
fn parser(error: arena::Error) -> ApiError {
    ApiError::Request(match error.kind {
        arena::ErrorKind::Syntax => jmap_request::Error::NotJson,
        arena::ErrorKind::Limit(arena::ParseLimit::Bytes) => jmap_request::Error::MaxSizeRequest,
        arena::ErrorKind::Limit(kind) => jmap_request::Error::Resource(kind),
        arena::ErrorKind::Storage => jmap_request::Error::Storage,
    })
}
pub(crate) fn dispatch_error(error: dispatch::Error) -> ApiError {
    ApiError::Io(match error {
        dispatch::Error::Storage(error) => error,
        dispatch::Error::ExecutionDeadline => Error::Deadline,
        dispatch::Error::StorageBusy => Error::Busy,
        dispatch::Error::Forbidden => Error::Forbidden,
        _ => Error::Capacity,
    })
}
pub(crate) fn response_error(error: ResponseError) -> ApiError {
    ApiError::Io(match error {
        ResponseError::Store(error) => error,
        ResponseError::Ledger(_) => Error::Busy,
    })
}
fn wire_error(error: jmap_request::wire::Error) -> ApiError {
    ApiError::Io(match error {
        jmap_request::wire::Error::Storage(error) => error,
        _ => Error::Capacity,
    })
}
fn body_error(error: http_request::Error) -> ApiError {
    match error {
        http_request::Error::Limit => ApiError::Request(jmap_request::Error::MaxSizeRequest),
        _ => ApiError::Io(Error::Invalid),
    }
}
/// Shared bounded HTTP/JMAP framing. Storage admission and fresh authorization
/// remain with the backend that owns the response and dispatch snapshot.
pub(crate) struct Exchange<'a> {
    pub(crate) capabilities: &'static [&'static str],
    pub(crate) resources: &'a ResourcePlan,
    pub(crate) memory: &'a crate::https_api_storage::RequestMemory,
    pub(crate) session: &'a Session,
    pub(crate) response_maximum: u64,
    pub(crate) timeouts: &'a TimeoutPlan,
}
impl<'a> Exchange<'a> {
    pub(crate) fn begin(
        &self,
        request: &Request<'_>,
        sender: &mut Sender<'_>,
    ) -> Result<crate::ports::Tick, ApiError> {
        let limits = self.resources.limits();
        let start = sender.last;
        sender.deadline = timers::deadline(
            start,
            self.timeouts
                .http_exchange_seconds(limits.json_bytes as u64, self.response_maximum)
                .map_err(|_| Error::Capacity)?,
        )
        .map_err(|_| Error::Capacity)?
        .min(request.deadline);
        sender.idle = sender.deadline;
        sender.check()?;
        jmap_request::Request::validate_resources(self.resources).map_err(ApiError::Request)?;
        Ok(start)
    }
    pub(crate) fn receive<'c, 's, 'sr, 'data>(
        &self,
        request: &Request<'_>,
        sender: &mut Sender<'_>,
        start: crate::ports::Tick,
        retention: &mut ResponseRetention<'c, 's, 'sr, 'data>,
        authorize: impl FnOnce(Deadline) -> Result<(), Error>,
    ) -> Result<(response::Plan<'a>, Deadline), ApiError> {
        let limits = self.resources.limits();
        if retention.maximum() != self.response_maximum {
            return Err(Error::Capacity.into());
        }
        let wire_max = (limits.json_bytes as u64)
            .checked_mul(8)
            .and_then(|n| n.checked_add(65536))
            .ok_or(Error::Capacity)?;
        let mut body = BodyReader::new(request.framing, limits.json_bytes as u64, wire_max)
            .map_err(body_error)?;
        let (mut bytes, tokens) = self.memory.allocate(self.resources)?;
        let transfer = timers::deadline(
            start,
            self.timeouts
                .http_transfer_seconds(limits.json_bytes as u64)
                .map_err(|_| Error::Capacity)?,
        )
        .map_err(|_| Error::Capacity)?
        .min(sender.deadline);
        if request.expect_continue {
            sender.idle =
                timers::deadline(sender.last, self.timeouts.limits().response_idle_seconds)
                    .map_err(|_| Error::Capacity)?
                    .min(transfer);
            sender.write(b"HTTP/1.1 100 Continue\r\n\r\n")?;
            sender.flush()?;
            // A fully flushed interim response permits one subsequent final response.
            sender.started = false;
        }
        sender.idle = timers::deadline(sender.last, self.timeouts.limits().body_idle_seconds)
            .map_err(|_| Error::Capacity)?
            .min(transfer);
        let mut input = [0; QUANTUM];
        let mut output = [0; QUANTUM];
        let mut used = request.prefix.len();
        input
            .get_mut(..used)
            .ok_or(Error::Invalid)?
            .copy_from_slice(request.prefix);
        let mut length = 0usize;
        loop {
            sender.check()?;
            let next = body
                .feed(input.get(..used).ok_or(Error::Invalid)?, &mut output)
                .map_err(body_error)?;
            let end = length.checked_add(next.written).ok_or(Error::Capacity)?;
            bytes
                .get_mut(length..end)
                .ok_or(Error::Capacity)?
                .copy_from_slice(output.get(..next.written).ok_or(Error::Invalid)?);
            length = end;
            if next.complete {
                if request.keep_alive {
                    let tail = input.get(next.consumed..used).ok_or(Error::Invalid)?;
                    sender
                        .completion
                        .tail
                        .try_reserve_exact(tail.len())
                        .map_err(|_| Error::Capacity)?;
                    sender.completion.tail.extend_from_slice(tail);
                    sender.completion.keep_alive = true;
                }
                break;
            }
            if next.consumed != used {
                return Err(Error::Invalid.into());
            }
            used = match sender.transport.read(&mut input)? {
                IoProgress::Bytes(n) if n > 0 && n <= input.len() => {
                    sender.check()?;
                    sender.idle =
                        timers::deadline(sender.last, self.timeouts.limits().body_idle_seconds)
                            .map_err(|_| Error::Capacity)?
                            .min(transfer);
                    n
                }
                IoProgress::Pending => {
                    thread::sleep(Duration::from_millis(5));
                    0
                }
                _ => return Err(Error::Invalid.into()),
            };
        }
        sender.check()?;
        sender.idle = sender.deadline;
        authorize(sender.deadline)?;
        // Retention requires a strictly earlier execution phase, even when
        // the original request allowance is shorter than the policy budget.
        let outer_tick = sender
            .deadline
            .tick()
            .0
            .checked_sub(1)
            .ok_or(Error::Deadline)?;
        let execution = timers::deadline(sender.last, self.timeouts.execution_seconds())
            .map_err(|_| Error::Capacity)?
            .min(Deadline::after(crate::ports::Tick(outer_tick), 0)?);
        let mut cursor = arena::OwnedCursor::with_input_length(
            bytes,
            tokens,
            length,
            arena::ParseLimits {
                max_bytes: limits.json_bytes,
                max_depth: limits.json_depth,
                max_tokens: limits.json_tokens,
            },
        )
        .map_err(|error| parser(error.error()))?;
        loop {
            sender.check()?;
            if !retention.admit_before(execution)? {
                return Err(Error::Deadline.into());
            }
            if cursor.step().map_err(parser)? {
                break;
            }
        }
        sender.check()?;
        let document = cursor.finish().map_err(|error| parser(error.error()))?;
        let mut validation =
            jmap_request::OwnedValidation::new(document, self.resources, self.capabilities)
                .map_err(|error| ApiError::Request(error.error()))?;
        loop {
            sender.check()?;
            if !retention.admit_before(execution)? {
                return Err(Error::Deadline.into());
            }
            if validation.step().map_err(ApiError::Request)? {
                break;
            }
        }
        sender.check()?;
        let validated_request = validation
            .finish()
            .map_err(|error| ApiError::Request(error.error()))?;
        let mut plan = response::Preflight::new(
            validated_request,
            self.session.state()?,
            retention.maximum(),
        )
        .map_err(|_| Error::Capacity)?;
        loop {
            sender.check()?;
            if !retention.admit_before(execution)? {
                return Err(Error::Deadline.into());
            }
            if plan.step(&mut output).map_err(|_| Error::Capacity)? {
                break;
            }
        }
        sender.check()?;
        Ok((plan.finish().map_err(|_| Error::Capacity)?, execution))
    }
}
/// Run one API request and answer what is wrong with it.
pub(crate) fn answer<'io>(
    mut sender: Sender<'io>,
    responses: &crate::store_fs::ResponseCoordinator<'_, '_>,
    execute: impl FnOnce(&mut Sender<'io>) -> Result<(), ApiError>,
) -> Result<Completion, Failure> {
    let result = execute(&mut sender);
    let result = if responses.admission_stopped() {
        Err(Error::WriterStopped)
    } else {
        match result {
            Ok(()) => Ok(()),
            Err(ApiError::Request(error)) => problem(&mut sender, error),
            Err(ApiError::Io(error)) => Err(error),
        }
    };
    result.map_err(|error| {
        if sender.started {
            Failure::Started(error)
        } else {
            Failure::Before(error)
        }
    })?;
    Ok(sender.completion)
}
pub(crate) fn send_response(
    mut complete: dispatch::Completed<'_, '_, '_, '_, '_>,
    sender: &mut Sender<'_>,
) -> Result<(), ApiError> {
    let mut output = [0; QUANTUM];
    let mut encoder = complete.encoder().map_err(wire_error)?;
    loop {
        sender.check()?;
        if encoder.count_step(&mut output).map_err(wire_error)? {
            break;
        }
    }
    let length = encoder.begin_output().map_err(wire_error)?;
    sender.check()?;
    sender.idle = timers::deadline(sender.last, sender.timeouts.limits().response_idle_seconds)
        .map_err(|_| Error::Capacity)?
        .min(sender.deadline);
    headers(sender, 200, "application/json", length)?;
    loop {
        sender.check()?;
        let next = encoder.poll_output(&mut output).map_err(wire_error)?;
        sender.write(output.get(..next.written).ok_or(Error::Invalid)?)?;
        if next.complete {
            break;
        }
    }
    encoder.finish().map_err(wire_error)?;
    sender.flush()?;
    drop(complete);
    Ok(())
}

fn headers(sender: &mut Sender<'_>, status: u16, media: &str, length: u64) -> Result<(), Error> {
    let mut bytes = [0; 1024];
    let mut out = TextBuffer::new(&mut bytes);
    let reason = match status {
        200 => "OK",
        400 => "Bad Request",
        _ => "Service Unavailable",
    };
    out.format(format_args!(
        concat!(
            "HTTP/1.1 {} {}\r\nDate: {}\r\nConnection: {}\r\n",
            "Content-Type: {}\r\nContent-Length: {}\r\nCache-Control: no-store\r\nX-Content-Type-Options: nosniff\r\n\r\n"
        ),
        status,
        reason,
        crate::https::http_date(sender.clock.sample()?.utc_ms)?,
        if sender.completion.keep_alive { "keep-alive" } else { "close" },
        media,
        length,
    ))
    .map_err(|_| Error::Capacity)?;
    let length = out.len();
    sender.write(bytes.get(..length).ok_or(Error::Invalid)?)
}
pub(crate) fn problem(sender: &mut Sender<'_>, error: jmap_request::Error) -> Result<(), Error> {
    let body: &[u8] = match error {
        jmap_request::Error::NotJson => br#"{"type":"urn:ietf:params:jmap:error:notJSON","status":400}"#,
        jmap_request::Error::NotRequest => br#"{"type":"urn:ietf:params:jmap:error:notRequest","status":400}"#,
        jmap_request::Error::UnknownCapability => br#"{"type":"urn:ietf:params:jmap:error:unknownCapability","status":400}"#,
        jmap_request::Error::MaxSizeRequest => br#"{"type":"urn:ietf:params:jmap:error:limit","status":400,"limit":"maxSizeRequest"}"#,
        jmap_request::Error::MaxCallsInRequest => br#"{"type":"urn:ietf:params:jmap:error:limit","status":400,"limit":"maxCallsInRequest"}"#,
        jmap_request::Error::Configuration | jmap_request::Error::Storage
        | jmap_request::Error::Resource(_) => return Err(Error::Capacity),
    };
    if sender.started {
        return Err(Error::Invalid);
    }
    sender.check()?;
    sender.idle = timers::deadline(sender.last, sender.timeouts.limits().response_idle_seconds)
        .map_err(|_| Error::Capacity)?
        .min(sender.deadline);
    headers(sender, 400, "application/problem+json", body.len() as u64)?;
    sender.write(body)?;
    sender.flush()
}
