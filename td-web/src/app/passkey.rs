//! A website key prompt is part of the window. Only this thread sees
//! keystrokes. The renderer receives public WebAuthn outputs.
use super::*;
use std::io::Read;
use td_fido::{
    fido_device::{Cancellation, Device, Program, Session},
    fido_pin::{SiteReply, Website},
    fido_transaction::Transaction,
};
use td_js_web::{PasskeyRequest, PasskeyResponse};
use td_ui::chrome::{Panel, Row};

const WAIT: Duration = Duration::from_secs(120);
struct Browser;
impl Program for Browser {
    const PATH: &'static str = "/app/bin/td-web";
    const ROOT: &'static str = "";
    const DESKTOP: &'static str = "";
    const BROWSER: &'static str = crate::KEY_WORKER;
}

#[derive(Clone, Copy)]
struct Request {
    host: [u8; 253],
    len: usize,
    client_hash: [u8; 32],
    handle: Option<[u8; 32]>,
}
impl Request {
    fn site(&self) -> Option<Website<'_>> {
        Some(Website {
            host: std::str::from_utf8(self.host.get(..self.len)?).ok()?,
            client_hash: self.client_hash,
            handle: self.handle,
        })
    }
}

fn pack(reply: SiteReply<'_>) -> Option<[u8; 1024]> {
    let mut data = [0; 1024];
    let mut rest = data.as_mut_slice();
    for part in [
        reply.authenticator,
        reply.raw_id,
        reply.user,
        reply.signature,
    ] {
        let (size, tail) = rest.split_first_chunk_mut::<2>()?;
        *size = u16::try_from(part.len()).ok()?.to_be_bytes();
        let (field, tail) = tail.split_at_mut_checked(part.len())?;
        field.copy_from_slice(part);
        rest = tail;
    }
    Some(data)
}

fn encoded<'a>(input: &[u8], out: &'a mut [u8]) -> Option<&'a str> {
    let n = td_encoding::base64_into(input, out)?;
    let part = out.get_mut(..n)?;
    for b in part.iter_mut() {
        match *b {
            b'+' => *b = b'-',
            b'/' => *b = b'_',
            _ => {}
        }
    }
    Some(std::str::from_utf8(part).ok()?.trim_end_matches('='))
}

pub(crate) struct Answer {
    form: NodeId,
    client: [u8; 512],
    len: usize,
    data: [u8; 1024],
}

impl Answer {
    pub(crate) fn fields(&self) -> Option<PasskeyResponse<'_>> {
        let mut rest = self.data.as_slice();
        fn take<'a>(rest: &mut &'a [u8]) -> Option<&'a [u8]> {
            let (n, tail) = rest.split_first_chunk::<2>()?;
            let (value, tail) = tail.split_at_checked(usize::from(u16::from_be_bytes(*n)))?;
            *rest = tail;
            Some(value)
        }
        Some(PasskeyResponse {
            client: self.client.get(..self.len)?,
            authenticator: take(&mut rest)?,
            raw_id: take(&mut rest)?,
            user: take(&mut rest)?,
            signature: take(&mut rest)?,
        })
    }

    pub(super) fn matches(&self, body: &[u8]) -> Option<()> {
        let f = self.fields()?;
        let parts = [f.client, f.authenticator, f.raw_id, f.user, f.signature];
        let fields = if f.user.is_empty() {
            parts.get(..2)?
        } else {
            parts.as_slice()
        };
        let mut text = body.strip_prefix(b"passkey=")?;
        let mut buf = [0; 1024];
        for (i, field) in fields.iter().enumerate() {
            if i != 0 {
                text = text.strip_prefix(b".")?;
            }
            text = text.strip_prefix(encoded(field, &mut buf)?.as_bytes())?;
        }
        text.is_empty().then_some(())
    }
}

struct Pin {
    bytes: [u8; 64],
}
impl Drop for Pin {
    fn drop(&mut self) {
        self.bytes.fill(0);
        std::hint::black_box(&self.bytes);
    }
}

struct WorkerReply {
    retries: Receiver<u8>,
    cancel: Cancellation,
    pin: mpsc::SyncSender<td_fido::fido_pin::Pin>,
    answer: Receiver<[u8; 1024]>,
}

fn remaining(end: Instant) -> Option<Duration> {
    end.checked_duration_since(Instant::now())
        .filter(|d| !d.is_zero())
}

