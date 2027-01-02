//! A bounded outbox with one unforgeable reply ticket per request.
//! The host owns transport, deadlines, policy and URL resolution.
use super::dom::check;
use core::sync::atomic::{AtomicBool, Ordering};
use td_alloc::{Budget, BudgetShared, BudgetString, BudgetVec};
use td_js::{Argument, Binding, BindingError, Host, Reply, StrView, Termination};

const SLOTS: usize = 4;
use crate::address::MAX_URL;
const MAX_BODY: usize = 1 << 20;
const MAX_TYPE: usize = 2048;
// One fetch-service request has at most 64 fields of at most 8 KiB.
const MAX_FIELDS: usize = 64 * 8192;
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

struct Signal {
    cancelled: AtomicBool,
    pull: AtomicBool,
}

pub struct FetchTicket(BudgetShared<Signal>);

impl FetchTicket {
    /// Stop work when the request is no longer pending. Also true
    /// after delivery, page termination and destruction of the session.
    pub fn cancelled(&self) -> bool {
        self.0.cancelled.load(Ordering::Acquire)
    }

    pub fn try_clone(&self) -> Result<Self, td_alloc::BudgetError> {
        self.0.try_clone().map(Self)
    }

    /// A live response has at least one waiting body read.
    pub fn wants_chunk(&self) -> bool {
        !self.cancelled() && self.0.pull.load(Ordering::Acquire)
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
    /// Untrusted name:value lines. The host validates all fields at each hop.
    pub headers: BudgetString,
    pub body: Option<FetchBody>,
    pub credentials: FetchCredentials,
    pub same_origin_only: bool,
    /// Ask an `http` address, and each redirect to one, over `https`.
    pub upgrades: bool,
    pub reject_redirects: bool,
    /// An ordinary Fetch GET. The host may still supply a complete response.
    pub allow_stream: bool,
}

/// The host must filter the final URL and body according to the
/// request's policy before delivering a response. Include only the final
/// filtered name:value lines, with LF after each and no cookie fields.
pub enum FetchReply<'a> {
    Response {
        headers: &'a str,
        url: &'a str,
        status: u16,
        body: &'a [u8],
        redirected: bool,
    },
    /// Open a pull-driven response. A null-body status is immediately final.
    Stream {
        headers: &'a str,
        url: &'a str,
        status: u16,
        redirected: bool,
    },
    /// One requested frame, at most 64 KiB. An empty frame ends the
    /// stream and may arrive without a pull on an empty response.
    Chunk(&'a [u8]),
    NetworkError,
    Abort,
}

pub(super) struct Queue {
    pending: BudgetVec<Pending>,
    // Policies only describe same-origin connect permission.
    pub(super) same_origin_only: bool,
    pub(super) upgrades: bool,
}

struct Pending {
    id: u32,
    identity: BudgetShared<Signal>,
    allow_stream: bool,
    streaming: bool,
    request: Option<FetchRequest>,
    head: bool,
    sent: usize,
    reject_redirects: bool,
}

impl Drop for Pending {
    fn drop(&mut self) {
        self.identity.cancelled.store(true, Ordering::Release);
    }
}

impl Queue {
    pub fn new(budget: &Budget) -> Result<Self, Termination> {
        Ok(Self {
            pending: td_alloc::BudgetVec::with_capacity(budget, SLOTS)?,
            same_origin_only: false,
            upgrades: false,
        })
    }

    pub fn take(&mut self) -> Option<FetchRequest> {
        self.pending.iter_mut().find_map(|p| p.request.take())
    }

    pub fn answer<'a>(
        &mut self,
        ticket: &FetchTicket,
        reply: FetchReply<'a>,
    ) -> Option<[Argument<'a>; 6]> {
        let fields = match &reply {
            FetchReply::Stream { headers, .. } | FetchReply::Response { headers, .. } => *headers,
            _ => "",
        };
        let pos = self
            .pending
            .iter()
            .position(|p| p.request.is_none() && BudgetShared::ptr_eq(&p.identity, &ticket.0))?;
        let p = self.pending.get_mut(pos)?;
        let id = Argument::Number(f64::from(p.id));
        if p.streaming {
            match reply {
                FetchReply::Chunk(bytes) => {
                    if !p.identity.pull.swap(false, Ordering::AcqRel)
                        && !(bytes.is_empty() && p.sent == 0)
                    {
                        return None;
                    }
                    if bytes.len() <= 65536 && bytes.len() <= MAX_RESPONSE - p.sent {
                        p.sent += bytes.len();
                        if bytes.is_empty() {
                            self.pending.remove(pos)?;
                        }
                        return Some([
                            id,
                            Argument::Number(200.0),
                            Argument::Text(""),
                            Argument::Bytes(bytes),
                            Argument::Number(8.0),
                            Argument::Text(""),
                        ]);
                    }
                }
                FetchReply::NetworkError | FetchReply::Abort => {}
                _ => return None,
            }
        } else if let FetchReply::Stream {
            url,
            status,
            redirected,
            ..
        } = reply
        {
            if p.allow_stream
                && (200..=599).contains(&status)
                && url.len() <= MAX_URL
                && !(redirected && p.reject_redirects)
            {
                let empty = matches!(status, 204 | 205 | 304);
                if empty {
                    self.pending.remove(pos)?;
                } else {
                    p.streaming = true;
                }
                let flags = u8::from(redirected) + if empty { 2 } else { 4 };
                return Some([
                    id,
                    Argument::Number(f64::from(status)),
                    Argument::Text(url),
                    Argument::Bytes(&[]),
                    Argument::Number(f64::from(flags)),
                    Argument::Text(fields),
                ]);
            }
        } else if matches!(reply, FetchReply::Chunk(_)) {
            return None;
        }
        let p = self.pending.remove(pos)?;
        let (status, url, body, flags): (i32, &str, &[u8], u8) = match reply {
            FetchReply::Response {
                status,
                url,
                body,
                redirected,
                ..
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
            Argument::Text(if status > 0 { fields } else { "" }),
        ])
    }

    pub fn call(
        &mut self,
        host: &mut dyn crate::PageHost,
        call: &mut Binding<'_>,
    ) -> Result<Reply<'static>, BindingError> {
        let control = call.number(1)?;
        if control < 0.0 {
            if let Some(p) = self
                .pending
                .iter()
                .find(|p| p.id == (-control) as u32 && p.streaming)
            {
                p.identity.pull.store(true, Ordering::Release);
            }
            return Ok(Reply::Undefined);
        }
        let cancel = control as u32;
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
        let mut reference = BudgetString::new(b).map_err(Termination::from)?;
        if !super::dom::bounded_address(host, &mut reference, call.text(4)?, MAX_URL)? {
            return Err(refused());
        }
        let headers = text(b, host, call.text(7)?, MAX_FIELDS)?;
        let allow_stream = method == FetchMethod::Get && flags & 32 != 0;
        let body = match (flags & !32) >> 3 {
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
        let identity = BudgetShared::new(
            b,
            Signal {
                cancelled: AtomicBool::new(false),
                pull: AtomicBool::new(false),
            },
        )
        .map_err(|_| refused())?;
        let ticket = FetchTicket(identity.try_clone().map_err(|_| refused())?);
        let request = FetchRequest {
            ticket,
            reference,
            headers,
            method,
            body,
            credentials,
            same_origin_only,
            upgrades: self.upgrades,
            reject_redirects,
            allow_stream,
        };
        self.pending
            .push_within_capacity(Pending {
                id,
                identity,
                allow_stream,
                streaming: false,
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
