//! Operator-only control plane. The live transport never accepts request
//! lines. Offline exchanges never read a client file or a credential.
use super::{bootstrap, cleanup, exchange::Reply};
use crate::{
    context, google, parse,
    profile::{Profile, Result},
};
use std::io::{self, Write};
use td_json::arena::{Token, Value};

pub(crate) enum Task<'a> {
    Bootstrap(&'a str),
    Cleanup(Option<&'a str>),
}

pub(crate) fn plan(p: &Profile<'_>, user: &str, out: &mut impl Write) -> Result<()> {
    bootstrap::plan(p, user, out)
}

pub(crate) fn run(
    p: &Profile<'_>,
    client: Option<&str>,
    task: Task<'_>,
    out: &mut impl Write,
) -> Result<()> {
    match task {
        Task::Bootstrap(user) => bootstrap::check(p, user)?,
        Task::Cleanup(confirm) => cleanup::allowed(p, confirm)?,
    }
    let mut net = [0; 4096];
    let mut reply = Reply {
        bytes: [0; 65537],
        tokens: [Token::EMPTY; 4096],
    };
    let mut dispatch = |credentials: Option<(&str, &str)>| {
        let mut api = Api {
            credentials,
            out,
            reply: &mut reply,
        };
        match task {
            Task::Bootstrap(user) => bootstrap::run(p, user, &mut api),
            Task::Cleanup(confirm) => cleanup::run(p, confirm, &mut api),
        }
    };
    if let Some(file) = client {
        let helper = context::helper(&mut net)?;
        google::with_operator(helper, file, p.project(), |access| {
            dispatch(Some((helper, access)))
        })
    } else {
        dispatch(None)
    }
}

pub(super) struct Api<'a> {
    credentials: Option<(&'a str, &'a str)>,
    pub out: &'a mut dyn Write,
    reply: &'a mut Reply,
}

const BAD: &str = "unexpected Google response";
pub(super) const IO: &str = "operator exchange failed, inspect cloud state before retry";
impl Api<'_> {
    pub fn pause(&self) {
        if self.credentials.is_some() {
            std::thread::sleep(std::time::Duration::from_secs(2));
        }
    }
    pub fn send(
        &mut self,
        method: &str,
        url: &str,
        body: Option<&str>,
    ) -> Result<Option<Value<'_>>> {
        let v = if let Some((helper, access)) = self.credentials {
            let used = google::call(
                helper,
                &["operator", method, url],
                &[
                    access.as_bytes(),
                    b"\n",
                    body.unwrap_or_default().as_bytes(),
                ],
                &mut self.reply.bytes,
            )
            .map_err(|_| IO)?;
            parse(
                self.reply.bytes.get_mut(..used).ok_or(IO)?,
                &mut self.reply.tokens,
            )?
        } else {
            write!(
                self.out,
                r#"{{"type":"request","method":"{method}","url":"{url}""#
            )
            .map_err(|_| IO)?;
            if let Some(data) = body {
                write!(self.out, r#","body":{data}"#).map_err(|_| IO)?;
            }
            writeln!(self.out, "}}")
                .and_then(|()| self.out.flush())
                .map_err(|_| IO)?;
            self.reply.read(&mut io::stdin().lock())?
        };
        let status = v.get("status").and_then(|s| s.as_number()).ok_or(BAD)?;
        if status == "404" && method == "GET" {
            if v.get("body").and_then(|o| o.as_object()).map(|o| o.len()) != Some(0) {
                return Err(BAD);
            }
            return Ok(None);
        }
        let object_delete =
            method == "DELETE" && url.starts_with("https://storage.googleapis.com/");
        if object_delete && status != "204"
            || !object_delete && status != "200" && !(method == "POST" && status == "201")
        {
            return Err(BAD);
        }
        let value = v.get("body").ok_or(BAD)?;
        if value.as_object().is_none()
            || value.get("error").is_some()
            || object_delete && value.as_object().is_some_and(|o| o.len() != 0)
        {
            return Err(BAD);
        }
        Ok(Some(value))
    }
    pub fn require(&mut self, method: &str, url: &str, body: Option<&str>) -> Result<Value<'_>> {
        self.send(method, url, body)?
            .ok_or("expected Google resource missing")
    }
}