impl WorkerReply {
    fn start(
        budget: &Budget,
        request: Request,
        workers: &Arc<AtomicUsize>,
        end: Instant,
    ) -> Option<Self> {
        let cancel = Cancellation::new();
        let revoked = Cancellation::clone(&cancel);
        let (send_retries, retries) = mpsc::sync_channel(1);
        let (pin, receive_pin) = mpsc::sync_channel::<td_fido::fido_pin::Pin>(1);
        let (send_answer, answer) = mpsc::sync_channel(1);
        if workers.load(Ordering::SeqCst) >= MAX_WORKERS {
            return None;
        }
        workers.fetch_add(1, Ordering::SeqCst);
        let worker = Worker(Arc::clone(workers));
        subresource::fetch_thread(budget, "td-web key")
            .spawn(move || -> Option<()> {
                let _worker = worker;
                let device = Device::sole_browser().ok()?;
                let session = Session::<Browser>::open_cancellable(device, end, revoked).ok()?;
                let mut random = std::fs::File::open("/dev/urandom").ok()?;
                let data = Transaction::new(session)
                    .ok()?
                    .website(
                        request.site()?,
                        |tries| {
                            send_retries.send(tries).map_err(|_| String::new())?;
                            let secret = receive_pin
                                .recv_timeout(remaining(end).ok_or_else(String::new)?)
                                .map_err(|_| String::new())?;
                            Ok(secret)
                        },
                        &mut |out| random.read_exact(out).map_err(|_| String::new()),
                        pack,
                    )
                    .ok()??;
                send_answer.send(data).ok()
            })
            .ok()?;
        Some(Self {
            retries,
            pin,
            answer,
            cancel,
        })
    }
}

pub(super) struct Prompt {
    form: NodeId,
    end: Instant,
    client: [u8; 512],
    len: usize,
    request: Request,
    painted: bool,
    worker: Option<WorkerReply>,
    retries: u8,
    pin: Option<Pin>,
}

