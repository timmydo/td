//! Operator-only control plane. The live transport never accepts request
//! lines. Offline exchanges never read a client file or a credential.
use super::{bootstrap, cleanup, exchange::Reply};
use crate::{
    context, google, parse,
    profile::{Profile, Result},
};
use std::io::{self, Write};
use td_json::arena::{Token, Value};

pub(crate) mod session;

pub(crate) enum Task<'a> {
    Bootstrap(&'a str),
    Cleanup(Option<&'a str>),
}

pub(crate) fn plan(p: &Profile<'_>, user: &str, out: &mut impl Write) -> Result<()> {
    bootstrap::plan(p, user, out)
}

pub(crate) fn run(
    p: &Profile<'_>,
    client: Option<(&str, crate::signin::Browser)>,
    task: Task<'_>,
    out: &mut impl Write,
) -> Result<()> {
    match task {
        Task::Bootstrap(user) => bootstrap::check(p, user)?,
        Task::Cleanup(confirm) => cleanup::allowed(p, confirm)?,
    }
    if let Some((file, browser)) = client {
        let mut net = [0; 4096];
        let helper = context::helper(&mut net)?;
        google::with_operator(helper, file, p.project(), browser, |access| {
            dispatch(
                p,
                task,
                Some(Credentials {
                    helper,
                    access,
                    limit: None,
                }),
                out,
            )
        })
    } else {
        dispatch(p, task, None, out)
    }
}

struct Credentials<'a> {
    helper: &'a str,
    access: &'a str,
    limit: Option<&'a session::Lifetime>,
}

fn dispatch(
    p: &Profile<'_>,
    task: Task<'_>,
    credentials: Option<Credentials<'_>>,
    out: &mut impl Write,
) -> Result<()> {
    let mut reply = Reply {
        bytes: [0; 65537],
        tokens: [Token::EMPTY; 4096],
    };
    let mut api = Api {
        credentials,
        out,
        reply: &mut reply,
    };
    match task {
        Task::Bootstrap(user) => bootstrap::run(p, user, &mut api),
        Task::Cleanup(confirm) => cleanup::run(p, confirm, &mut api),
    }
}

pub(super) struct Api<'a> {
    credentials: Option<Credentials<'a>>,
    pub out: &'a mut dyn Write,
    reply: &'a mut Reply,
}

const BAD: &str = "unexpected Google response";
pub(super) const IO: &str = "operator exchange failed, inspect cloud state before retry";

// Never print a URL, a provider message or a child stream.
fn operation(url: &str) -> &'static str {
    if url.starts_with("https://serviceusage.googleapis.com/v1/operations/") {
        return "API activation status";
    }
    if url.starts_with("https://serviceusage.googleapis.com/") {
        return match url
            .split_once('?')
            .map_or(url, |(path, _)| path)
            .rsplit('/')
            .next()
        {
            Some("iam.googleapis.com") => "Service Usage (IAM)",
            Some("iamcredentials.googleapis.com") => "Service Usage (IAM Credentials)",
            Some("storage.googleapis.com") => "Service Usage (Storage)",
            Some("compute.googleapis.com") => "Service Usage (Compute)",
            _ => "Service Usage",
        };
    }
    let policy = url.contains("IamPolicy");
    if url.starts_with("https://cloudresourcemanager.googleapis.com/") {
        if policy {
            "project policy"
        } else {
            "project metadata"
        }
    } else if let Some(path) = url.strip_prefix("https://iam.googleapis.com/v1/projects/") {
        if policy {
            "service account policy"
        } else if path.split('/').nth(1) == Some("roles") {
            "custom role"
        } else {
            "service account"
        }
    } else if let Some(path) = url.strip_prefix("https://storage.googleapis.com/storage/v1/b/") {
        match path.split(['/', '?']).nth(1) {
            Some("iam") => "bucket policy",
            Some("o") => "staging objects",
            _ => "staging bucket",
        }
    } else if url.starts_with("https://storage.googleapis.com/storage/v1/b?") {
        "staging bucket"
    } else {
        "Compute resource"
    }
}

impl Api<'_> {
    pub fn progress(&self, step: &str) {
        if self.credentials.is_some() {
            eprintln!("td-infra: {step}");
        }
    }

    pub fn pause(&self) {
        self.wait_seconds(2);
    }

    pub fn wait_seconds(&self, seconds: u64) {
        if self.credentials.is_some() {
            std::thread::sleep(std::time::Duration::from_secs(seconds));
        }
    }
    pub fn send(
        &mut self,
        method: &str,
        url: &str,
        body: Option<&str>,
    ) -> Result<Option<Value<'_>>> {
        let v = if let Some(Credentials {
            helper,
            access,
            limit,
        }) = &self.credentials
        {
            if let Some(clock) = limit {
                clock.remaining()?;
            }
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
            .map_err(|reason| {
                eprintln!("td-infra: {method} {} failed ({reason})", operation(url));
                IO
            })?;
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

#[cfg(test)]
mod tests {
    use super::operation;

    #[test]
    fn distinguish_collection_names_from_resource_names() {
        assert_eq!(operation("https://iam.googleapis.com/v1/projects/roles-demo/serviceAccounts/roles-test@roles-demo.iam.gserviceaccount.com"), "service account");
        assert_eq!(
            operation("https://iam.googleapis.com/v1/projects/roles-demo/roles"),
            "custom role"
        );
        assert_eq!(
            operation("https://storage.googleapis.com/storage/v1/b/iam"),
            "staging bucket"
        );
        assert_eq!(operation("https://storage.googleapis.com/storage/v1/b/iam/iam?optionsRequestedPolicyVersion=3"), "bucket policy");
    }
}
