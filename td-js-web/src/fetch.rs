//! A bounded outbox with one unforgeable reply ticket per request.
//! The host owns transport, deadlines, policy and URL resolution.
use super::dom::check;
use core::sync::atomic::{AtomicBool, Ordering};
use td_alloc::{Budget, BudgetShared, BudgetString, BudgetVec};
use td_js::{Argument, Binding, BindingError, Host, Reply, StrView, Termination};

const SLOTS: usize = 4;
const MAX_URL: usize = 2048;
const MAX_BODY: usize = 1 << 20;
const MAX_TYPE: usize = 2048;
const MAX_RESPONSE: usize = 4 << 20;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FetchMethod {
    Get,
    Head,
    Post,
    Put,
    Delete,
    Patch,
    Options,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FetchCredentials {
    Omit,
    /// Include is capped at same-origin by the browser policy too.
    SameOrigin,
}

pub struct FetchTicket(BudgetShared<AtomicBool>);

impl FetchTicket {
    /// Stop work when the request is no longer pending. Also true
    /// after delivery, page termination and destruction of the session.
    pub fn cancelled(&self) -> bool {
        self.0.load(Ordering::Acquire)
    }
}

/// Page-supplied request bodies. Metadata must undergo the same
/// policy checks as other page-controlled request inputs.
pub enum FetchBody {
    Text(BudgetString),
    Bytes(td_alloc::Buffer<u8>),
    Blob {
        bytes: td_alloc::Buffer<u8>,
        media_type: BudgetString,
    },
}

impl FetchBody {
    pub fn as_bytes(&self) -> &[u8] {
        match self {
            Self::Text(text) => text.as_bytes(),
            Self::Bytes(bytes) | Self::Blob { bytes, .. } => bytes,
        }
    }

    pub fn content_type(&self) -> Option<&str> {
        match self {
            Self::Text(_) => Some("text/plain;charset=UTF-8"),
            Self::Blob { media_type, .. } if !media_type.is_empty() => Some(media_type),
            _ => None,
        }
    }
}

pub struct FetchRequest {
    pub ticket: FetchTicket,
    /// Untrusted page input, possibly relative. Resolve against the
    /// browser's document URL. Never pass this directly to a transport.
    pub reference: BudgetString,
    pub method: FetchMethod,
    pub body: Option<FetchBody>,
    pub credentials: FetchCredentials,
    pub same_origin_only: bool,
    pub reject_redirects: bool,
}

/// The host must filter the final URL and body according to the
/// request's policy before delivering a response. No raw headers.
pub enum FetchReply<'a> {
    Response {
        url: &'a str,
        status: u16,
        body: &'a [u8],
        redirected: bool,
    },
    NetworkError,
    Abort,
}

pub(super) struct Queue {
    pending: BudgetVec<Pending>,
    // Policies only describe same-origin connect permission.
    pub(super) same_origin_only: bool,
}

struct Pending {
    id: u32,
    identity: BudgetShared<AtomicBool>,
    request: Option<FetchRequest>,
    head: bool,
    sent: usize,
    reject_redirects: bool,
}

impl Drop for Pending {
    fn drop(&mut self) {
        self.identity.store(true, Ordering::Release);
    }
}

impl Queue {
    pub fn new(budget: &Budget) -> Result<Self, Termination> {
        Ok(Self {
            pending: td_alloc::BudgetVec::with_capacity(budget, SLOTS)?,
            same_origin_only: false,
        })
    }

    pub fn take(&mut self) -> Option<FetchRequest> {
        self.pending.iter_mut().find_map(|p| p.request.take())
    }