impl Prompt {
    fn new(url: &Url, form: NodeId, intent: PasskeyRequest) -> Option<Self> {
        use td_primitives::sha::{Digest, Sha256};
        let host = url.destination.host.as_str();
        if !url.https
            || url.origin().strip_prefix("https://") != Some(host)
            || !(Website {
                host,
                client_hash: [0; 32],
                handle: intent.handle,
            })
            .valid_host()
        {
            return None;
        }
        let mut client = [0; 512];
        let mut buffer = [0; 44];
        let challenge = encoded(&intent.challenge, &mut buffer)?;
        let operation = if intent.handle.is_some() {
            "create"
        } else {
            "get"
        };
        let text=td_alloc::format_into(&mut client,format_args!(
            r#"{{"type":"webauthn.{operation}","challenge":"{challenge}","origin":"{}","crossOrigin":false}}"#,url.origin())).ok()?;
        let len = text.len();
        let mut request = Request {
            host: [0; 253],
            len: host.len(),
            client_hash: Sha256::digest(text.as_bytes()),
            handle: intent.handle,
        };
        request
            .host
            .get_mut(..host.len())?
            .copy_from_slice(host.as_bytes());
        Some(Self {
            form,
            end: Instant::now().checked_add(WAIT)?,
            client,
            len,
            request,
            painted: false,
            worker: None,
            retries: 0,
            pin: Some(Pin { bytes: [0; 64] }),
        })
    }

    #[cfg(test)]
    pub(super) fn simulated(
        &self,
        reply: SiteReply<'_>,
        memory: &Budget,
    ) -> Option<BudgetShared<Answer>> {
        self.answer(pack(reply)?, memory)
    }

    #[cfg(test)]
    pub(super) fn ceremony(&self) -> Option<Website<'_>> {
        self.request.site()
    }

    #[cfg(test)]
    pub(super) fn simulate_pin(
        &mut self,
    ) -> (
        Cancellation,
        Receiver<td_fido::fido_pin::Pin>,
        mpsc::SyncSender<[u8; 1024]>,
    ) {
        let cancel = Cancellation::new();
        let (pin, receive) = mpsc::sync_channel(1);
        let (send, answer) = mpsc::sync_channel(1);
        self.worker = Some(WorkerReply {
            retries: mpsc::sync_channel(1).1,
            cancel: Cancellation::clone(&cancel),
            pin,
            answer,
        });
        self.retries = 5;
        self.painted = false;
        (cancel, receive, send)
    }

    #[cfg(test)]
    pub(super) fn expire(&mut self) {
        self.end = Instant::now();
    }

    fn host(&self) -> Option<&str> {
        Some(self.request.site()?.host)
    }
    pub(super) fn answer(&self, data: [u8; 1024], budget: &Budget) -> Option<BudgetShared<Answer>> {
        BudgetShared::new(
            budget,
            Answer {
                form: self.form,
                client: self.client,
                len: self.len,
                data,
            },
        )
        .ok()
    }
    fn input(&mut self, chord: &str, budget: &Budget, workers: &Arc<AtomicUsize>) -> Option<()> {
        if chord == "Escape" || remaining(self.end).is_none() {
            return None;
        }
        if !self.painted {
            return Some(());
        }
        let Some(worker) = &self.worker else {
            if chord == "Return" {
                self.worker = Some(WorkerReply::start(budget, self.request, workers, self.end)?);
                self.painted = false;
            }
            return Some(());
        };
        if self.retries == 0 || self.pin.is_none() {
            return Some(());
        }
        let (length, bytes) = self.pin.as_mut()?.bytes.split_first_mut()?;
        match chord {
            "Return" if *length >= 4 => {
                let value = bytes.get(..usize::from(*length))?;
                let ready = td_fido::fido_pin::Pin::copy(value).ok()?;
                self.pin = None;
                worker.pin.try_send(ready).ok()?;
                self.painted = false;
            }
            "Backspace" | "BackSpace" if *length != 0 => {
                *length -= 1;
                *bytes.get_mut(usize::from(*length))? = 0;
            }
            _ => {
                let c = if chord == "space" { " " } else { chord };
                if let [b @ 32..=126] = c.as_bytes() {
                    if let Some(dst) = bytes.get_mut(usize::from(*length)) {
                        *dst = *b;
                        *length += 1;
                    }
                }
            }
        }
        Some(())
    }
    fn poll(&mut self, redraw: &mut bool) -> Option<Option<[u8; 1024]>> {
        remaining(self.end)?;
        let Some(worker) = &mut self.worker else {
            return Some(None);
        };
        if self.retries == 0 {
            match worker.retries.try_recv() {
                Err(TryRecvError::Empty) => return Some(None),
                Err(_) => return None,
                Ok(n) => {
                    self.retries = n;
                    self.painted = false;
                    *redraw = true;
                }
            }
        }
        match worker.answer.try_recv() {
            Err(TryRecvError::Empty) => Some(None),
            Err(_) => None,
            Ok(data) => Some(Some(data)),
        }
    }

    pub(super) fn present(&mut self, surface: Surface, canvas: &mut dyn Canvas) -> Option<()> {
        let bounds = surface.bounds();
        let scale = surface.scale.value();
        let row = ROW * scale;
        let cells = (bounds.width as usize / (CELL_WIDTH * scale)).checked_sub(6)?;
        if cells < 29 {
            return None;
        }
        let host = self.host()?;
        let lines = host.len().div_ceil(cells);
        let height = (lines + 4) * row;
        let panel = Panel::within(
            surface,
            Rect {
                x: 0,
                y: 0,
                width: bounds.width,
                height: u32::try_from(height).ok()?,
            },
        )?;
        let mut note = [0; 64];
        let description = if self.worker.is_none() {
            "Enter to use your USB key"
        } else if self.retries == 0 {
            "Checking the USB key"
        } else if let Some(pin) = &self.pin {
            td_alloc::format_into(
                &mut note,
                format_args!(
                    "PIN ({} tries)  {} entered",
                    self.retries,
                    pin.bytes.first()?
                ),
            )
            .ok()?
        } else {
            "Touch your USB key"
        };
        let title = if self.request.handle.is_some() {
            "td-web   Create a passkey"
        } else {
            "td-web   Use a passkey"
        };
        let rows = [title, "HTTPS website"]
            .into_iter()
            .chain(
                host.as_bytes()
                    .chunks(cells)
                    .filter_map(|c| std::str::from_utf8(c).ok()),
            )
            .chain([description, "Esc cancels"]);
        panel.emit(
            rows.map(|label| Row {
                label,
                shortcut: "",
                enabled: true,
                checked: false,
            }),
            0,
            bounds,
            &mut |d| canvas.draw(d),
        );
        self.painted = true;
        Some(())
    }
}

impl Drop for WorkerReply {
    fn drop(&mut self) {
        self.cancel.cancel();
    }
}

fn owns_response(tree: &td_page::tree::Tree, form: NodeId) -> Option<NodeId> {
    use td_page::controls;
    let element = tree.document().node(form)?.element()?;
    if element.namespace != td_html::document::Namespace::Html
        || element.name.as_str() != "form"
        || tree.document().in_shadow_tree(form)
        || tree.attribute(form, "method")? != "post"
        || tree.attribute(form, "action")? != "/"
        || tree.attribute(form, "target").is_some()
        || tree.attribute(form, "enctype").is_some()
    {
        return None;
    }
    let mut response = None;
    for (id, barred) in controls::owned(tree, form) {
        let e = tree.document().node(id)?.element()?;
        if e.name.as_str() == "button" && e.attribute("type") == Some("button") {
            continue;
        }
        if barred
            || controls::disabled(tree, id)
            || e.name.as_str() != "input"
            || e.attribute("type") != Some("hidden")
            || e.attribute("name") != Some("passkey")
            || response.is_some()
        {
            return None;
        }
        response = Some(id);
    }
    response
}

impl App {
    /// Whether the page confines its forms to its origin, and each of its
    /// policies lets one go to its root, where a key's answer is sent.
    pub(super) fn keys_allowed(&self) -> bool {
        let root = || td_url::resolve(self.current.doc.url.as_ref()?, "/").ok();
        self.local_forms() && root().is_some_and(|to| self.form_target(to).is_some())
    }

