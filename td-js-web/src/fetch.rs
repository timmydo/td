//! A bounded outbox with one unforgeable reply ticket per request.
//! The host owns transport, deadlines, policy and URL resolution.
use super::dom::check;
use core::sync::atomic::{AtomicBool, Ordering};
use td_alloc::{Budget, BudgetShared, BudgetString, BudgetVec};
use td_js::{Argument, Binding, BindingError, Host, Reply, StrView, Termination};

const SLOTS: usize = 4;
const MAX_URL: usize = 2048;
const MAX_BODY: usize = 1 << 20;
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

pub struct FetchRequest {
    pub ticket: FetchTicket,
    /// Untrusted page input, possibly relative. Resolve against the
    /// browser's document URL. Never pass this directly to a transport.
    pub reference: BudgetString,
    pub method: FetchMethod,
    /// String uploads use text/plain;charset=UTF-8.
    pub body: Option<BudgetString>,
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
        body: &'a str,
        redirected: bool,
    },
    NetworkError,
    Abort,
}

pub(super) struct Queue {
    pending: BudgetVec<Pending>,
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
        let (status, url, body, flags) = match reply {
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
                    if empty { "" } else { body },
                    u8::from(redirected) + 2 * u8::from(empty),
                )
            }
            FetchReply::Abort => (-1, "", "", 0),
            _ => (0, "", "", 0),
        };
        Some([
            Argument::Number(f64::from(p.id)),
            Argument::Number(f64::from(status)),
            Argument::Text(url),
            Argument::Text(body),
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
        let same_origin_only = flags & 2 != 0;
        let reject_redirects = flags & 4 != 0;
        let b = self.pending.budget();
        let reference = text(b, host, call.text(4)?, MAX_URL)?;
        let body = if flags & 8 != 0 {
            Some(text(b, host, call.text(5)?, MAX_BODY)?)
        } else {
            None
        };
        let sent = body.as_ref().map_or(0, |s| s.len());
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