    pub fn answer<'a>(
        &mut self,
        ticket: &FetchTicket,
        reply: FetchReply<'a>,
    ) -> Option<[Argument<'a>; 5]> {
        let pos = self
            .pending
            .iter()
            .position(|p| p.request.is_none() && BudgetShared::ptr_eq(&p.identity, &ticket.0))?;
        let p = self.pending.remove(pos)?;
        let (status, url, body, flags): (i32, &str, &[u8], u8) = match reply {
            FetchReply::Response {
                status,
                url,
                body,
                redirected,
            } if (200..=599).contains(&status)
                && url.len() <= MAX_URL
                && body.len() <= MAX_RESPONSE - p.sent
                && !(redirected && p.reject_redirects) =>
            {
                let empty = p.head || matches!(status, 204 | 205 | 304);
                (
                    i32::from(status),
                    url,
                    if empty { &[] } else { body },
                    u8::from(redirected) + 2 * u8::from(empty),
                )
            }
            FetchReply::Abort => (-1, "", &[], 0),
            _ => (0, "", &[], 0),
        };
        Some([
            Argument::Number(f64::from(p.id)),
            Argument::Number(f64::from(status)),
            Argument::Text(url),
            Argument::Bytes(body),
            Argument::Number(f64::from(flags)),
        ])
    }

    pub fn call(
        &mut self,
        host: &mut dyn Host,
        call: &mut Binding<'_>,
    ) -> Result<Reply<'static>, BindingError> {
        let cancel = call.number(1)? as u32;
        if cancel != 0 {
            if let Some(pos) = self.pending.iter().position(|p| p.id == cancel) {
                self.pending.remove(pos);
            }
            return Ok(Reply::Undefined);
        }
        let Some(id) = (1..=SLOTS as u32).find(|id| !self.pending.iter().any(|p| p.id == *id))
        else {
            return Ok(Reply::Null);
        };
        let method = match call.number(2)? as u32 {
            0 => FetchMethod::Get,
            1 => FetchMethod::Head,
            2 => FetchMethod::Post,
            3 => FetchMethod::Put,
            4 => FetchMethod::Delete,
            5 => FetchMethod::Patch,
            6 => FetchMethod::Options,
            _ => return Ok(Reply::Null),
        };
        let flags = call.number(3)? as u32;
        let credentials = if flags & 1 == 0 {
            FetchCredentials::SameOrigin
        } else {
            FetchCredentials::Omit
        };
        let same_origin_only = self.same_origin_only || flags & 2 != 0;
        let reject_redirects = flags & 4 != 0;
        let b = self.pending.budget();
        let reference = text(b, host, call.text(4)?, MAX_URL)?;
        let body = match flags >> 3 {
            0 => None,
            1 => Some(FetchBody::Text(text(b, host, call.text(5)?, MAX_BODY)?)),
            kind @ (2 | 3) => {
                let source = call.buffer_source(5)?.ok_or_else(refused)?;
                if source.len() > MAX_BODY {
                    return Err(refused());
                }
                let mut bytes =
                    td_alloc::BudgetVec::with_capacity(b, source.len()).map_err(|_| refused())?;
                for chunk in source.chunks(4096) {
                    check(host)?;
                    bytes.try_extend_from_slice(chunk).map_err(|_| refused())?;
                }
                call.charge(bytes.len() as u32);
                let bytes = bytes.freeze();
                Some(if kind == 2 {
                    FetchBody::Bytes(bytes)
                } else {
                    let media_type = text(b, host, call.text(6)?, MAX_TYPE)?;
                    FetchBody::Blob { bytes, media_type }
                })
            }
            _ => return Err(refused()),
        };
        let sent = body.as_ref().map_or(0, |s| s.as_bytes().len());
        let identity = BudgetShared::new(b, AtomicBool::new(false)).map_err(|_| refused())?;
        let ticket = FetchTicket(identity.try_clone().map_err(|_| refused())?);
        let request = FetchRequest {
            ticket,
            reference,
            method,
            body,
            credentials,
            same_origin_only,
            reject_redirects,
        };
        self.pending
            .push_within_capacity(Pending {
                id,
                identity,
                request: Some(request),
                head: method == FetchMethod::Head,
                sent,
                reject_redirects,
            })
            .map_err(|_| refused())?;
        Ok(Reply::Number(f64::from(id)))
    }
}

fn refused() -> BindingError {
    BindingError::Type("Fetch failed")
}

fn text(
    b: &Budget,
    host: &mut dyn Host,
    s: StrView<'_>,
    limit: usize,
) -> Result<BudgetString, BindingError> {
    if s.len() > limit {
        return Err(refused());
    }
    let mut out = td_alloc::BudgetString::with_capacity(b, s.len()).map_err(|_| refused())?;
    for (i, c) in char::decode_utf16(s.units()).enumerate() {
        if i % 1024 == 0 {
            check(host)?;
        }
        let c = c.unwrap_or(char::REPLACEMENT_CHARACTER);
        if out.len() + c.len_utf8() > limit {
            return Err(refused());
        }
        out.try_push(c).map_err(|_| refused())?;
    }
    Ok(out)
}