    pub(super) fn offer_key(&mut self, request: PasskeyRequest, mut target: NodeId) -> Option<()> {
        if self.window_blurred
            || self.control.is_some()
            || self.loading.is_some()
            || !self.keys_allowed()
            || self.current.pending.is_some()
        {
            return None;
        }
        let page = self.current.doc.page()?;
        let tree = &page.tree;
        let doc = tree.document();
        while !doc
            .node(target)?
            .element()
            .is_some_and(|e| e.name.as_str() == "button")
        {
            target = doc.node(target)?.parent()?;
        }
        if tree.attribute(target, "type") != Some("button") || doc.in_shadow_tree(target) {
            return None;
        }
        let form = td_page::controls::form_owner(tree, target)?;
        owns_response(tree, form)?;
        let mut challenge = [0; 44];
        td_encoding::base64_into(&request.challenge, &mut challenge)?;
        if tree.attribute(form, "data-challenge")?.as_bytes() != challenge {
            return None;
        }
        let mut user = [0; 44];
        let handle = tree.attribute(form, "data-handle").unwrap_or("");
        if let Some(id) = request.handle {
            td_encoding::base64_into(&id, &mut user)?;
            if handle.as_bytes() != user {
                return None;
            }
        } else if !handle.is_empty() {
            return None;
        }
        self.passkey = Some(Prompt::new(self.current.doc.url.as_ref()?, form, request)?);
        self.discard_page_keys();
        self.gesture.cancel();
        self.redraw = true;
        Some(())
    }

    pub(super) fn key_input(&mut self, input: Input<'_>) {
        if self.driven {
            return;
        }
        match input {
            Input::Focus(false) => self.window_blurred = true,
            // The prompt goes first: it would cover what the asking says.
            Input::Close => {
                self.finish_key_prompt(None);
                return self.ask_quit();
            }
            Input::Key {
                chord,
                repeat: false,
            } => {
                self.redraw = true;
                if self
                    .passkey
                    .as_mut()
                    .and_then(|p| p.input(chord, &self.window_budget, &self.workers))
                    .is_some()
                {
                    return;
                }
            }
            _ => return,
        }
        self.finish_key_prompt(None);
    }

    pub(super) fn key_poll(&mut self) {
        if let Some(prompt) = &mut self.passkey {
            match prompt.poll(&mut self.redraw) {
                Some(None) => {}
                Some(Some(data)) => {
                    let answer = prompt.answer(data, &self.window_budget);
                    self.finish_key_prompt(answer);
                }
                None => self.finish_key_prompt(None),
            }
        }
    }

    pub(super) fn key_post(&mut self, form: NodeId, answer: &Answer) -> Option<()> {
        if self.window_blurred
            || self.loading.is_some()
            || self.current.pending.is_some()
            || !self.keys_allowed()
            || form != answer.form
        {
            return None;
        }
        let tree = &self.current.doc.page()?.tree;
        owns_response(tree, form)?;
        let url = self.current.doc.url.as_ref()?;
        let crate::submit::Submission::Post(target, body, entries) = crate::submit::submission(
            tree,
            form,
            None,
            &self.current.forms.displayed(tree),
            (url, self.base().as_deref()?),
            (self.renderer.budget(), &()),
        )
        .ok()?
        else {
            return None;
        };
        let Reference::Fetch {
            url: to,
            fragment: None,
        } = &*target
        else {
            return None;
        };
        if !url.https
            || to.origin() != url.origin()
            || to.path_and_query() != "/"
            || entries.password
            || body.holds_files()
            || body.bytes().len() > 1024
        {
            return None;
        }
        answer.matches(body.bytes())?;
        self.do_pending(Pending::Post(target, body, Context::SameSite));
        if let Some(post) = self.loading.as_mut()?.posted.as_mut() {
            post.once = true;
        }
        Some(())
    }
}
