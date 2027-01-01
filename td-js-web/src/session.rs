//! The content thread's script queue. Capture source before the
//! first task so DOM changes cannot add code to this queue.
use super::{
    dom,
    script::{
        classify, trim, InlineHash, Kind, LeftOut, Policy, Resources, Script, ScriptAccess,
        ScriptRules, Step,
    },
    workers, Control, KeyEvent, Page, PageHost, Task, WorkerScript,
};
use td_alloc::{Budget, BudgetShared, BudgetString, BudgetVec};
use td_html::{
    document::{parse_with_options, Document, Element, Namespace, NodeId, ParseOptions},
    html5::{ParseError, ParseLimits},
};
use td_js::{Begun, EngineOptions, Fault, Outcome, Termination};

mod import_map;
pub(crate) mod modules;
use modules::Graph;
pub use modules::ImportRequest;

type Digest = fn(&[u8], &mut InlineHash) -> bool;

#[derive(Clone, Copy)]
enum Admission<'a> {
    Inline,
    Static,
    Async,
    Enforced(Option<&'a Policy>, Digest, bool),
}

enum Source {
    Ready(BudgetString, Option<usize>, NodeId),
    Module(NodeId, usize),
    RemoteModule(NodeId, Option<ScriptAccess>),
    Missing(NodeId, Option<ScriptAccess>),
}

/// Where a page's script references lead, to say whose they are.
struct Origins<'a> {
    rules: Option<&'a Resources>,
    page: Option<td_url::Url>,
    /// The base element's, else `page`.
    base: Option<BudgetShared<td_url::Url>>,
}

impl Origins<'_> {
    fn source(
        &self,
        budget: &Budget,
        src: Option<&str>,
    ) -> Result<Option<(td_url::Url, td_alloc::Charge)>, td_alloc::BudgetError> {
        let (Some(base), Some(src)) = (self.base.as_deref().or(self.page.as_ref()), src) else {
            return Ok(None);
        };
        crate::script::resolve(
            budget,
            base,
            src,
            self.rules.is_some_and(Resources::upgrades),
        )
    }

    fn away(&self, source: Option<&td_url::Url>) -> Option<LeftOut> {
        LeftOut::away(source?, self.page.as_ref()?)
    }
}

/// `url` as the page's rules have it asked.
pub(super) fn asked(rules: Option<&Resources>, url: td_url::Url) -> td_url::Url {
    match rules {
        Some(rules) => rules.upgraded(url),
        None => url,
    }
}

/// Why the element's `src` is not to be asked for. `away` is what is told
/// of another origin's; the host checks digests under `rules` alone.
fn refused(
    budget: &Budget,
    e: &Element,
    (script, src): (&Script<'_>, &str),
    policies: &[Option<&Policy>],
    away: Option<LeftOut>,
    rules: Option<&Resources>,
) -> Result<Option<LeftOut>, Termination> {
    let mut policies = policies.iter().flatten();
    let nonce = e.script_nonce();
    let site = |why| Some(away.unwrap_or(why));
    if e.attribute("charset").is_some() {
        return Ok(site(LeftOut::Form));
    }
    if e.attribute("integrity").is_none() || rules.is_some() && away.is_none() {
        return Ok(if policies.all(|p| p.external(nonce)) {
            None
        } else {
            site(LeftOut::Policy)
        });
    }
    let anonymous = e
        .attribute("crossorigin")
        .is_some_and(|s| s.is_empty() || s.eq_ignore_ascii_case("anonymous"));
    let at = crate::address::canonical(budget, src)?.map(|at| asked(rules, at));
    Ok(match at {
        Some(at)
            if at.https
                && rules.is_some()
                && !script.asynchronous
                && script.kind == Kind::Classic
                && anonymous =>
        {
            (!policies.all(|p| p.pinned(nonce, at.origin()))).then_some(LeftOut::Policy)
        }
        _ => site(LeftOut::Form),
    })
}

/// A parsed tree and its fixed list of scripts. No code has run.
pub struct Prepared {
    site: Option<crate::isolate::Link>,
    doc: Document,
    limits: ParseLimits,
    sources: BudgetVec<Source>,
    gathered: Option<Result<(), Termination>>,
    graph: Option<Graph>,
    address: Option<BudgetString>,
    base: Option<BudgetShared<td_url::Url>>,
    local_forms: bool,
    cursor: usize,
    requested: Option<usize>,
    external: bool,
    document_cookie: bool,
    strings: bool,
    connect: bool,
    rules: Option<BudgetShared<Resources>>,
    /// What loads without running may be asked of any site.
    passive: bool,
    inline_imports: bool,
    workers: Option<workers::Pool>,
    has_policy: bool,
    sockets: Option<super::socket::Queue>,
}

impl Prepared {
    /// Route every script and dedicated worker to the same document
    /// for its entire lifetime. Failure never retries in this process.
    pub fn isolate(&mut self, link: crate::isolate::Link) {
        self.site = Some(link);
    }

    /// Allow the WebSocket outbox alongside an explicit Fetch grant.
    /// The host must enforce network and page policy independently.
    pub fn enable_sockets(&mut self) -> Result<bool, Termination> {
        let Some(address) = self.address.as_deref() else {
            return Ok(false);
        };
        if self.has_policy || !self.connect || self.sockets.is_some() {
            return Ok(false);
        }
        self.sockets = super::socket::Queue::new(self.doc.budget(), address)?;
        Ok(self.sockets.is_some())
    }
    /// Opt into host admission of individual worker requests. Requires
    /// an active module loader and shares its optional host allowance.
    pub fn enable_worker_requests(&mut self) -> Result<bool, Termination> {
        let Some(address) = self.address.as_deref() else {
            return Ok(false);
        };
        if self.has_policy
            || self.workers.is_some()
            || !self.graph.as_ref().is_some_and(Graph::dynamic)
        {
            return Ok(false);
        }
        self.workers = workers::Pool::loader(self.doc.budget(), address)?;
        Ok(self.workers.is_some())
    }

    /// Grant a fixed catalog of host-admitted classic worker scripts.
    /// Requires a matching HTTPS document and no CSP. No network
    /// request is made. A refusal leaves any prior grant intact.
    pub fn enable_workers(&mut self, scripts: &[WorkerScript<'_>]) -> Result<bool, Termination> {
        let Some(address) = self.address.as_deref() else {
            return Ok(false);
        };
        if self.has_policy || self.workers.is_some() {
            return Ok(false);
        }
        self.workers = workers::Pool::grant(self.doc.budget(), address, scripts)?;
        Ok(self.workers.is_some())
    }

    /// What the policy-aware host may load beside scripts, on any HTTPS
    /// origin. None without external admission. The host must ask it
    /// about every hop, and hold each hop to HTTPS and public reach.
    pub fn resources(&self) -> Option<&BudgetShared<Resources>> {
        self.rules.as_ref().filter(|_| self.passive)
    }

    /// What the page's policies say of its base, its forms and the
    /// `https` form of what it asks. None without policy admission. The
    /// host must judge each form's target and every redirect of it.
    pub fn rules(&self) -> Option<&BudgetShared<Resources>> {
        self.rules.as_ref()
    }

    /// Whether inline style elements may initiate such requests too.
    pub fn inline_style_imports(&self) -> bool {
        self.passive && self.inline_imports
    }

    pub fn budget(&self) -> &Budget {
        self.doc.budget()
    }

    /// First HTML title for a noninteractive preview.
    pub fn preview_title(&self) -> Option<&str> {
        let (id, _) = dom::walk(&self.doc, self.doc.root(), |e| {
            e.namespace == Namespace::Html && e.name.as_str() != "template"
        })
        .find(|(_, n)| {
            n.element()
                .is_some_and(|e| e.namespace == Namespace::Html && e.name.as_str() == "title")
        })?;
        self.doc.children(id).find_map(|(_, n)| n.text())
    }

    /// Plain text from the parsed page for the first display while the host
    /// fetches scripts. Never expose attributes or controls in this view.
    pub fn preview_text(&self, out: &mut BudgetString, limit: usize) -> Result<(), Termination> {
        let descend = |e: &Element| {
            e.namespace == Namespace::Html
                && !matches!(
                    e.name.as_str(),
                    "head"
                        | "script"
                        | "style"
                        | "template"
                        | "title"
                        | "noscript"
                        | "iframe"
                        | "object"
                        | "input"
                        | "button"
                        | "select"
                        | "textarea"
                        | "option"
                        | "datalist"
                )
                && e.attribute("hidden").is_none()
                && e.attribute("inert").is_none()
                && e.attribute("contenteditable").is_none()
                && !e
                    .attribute("aria-hidden")
                    .is_some_and(|v| v.eq_ignore_ascii_case("true"))
        };
        out.clear();
        for (_, node) in dom::walk(&self.doc, self.doc.root(), descend) {
            let Some(text) = node.text().map(str::trim).filter(|t| !t.is_empty()) else {
                continue;
            };
            if out.len() >= limit {
                break;
            }
            if !out.is_empty() {
                out.try_push('\n')?;
            }
            let end = text.floor_char_boundary(limit - out.len());
            out.try_push_str(text.get(..end).ok_or(Fault::Corrupt)?)?;
            if end < text.len() {
                break;
            }
        }
        Ok(())
    }

    /// Grant document.cookie through the host's private "cookie"
    /// binding on this page and every later event or completion task.
    pub fn enable_document_cookie(&mut self) {
        self.document_cookie = true;
    }

    /// Whether some policy keeps every form at the page's own origin.
    /// `rules` judges its targets.
    pub fn local_forms(&self) -> bool {
        self.local_forms
    }

    /// The base of the original document, judged; none where its address
    /// is that.
    pub fn base(&self) -> Option<&BudgetShared<td_url::Url>> {
        self.base.as_ref()
    }

    /// Borrow one untrusted reference. An unanswered request reports an
    /// error when its turn to run comes.
    pub fn next_source(&mut self) -> Option<(NodeId, &str)> {
        self.next_classic(false).map(|(id, src, _)| (id, src))
    }

    /// Also offer classics with untrusted integrity metadata. Verify it
    /// over the original bytes. Outside the site trial, a foreign
    /// absolute HTTPS URL needs anonymous CORS and no redirects.
    /// In the trial use the access from pending_classics on each hop.
    pub fn next_with_integrity(&mut self) -> Option<(NodeId, &str, Option<&str>)> {
        self.next_classic(true)
    }

    /// Original script policies kept for per-hop checks in the site trial.
    pub fn script_rules(&self) -> Option<&BudgetShared<ScriptRules>> {
        self.graph.as_ref()?.script_rules.as_ref()
    }

    /// Preview the remaining requests in next_with_integrity order. This
    /// neither advances the queue nor authorizes supplying another node.
    pub fn pending_classics(
        &self,
    ) -> impl Iterator<Item = (NodeId, &str, Option<&str>, Option<ScriptAccess>)> {
        self.sources.iter().skip(self.cursor).filter_map(|source| {
            let Source::Missing(node, access) = source else {
                return None;
            };
            let (id, src, pin) = Self::reference(&self.doc, *node)?;
            Some((id, src, pin, *access))
        })
    }

    fn reference(doc: &Document, node: NodeId) -> Option<(NodeId, &str, Option<&str>)> {
        let e = doc.node(node)?.element()?;
        Some((node, classify(e)?.src?, e.attribute("integrity")))
    }

    fn next_classic(&mut self, pinned: bool) -> Option<(NodeId, &str, Option<&str>)> {
        self.requested = None;
        while let Some(source) = self.sources.get(self.cursor) {
            self.cursor += 1;
            if let Source::Missing(node, _) = source {
                let (_, src, integrity) = Self::reference(&self.doc, *node)?;
                if !pinned && integrity.is_some() {
                    continue;
                }
                self.requested = self.cursor.checked_sub(1);
                return Some((*node, src, integrity));
            }
        }
        None
    }

    pub fn has_external(&self) -> bool {
        self.external
    }

    /// Supply the last requested source once. The caller must first
    /// check every request and response, its policy, size and decoding.
    pub fn supply(&mut self, node: NodeId, body: &str) -> bool {
        self.supply_classic(node, body, None)
    }

    /// Also supply the admitted final URL as the base for import().
    /// Requires an external module graph and a nonempty URL of at most
    /// the browser address limit.
    pub fn supply_at(&mut self, node: NodeId, body: &str, url: &str) -> bool {
        self.supply_classic(node, body, Some(url))
    }

    fn supply_classic(&mut self, node: NodeId, body: &str, url: Option<&str>) -> bool {
        let Some(slot) = self.requested.and_then(|i| self.sources.get_mut(i)) else {
            return false;
        };
        if !matches!(slot, Source::Missing(id, _) if *id == node) {
            return false;
        }
        let Ok(body) = BudgetString::copy(self.doc.budget(), body) else {
            return false;
        };
        let referrer = match (self.graph.as_mut(), url) {
            (Some(graph), Some(url)) if graph.external => {
                let Some(id) = graph.classic(url) else {
                    return false;
                };
                Some(id)
            }
            (_, Some(_)) => return false,
            _ => None,
        };
        self.requested = None;
        *slot = Source::Ready(body, referrer, node);
        true
    }

    /// Grant Fetch on a prepared document without also granting storage.
    /// The host must enforce network policy separately on every hop.
    pub fn start_with_fetch(
        self,
        options: EngineOptions,
        host: &mut dyn PageHost,
        queue: &Budget,
    ) -> Result<Session, Termination> {
        Session::start(self, options, host, false, Some(queue))
    }

    /// Execute the prepared script list without fetch or storage grants.
    pub fn start(
        self,
        options: EngineOptions,
        host: &mut dyn PageHost,
    ) -> Result<Session, Termination> {
        Session::start(self, options, host, false, None)
    }
}

pub struct Session {
    page: Page,
    graph: Option<Graph>,
    importing: Option<td_alloc::BudgetShared<()>>,
    exceptions: u32,
}

const SLICE: u64 = 50_000;

impl Session {
    /// The visible entry of this live document, if enabled.
    pub fn history(&self) -> Option<crate::HistoryState<'_>> {
        if self.page.stopped.is_some() || self.page.engine.suspended() {
            return None;
        }
        self.page.dom.history.as_ref()?.state()
    }

    pub(crate) fn take_navigation(&mut self) -> Option<crate::Navigation> {
        self.history()?;
        self.page.dom.history.as_mut()?.take_navigation()
    }

    /// Traverse only entries owned by this session.
    pub fn traverse(&mut self, host: &mut dyn PageHost, delta: i32) -> Result<bool, Termination> {
        self.move_history(host, "traverse", |history, _| history.traverse(delta))
    }
    /// Follow a same-document fragment, excluding the leading '#'.
    pub fn fragment(
        &mut self,
        host: &mut dyn PageHost,
        fragment: &str,
    ) -> Result<bool, Termination> {
        self.move_history(host, "fragment", |history, host| {
            history.fragment(host, fragment)
        })
    }

    fn move_history(
        &mut self,
        host: &mut dyn PageHost,
        event: &'static str,
        apply: impl FnOnce(
            &mut crate::history::History,
            &mut dyn PageHost,
        ) -> Result<Option<BudgetString>, Termination>,
    ) -> Result<bool, Termination> {
        if let Some(stop) = self.page.stopped {
            return Err(stop);
        }
        dom::check(host).map_err(|e| self.stop(e))?;
        let Some(history) = self.page.dom.history.as_mut() else {
            return Ok(false);
        };
        let previous = apply(history, host);
        let Some(previous) = previous.map_err(|e| self.stop(e))? else {
            return Ok(false);
        };
        let out = self
            .page
            .step(host, Task::History(event, &previous), SLICE)?;
        self.dispatched(host, out)?;
        Ok(true)
    }

    /// The browser admits only eligible HTML replies without header CSP.
    /// None asks the caller to use the ordinary script-off parse.
    pub fn load(
        markup: &str,
        script: &Budget,
        options: EngineOptions,
        host: &mut dyn PageHost,
    ) -> Result<Option<Self>, Termination> {
        Self::prepare(markup, script, host)?
            .map(|page| Self::start(page, options, host, false, None))
            .transpose()
    }

    /// Explicitly grant a queue. Only a host enforcing the Fetch policy
    /// in td-js/DESIGN.md may translate its requests to network traffic.
    pub fn load_with_fetch(
        markup: &str,
        script: &Budget,
        options: EngineOptions,
        host: &mut dyn PageHost,
        queue: &Budget,
    ) -> Result<Option<Self>, Termination> {
        Self::prepare(markup, script, host)?
            .map(|page| Self::start(page, options, host, false, Some(queue)))
            .transpose()
    }

    /// Take the click's intent. The host must still admit the prompt.
    pub fn take_passkey(&mut self) -> Option<crate::PasskeyRequest> {
        self.page
            .dom
            .passkey
            .take()
            .filter(|_| self.page.stopped.is_none())
    }

    /// Settle the outstanding prompt in this same realm. Only a successful
    /// reply's checkpoint may offer a direct submission to the host.
    pub fn finish_passkey(
        &mut self,
        host: &mut dyn PageHost,
        reply: Option<crate::PasskeyResponse<'_>>,
    ) -> Result<Option<NodeId>, Termination> {
        use td_js::Argument::{Bytes, Text};
        let answer;
        let args: &[td_js::Argument<'_>] = if let Some(r) = reply {
            answer = [
                Text("passkey"),
                Bytes(r.client),
                Bytes(r.authenticator),
                Bytes(r.raw_id),
                Bytes(r.user),
                Bytes(r.signature),
            ];
            &answer
        } else {
            &[Text("passkey")]
        };
        self.page.dom.passkey = None;
        self.page.dom.direct = None;
        self.page.dom.completing = reply.is_some();
        let result = self
            .page
            .step(host, Task::Reply(args), SLICE)
            .and_then(|out| self.finish(host, out));
        self.page.dom.completing = false;
        if result? != Outcome::Normal {
            return Err(self.stop(Fault::Corrupt.into()));
        }
        Ok(self.page.dom.direct.take())
    }

    /// A request must pass host policy before opening a transport.
    pub fn take_socket(&mut self) -> Option<super::SocketRequest> {
        self.page.dom.sockets.as_mut()?.take()
    }

    /// An untrusted intent. The host must check the current gesture,
    /// form, submitter, all controls and destination before use.
    pub fn take_submission(&mut self) -> Option<crate::FormRequest> {
        self.page.dom.submission.take()
    }
    /// Accept one queued message or closing request for transmission.
    pub fn take_socket_write(
        &mut self,
        ticket: &super::SocketTicket,
    ) -> Option<super::SocketWrite> {
        self.page.dom.sockets.as_mut()?.write(ticket)
    }
    /// Deliver one complete transport event as a new page task.
    pub fn deliver_socket(
        &mut self,
        host: &mut dyn PageHost,
        ticket: &super::SocketTicket,
        event: super::SocketEvent<'_>,
    ) -> Result<bool, Termination> {
        if let Some(t) = self.page.stopped {
            return Err(t);
        }
        let Some(args) = self
            .page
            .dom
            .sockets
            .as_mut()
            .and_then(|q| q.event(ticket, event))
        else {
            return Ok(false);
        };
        let out = self.page.step(host, Task::Reply(&args), SLICE)?;
        self.dispatched(host, out)?;
        Ok(true)
    }

    /// Take one untrusted request. Resolve the reference against this
    /// page's URL, then apply policy to each hop before sending anything.
    pub fn take_fetch(&mut self) -> Option<super::FetchRequest> {
        self.page.dom.fetch.as_mut()?.take()
    }

    /// Run one completion task. An unknown, aborted or already answered
    /// ticket is ignored. The caller supplies only policy-filtered replies.
    pub fn deliver_reply(
        &mut self,
        host: &mut dyn PageHost,
        ticket: &super::FetchTicket,
        reply: super::FetchReply<'_>,
    ) -> Result<bool, Termination> {
        if let Some(t) = self.page.stopped {
            return Err(t);
        }
        let Some(args) = self
            .page
            .dom
            .fetch
            .as_mut()
            .and_then(|q| q.answer(ticket, reply))
        else {
            return Ok(false);
        };
        let out = self.page.step(host, Task::Reply(&args), SLICE)?;
        self.dispatched(host, out)?;
        Ok(true)
    }

    pub(super) fn prepare(
        markup: &str,
        script: &Budget,
        host: &mut dyn PageHost,
    ) -> Result<Option<Prepared>, Termination> {
        Self::prepare_classics(markup, script, host, false)
    }

    /// Collect parser-inserted scripts. The caller may opt into supplying
    /// synchronous external classic sources after the document policy check.
    pub fn prepare_classics(
        markup: &str,
        script: &Budget,
        host: &mut dyn PageHost,
        external: bool,
    ) -> Result<Option<Prepared>, Termination> {
        Self::collect(markup, script, host, external, None, Admission::Inline)
    }

    /// Include inline non-async modules. Only classics may be external.
    /// As with prepare_module_graph, scripts can read the supplied
    /// canonical final fetch address.
    pub fn prepare_scripts(
        markup: &str,
        script: &Budget,
        host: &mut dyn PageHost,
        external: bool,
        document_url: &str,
    ) -> Result<Option<Prepared>, Termination> {
        Self::collect(
            markup,
            script,
            host,
            external,
            Some(document_url),
            Admission::Inline,
        )
    }

    /// Include non-async modules. With external admission the host can
    /// provide the graph through Prepared::gather_modules. Supply the
    /// canonical final fetch URL, including the query and no fragment.
    /// The document and its scripts can read this address.
    pub fn prepare_module_graph(
        markup: &str,
        script: &Budget,
        host: &mut dyn PageHost,
        external: bool,
        document_url: &str,
    ) -> Result<Option<Prepared>, Termination> {
        Self::collect(
            markup,
            script,
            host,
            external,
            Some(document_url),
            Admission::Static,
        )
    }

    /// Include async entries in the later import queue. The host must
    /// enable and service that queue for externally admitted pages.
    pub fn prepare_async_scripts(
        markup: &str,
        script: &Budget,
        host: &mut dyn PageHost,
        external: bool,
        document_url: &str,
    ) -> Result<Option<Prepared>, Termination> {
        Self::collect(
            markup,
            script,
            host,
            external,
            Some(document_url),
            Admission::Async,
        )
    }

    /// Apply the enforcing response fields and all document policies
    /// before exposing a source. Apart from pinned classics requested via
    /// next_with_integrity, confine external hops to the document's HTTPS
    /// origin. Write padded base64 digests of the given UTF-8 bytes.
    pub fn prepare_with_policy(
        markup: &str,
        script: &Budget,
        host: &mut dyn PageHost,
        external: bool,
        document_url: &str,
        policy: Option<&Policy>,
        hash: Digest,
    ) -> Result<Option<Prepared>, Termination> {
        Self::collect(
            markup,
            script,
            host,
            external,
            Some(document_url),
            Admission::Enforced(policy, hash, false),
        )
    }

    /// As prepare_with_policy, for a site where the person opted in
    /// to cross-origin scripts. Use the per-element access with
    /// script_rules on every hop. No other entry point widens access.
    pub fn prepare_cross_site(
        markup: &str,
        script: &Budget,
        host: &mut dyn PageHost,
        external: bool,
        document_url: &str,
        policy: Option<&Policy>,
        hash: Digest,
    ) -> Result<Option<Prepared>, Termination> {
        Self::collect(
            markup,
            script,
            host,
            external,
            Some(document_url),
            Admission::Enforced(policy, hash, true),
        )
    }

    fn collect(
        markup: &str,
        script: &Budget,
        host: &mut dyn PageHost,
        external: bool,
        url: Option<&str>,
        admission: Admission<'_>,
    ) -> Result<Option<Prepared>, Termination> {
        dom::check(host)?;
        let page = match url {
            Some(text) => match crate::address::canonical(script, text)? {
                Some(page) => Some(page),
                None => return Ok(None),
            },
            None => None,
        };
        let external_modules = external && !matches!(admission, Admission::Inline);
        let asynchronous =
            external && matches!(admission, Admission::Async | Admission::Enforced(..));
        let mut graph = None;
        let limits = ParseLimits::default();
        let (parsed, _) =
            parse_with_options(markup, limits, script, ParseOptions { scripting: true });
        let mut doc = match parsed {
            Ok(d) => d,
            Err(ParseError::Bytes | ParseError::Allocation) => {
                return Err(Termination::OutOfMemory)
            }
            Err(_) => return Ok(None),
        };
        let elements = crate::script::elements(&doc);
        host.scripts(Step::Found(elements));
        // A page whose policy does not read runs nothing.
        let unread = |host: &mut dyn PageHost| {
            if elements > 0 {
                host.left_out(LeftOut::Rules, None);
            }
            Ok(None)
        };
        let (header, digest) = match admission {
            Admission::Enforced(policy, digest, _) => (policy, Some(digest)),
            _ => (None, None),
        };
        if header.is_some_and(|p| !p.valid()) {
            return unread(host);
        }
        let mut meta = Policy::new(script)?;
        let mut has_base = false;
        let mut has_policy = header.is_some();
        for (_, node) in dom::descendants(&doc, doc.root()) {
            dom::check(host)?;
            let Some(e) = node.element().filter(|e| e.namespace == Namespace::Html) else {
                continue;
            };
            if e.name.as_str() == "meta"
                && e.attribute("http-equiv")
                    .is_some_and(|s| trim(s).eq_ignore_ascii_case("content-security-policy"))
            {
                has_policy = true;
                if digest.is_none() || !meta.meta(e.attribute("content").unwrap_or_default()) {
                    return unread(host);
                }
            }
            has_base |= e.name.as_str() == "base";
        }
        let policies = [header, Some(&meta)];
        let local_forms = policies.iter().flatten().any(|p| p.local_forms());
        let rules = page
            .as_ref()
            .filter(|_| digest.is_some())
            .map(|page| {
                let policies = policies.iter().flatten().copied();
                let rules = Resources::of(script, page, policies)?;
                Ok::<_, Termination>(BudgetShared::new(script, rules)?)
            })
            .transpose()?;
        let href = if has_base {
            dom::page_base(&doc, host)?
        } else {
            None
        };
        let base = match (page.as_ref(), href) {
            (Some(page), Some((_, href))) => match rules.as_deref() {
                Some(rules) => rules.base(page, href)?,
                None => crate::address::optional(crate::address::base(script, page, href))?,
            },
            _ => None,
        }
        .map(|base| {
            let bytes = base.retained_bytes();
            BudgetShared::with_retained_bytes(script, base, bytes)
        })
        .transpose()?;
        let script_rules = page
            .as_ref()
            .filter(|page| {
                page.https && external && matches!(admission, Admission::Enforced(_, _, true))
            })
            .map(|page| {
                let checks = ScriptRules::new(script, page, &policies)?;
                Ok::<_, Termination>(BudgetShared::new(script, checks)?)
            })
            .transpose()?;
        let hashes = policies
            .iter()
            .flatten()
            .fold(0, |mask, p| mask | p.hashes());
        let origins = Origins {
            rules: rules.as_deref(),
            base: base.as_ref().map(BudgetShared::try_clone).transpose()?,
            page,
        };
        let mut sources = BudgetVec::new(script)?;
        let mut has_external = false;
        let mut import_map = None;
        let mut may_map = external_modules;
        for (id, node) in dom::descendants(&doc, doc.root()) {
            dom::check(host)?;
            let Some(e) = node.element() else { continue };
            if may_map
                && e.namespace == Namespace::Html
                && e.name.as_str() == "script"
                && e.attribute("type")
                    .is_some_and(|t| t.eq_ignore_ascii_case("importmap"))
                && e.attribute("src").is_none()
            {
                may_map = false;
                if e.attribute("integrity").is_none() {
                    if let Some(base) = origins.base.as_deref().or(origins.page.as_ref()) {
                        import_map =
                            import_map::ImportMap::read(script, &doc, id, base, |bytes| {
                                let hash = InlineHash::compute(hashes, bytes, digest);
                                policies
                                    .iter()
                                    .flatten()
                                    .all(|p| p.inline(e.script_nonce(), &hash))
                            })?;
                    }
                }
                continue;
            }
            let Some(candidate) = classify(e) else {
                continue;
            };
            if candidate.kind == Kind::Module {
                may_map = false;
            }
            if crate::script::vacant(&doc, id, &candidate) {
                continue;
            }
            let resolved = origins.source(script, candidate.src)?;
            let source = resolved.as_ref().map(|(url, _)| url);
            let away = origins.away(source);
            let access = script_rules
                .as_ref()
                .filter(|_| candidate.src.is_some())
                .map(|_| ScriptAccess::for_element(&policies, e, candidate.mode));
            let why = if candidate.src.is_some() && !external {
                Some(away.unwrap_or(LeftOut::Insecure))
            } else if source.is_none() && e.attribute("integrity").is_some() {
                Some(LeftOut::Form)
            } else if candidate.asynchronous && !asynchronous
                || candidate.kind == Kind::Module
                    && (url.is_none() || !external_modules && candidate.src.is_some())
            {
                Some(away.unwrap_or(LeftOut::Form))
            } else if let (Some(checks), Some(access), Some(at)) = (&script_rules, access, source) {
                if e.attribute("charset").is_some() {
                    Some(LeftOut::Form)
                } else {
                    checks
                        .check(access, at, false, &mut Default::default())
                        .err()
                }
            } else {
                candidate
                    .src
                    .map(|src| {
                        refused(
                            script,
                            e,
                            (&candidate, src),
                            &policies,
                            away,
                            rules.as_deref(),
                        )
                    })
                    .transpose()?
                    .flatten()
            };
            if let Some(why) = why {
                host.left_out(why, source);
                continue;
            }
            let nonce = e.script_nonce();
            if (candidate.kind == Kind::Module || candidate.asynchronous) && graph.is_none() {
                graph = Some(Graph::new(
                    script,
                    url.ok_or(Fault::Corrupt)?,
                    [host.random_u64(), host.random_u64()],
                    external_modules,
                )?);
            }
            if let Some(src) = candidate.src {
                if candidate.asynchronous {
                    graph.as_mut().ok_or(Fault::Corrupt)?.enqueue(
                        id,
                        candidate.kind,
                        access,
                        false,
                        BudgetString::copy(script, src)?,
                        e.attribute("integrity")
                            .map(|s| BudgetString::copy(script, s))
                            .transpose()?,
                    )?;
                    continue;
                }
                sources.try_push(match candidate.kind {
                    Kind::Classic => Source::Missing(id, access),
                    Kind::Module => Source::RemoteModule(id, access),
                })?;
                has_external = true;
                continue;
            }
            let mut body = BudgetString::new(script)?;
            for (_, child) in doc.children(id) {
                if let Some(text) = child.text() {
                    body.try_push_str(text)?;
                }
            }
            if !body.is_empty() {
                let hash = InlineHash::compute(hashes, body.as_bytes(), digest);
                if !policies.iter().flatten().all(|p| p.inline(nonce, &hash)) {
                    host.left_out(LeftOut::Policy, None);
                    continue;
                }
                if candidate.asynchronous {
                    graph.as_mut().ok_or(Fault::Corrupt)?.enqueue(
                        id,
                        Kind::Module,
                        None,
                        true,
                        body,
                        None,
                    )?;
                } else if candidate.kind == Kind::Module {
                    has_external |=
                        external_modules && (body.contains("import") || body.contains("export"));
                    let graph = graph.as_mut().ok_or(Fault::Corrupt)?;
                    sources.try_push(Source::Module(id, graph.inline(body)?))?;
                } else {
                    sources.try_push(Source::Ready(body, None, id))?;
                }
            }
        }
        if sources.is_empty() && !graph.as_ref().is_some_and(Graph::waiting) {
            return Ok(None);
        }
        if graph.is_none() && external_modules {
            if let Some(url) = url {
                graph = Some(Graph::new(
                    script,
                    url,
                    [host.random_u64(), host.random_u64()],
                    true,
                )?);
            }
        }
        if let Some(graph) = &mut graph {
            graph.import_map = import_map;
            graph.script_rules = script_rules;
            graph.dependencies =
                graph.script_rules.is_some() || policies.iter().flatten().all(|p| p.external(None));
            graph.upgrades = rules.as_ref().is_some_and(|r| r.upgrades());
        }
        if digest.is_some() {
            doc.hide_nonces()?;
        }
        Ok(Some(Prepared {
            gathered: None,
            sockets: None,
            workers: None,
            has_policy,
            strings: policies.iter().flatten().all(|p| p.strings()),
            connect: policies.iter().flatten().all(|p| p.connect()),
            passive: rules.is_some() && external,
            rules,
            inline_imports: policies.iter().flatten().all(|p| p.inline_imports()),
            doc,
            limits,
            sources,
            graph,
            address: url.map(|s| BudgetString::copy(script, s)).transpose()?,
            base,
            local_forms,
            cursor: 0,
            requested: None,
            external: has_external,
            site: None,
            document_cookie: false,
        }))
    }

    pub(super) fn start(
        mut page: Prepared,
        options: EngineOptions,
        host: &mut dyn PageHost,
        storage: bool,
        fetch: Option<&Budget>,
    ) -> Result<Self, Termination> {
        page.gathered.unwrap_or(Ok(()))?;
        let mut graph = page.graph.take();
        if let Some(loader) = &mut graph {
            loader.set_base(page.base.take());
        }
        let Prepared {
            site,
            doc,
            limits,
            sources,
            sockets,
            mut workers,
            address,
            document_cookie,
            strings,
            connect,
            ..
        } = page;
        if let Some(pool) = &mut workers {
            pool.configure(options, site);
        }
        let fetch = fetch.filter(|_| connect);
        let upgrades = page.rules.as_ref().is_some_and(|r| r.upgrades());
        let mut session = Session {
            page: Page::new_inner(
                doc,
                limits,
                options,
                host,
                super::Grants {
                    strings,
                    site,
                    storage,
                    sockets,
                    workers,
                    fetch,
                    document_cookie,
                    address,
                    rules: page.rules,
                },
            )?,
            graph: None,
            importing: None,
            exceptions: 0,
        };
        if let Some(queue) = &mut session.page.dom.fetch {
            queue.same_origin_only = page.has_policy;
            queue.upgrades = upgrades;
        }
        session.page.dom.dynamic_import = graph.as_ref().is_some_and(Graph::dynamic);
        if let Some(loader) = graph.as_ref().filter(|g| g.active()) {
            loader.retain_targets(&mut session.page.dom.pending_scripts)?;
            if let Some(rules) = loader.script_rules.as_ref().filter(|_| loader.dynamic()) {
                session.page.dom.added_scripts = Some(modules::AddedScripts::new(
                    session.page.dom.tree.budget(),
                    rules.try_clone()?,
                )?);
            }
        }
        // Root the original targets even if earlier code detaches them.
        for source in sources.iter().rev() {
            if let Source::Ready(_, _, node) = source {
                session.page.dom.pending_scripts.try_push(*node)?;
            }
        }
        // Pending resource errors still target the original script
        // elements, including any detached by an earlier script.
        let last_error = sources
            .iter()
            .rposition(|s| matches!(s, Source::Missing(..) | Source::RemoteModule(..)));
        for (i, src) in sources.into_iter().enumerate() {
            session.page.defer_collection = last_error.is_some_and(|last| i < last);
            match src {
                Source::Ready(body, referrer, node) => {
                    session.page.dom.start_classic(host, node)?;
                    let out =
                        session
                            .page
                            .step(host, Task::Script(body.as_bytes(), referrer), SLICE)?;
                    drop(body);
                    session.element(host, out)?;
                    session.page.dom.current_script = None;
                    if session.page.dom.pending_scripts.pop() != Some(node) {
                        return Err(Fault::Corrupt.into());
                    }
                }
                Source::Module(_, id) => {
                    let loader = graph.as_ref().ok_or(Fault::Corrupt)?;
                    let out =
                        session
                            .page
                            .step(host, Task::Graph(loader, Some(id), false), SLICE)?;
                    session.element(host, out)?;
                }
                Source::Missing(node, _) | Source::RemoteModule(node, _) => {
                    let out = session
                        .page
                        .step(host, Task::Dispatch("error", node), SLICE)?;
                    session.dispatched(host, out)?;
                }
            }
        }
        let page = &mut session.page;
        page.engine
            .retain_modules(graph.as_ref().map_or(0, Graph::len), |id| {
                graph.as_ref().is_some_and(|g| g.retained(id))
            })?;
        let root = page.document().root();
        let out = page.step(host, Task::Dispatch("DOMContentLoaded", root), SLICE)?;
        session.dispatched(host, out)?;
        session.graph = graph.filter(Graph::active);
        if let Some(added) = &mut session.page.dom.added_scripts {
            added.started = true;
        }
        host.scripts(Step::Waiting(
            session.graph.as_ref().map_or(0, Graph::pending) + session.page.dom.added_count(),
        ));
        if let Some(g) = &mut session.graph {
            g.release_inline()?;
        }
        if !session.graph.as_ref().is_some_and(Graph::waiting) {
            session.complete_document(host)?;
        }
        Ok(session)
    }

    // The parse is complete before the first script. Only admitted
    // parser-inserted async elements can still delay the load event.
    fn complete_document(&mut self, host: &mut dyn PageHost) -> Result<(), Termination> {
        let root = self.page.document().root();
        for name in ["readystatechange", "windowLoad"] {
            let out = self.page.step(host, Task::Dispatch(name, root), SLICE)?;
            self.dispatched(host, out)?;
        }
        Ok(())
    }

    pub(crate) fn termination(&self) -> Option<Termination> {
        self.page.stopped
    }

    pub(super) fn stop(&mut self, reason: Termination) -> Termination {
        self.page.dom.fetch = None;
        self.page.dom.sockets = None;
        self.page.dom.workers = None;
        *self.page.stopped.get_or_insert(reason)
    }

    fn finish(
        &mut self,
        host: &mut dyn PageHost,
        mut result: Outcome,
    ) -> Result<Outcome, Termination> {
        while result == Outcome::Suspended {
            result = self.page.resume(host, SLICE)?;
        }
        if result == Outcome::Threw {
            self.exceptions = self.exceptions.saturating_add(1);
        }
        self.discard_detached_edits();
        Ok(result)
    }

    /// Finish the turn of a script element and tell how it went, as the
    /// engine that ran it says. A page without `https` is not given what
    /// its modules import.
    fn element(&mut self, host: &mut dyn PageHost, out: Outcome) -> Result<(), Termination> {
        self.finish(host, out)?;
        match self.page.engine.begun() {
            Begun::Yes => host.scripts(Step::Ran),
            Begun::Unresolved => host.left_out(LeftOut::Insecure, None),
            Begun::No => {}
        }
        Ok(())
    }

    fn discard_detached_edits(&mut self) {
        let dom = &mut self.page.dom;
        if dom.controls.dirty
            || dom.canvases.as_ref().is_some_and(|maps| maps.dirty)
            || dom.tree.dropped_records() != 0
            || dom.tree.record_count() == 0
        {
            return;
        }
        // A later removal of a connected target leaves a record at
        // its parent. The last such removal still has a connected target.
        let mut remaining = 4096usize;
        for record in dom.tree.records() {
            let mut at = Some(record.target);
            while let Some(id) = at {
                if id == dom.tree.root() || remaining == 0 {
                    return;
                }
                remaining -= 1;
                at = dom.composed_parent(id);
            }
        }
        dom.clear_records();
    }

    /// Returns whether the dispatch cancelled the default action.
    pub fn click(&mut self, host: &mut dyn PageHost, target: NodeId) -> Result<bool, Termination> {
        self.page.dom.activating = true;
        let result = self
            .page
            .click(host, target, SLICE)
            .and_then(|out| self.dispatched(host, out));
        self.page.dom.activating = false;
        result
    }

    /// Dispatch to the hit element with the window's separate default
    /// action target. Nested controls may have overlapping boxes.
    pub fn click_at(
        &mut self,
        host: &mut dyn PageHost,
        target: NodeId,
        activation: Option<NodeId>,
        data: crate::UiEvent,
    ) -> Result<bool, Termination> {
        let hit = self.page.dom.event_target(target);
        let args = data.args(crate::UiKind::Click, hit, activation);
        self.page.dom.activating = true;
        let result = self
            .page
            .step(host, Task::Reply(&args), SLICE)
            .and_then(|out| self.dispatched(host, out));
        self.page.dom.activating = false;
        result
    }

    /// The browser rechecks these intents against the published document.
    pub fn take_window_requests(&mut self) -> crate::WindowRequests {
        if self.page.stopped.is_some() || self.page.engine.suspended() {
            crate::WindowRequests::default()
        } else {
            core::mem::take(&mut self.page.dom.window)
        }
    }

    pub fn ui_interest(&self) -> crate::UiInterest {
        if self.page.stopped.is_some() || self.page.engine.suspended() {
            crate::UiInterest::default()
        } else {
            self.page.dom.ui
        }
    }

    /// Dispatch an admitted non-activation event to a connected target.
    pub fn ui_event(
        &mut self,
        host: &mut dyn PageHost,
        target: NodeId,
        kind: crate::UiKind,
        data: crate::UiEvent,
    ) -> Result<bool, Termination> {
        use crate::UiKind::*;
        if !self.attached(host, target)? || !self.ui_interest().has(kind) {
            return Ok(false);
        }
        let dom = &self.page.dom;
        let document = target == dom.tree.root();
        let admitted = match kind {
            Click | KeyDown | KeyUp => false,
            Scroll => document || dom.controls.accepts_key(self.page.document(), target),
            // A queued focus change can outlive a public input type.
            Focus | Blur | FocusIn | FocusOut => {
                !document && dom.controls.accepts_key(self.page.document(), target)
            }
            _ => true,
        };
        if !admitted {
            return Ok(false);
        }
        let args = data.args(kind, target, None);
        let out = self.page.step(host, Task::Reply(&args), SLICE)?;
        self.dispatched(host, out)
    }

    /// Apply the host's uncanceled default action to an attached disclosure.
    pub fn disclose(&mut self, host: &mut dyn PageHost, owner: NodeId) -> Result<(), Termination> {
        if !self.attached(host, owner)?
            || !self
                .page
                .document()
                .node(owner)
                .and_then(|n| n.element())
                .is_some_and(|e| e.namespace == Namespace::Html && e.name.as_str() == "details")
        {
            return Ok(());
        }
        let out = self
            .page
            .step(host, Task::Dispatch("disclose", owner), SLICE)?;
        self.finish(host, out).map(|_| ())
    }

    pub(crate) fn observes_images(&self) -> bool {
        self.page.stopped.is_none() && !self.page.engine.suspended() && self.page.dom.image_interest
    }

    pub(crate) fn image_event(
        &mut self,
        host: &mut dyn PageHost,
        node: NodeId,
        loaded: bool,
    ) -> Result<(), Termination> {
        self.resource_event(host, node, loaded, "img")
    }

    pub(crate) fn sheet_event(
        &mut self,
        host: &mut dyn PageHost,
        node: NodeId,
        loaded: bool,
    ) -> Result<(), Termination> {
        self.resource_event(host, node, loaded, "link")
    }

    fn resource_event(
        &mut self,
        host: &mut dyn PageHost,
        node: NodeId,
        loaded: bool,
        tag: &str,
    ) -> Result<(), Termination> {
        if !self.attached(host, node)?
            || !self.observes_images()
            || !self
                .page
                .document()
                .node(node)
                .and_then(|n| n.element())
                .is_some_and(|e| {
                    e.namespace == Namespace::Html
                        && e.name.as_str() == tag
                        && (tag != "link"
                            || (e
                                .attribute("rel")
                                .is_some_and(|r| r.eq_ignore_ascii_case("stylesheet"))
                                && e.attribute("href").is_some()))
                })
        {
            return Ok(());
        }
        let event = if loaded { "load" } else { "error" };
        let out = self.page.step(host, Task::Dispatch(event, node), SLICE)?;
        self.dispatched(host, out).map(|_| ())
    }

    /// Current public edit state. HTML snapshots preserve default attributes.
    pub fn control(&self, target: NodeId) -> Option<Control<'_>> {
        self.page.control(target)
    }

    /// Whether the last public text assignment came from the user.
    pub fn edited_text(&self, target: NodeId) -> bool {
        self.control(target).is_some() && self.page.dom.controls.edited_text(target)
    }

    fn attached(&mut self, host: &mut dyn PageHost, target: NodeId) -> Result<bool, Termination> {
        if let Some(t) = self.page.stopped {
            return Err(t);
        }
        dom::check(host).map_err(|t| self.stop(t))?;
        Ok(self.page.dom.event_target(target) == target)
    }

    /// Restore defaults selected by the browser's form owner check.
    /// A native reset emits neither input nor change.
    pub fn reset_controls(
        &mut self,
        host: &mut dyn PageHost,
        mut selected: impl FnMut(NodeId) -> bool,
    ) -> Result<(), Termination> {
        if let Some(t) = self.page.stopped {
            return Err(t);
        }
        let dom = &mut self.page.dom;
        let mut reset = || -> Result<(), Termination> {
            dom::check(host)?;
            for (i, (id, node)) in dom.tree.document().nodes().enumerate() {
                if i % 128 == 0 {
                    dom::check(host)?;
                }
                let Some(kind) = dom.controls.read(id) else {
                    continue;
                };
                if dom.event_target(id) != id || !selected(id) {
                    continue;
                }
                let e = node.element().ok_or(Fault::Corrupt)?;
                let default = match kind {
                    Control::Text(_) => Control::Text(e.attribute("value").unwrap_or("")),
                    Control::Checkbox(_) => Control::Checkbox(e.attribute("checked").is_some()),
                };
                dom.controls.write(id, default, false)?;
            }
            dom::check(host)
        };
        reset().map_err(|t| self.stop(t))
    }

    /// Dispatch an admitted public page key. True cancels the default action.
    pub fn keyboard(
        &mut self,
        host: &mut dyn PageHost,
        target: NodeId,
        key: KeyEvent<'_>,
    ) -> Result<bool, Termination> {
        if !self.attached(host, target)?
            || key.key.len() > 1024
            || key.code.len() > 1024
            || !self
                .page
                .dom
                .controls
                .accepts_key(self.page.document(), target)
        {
            return Ok(false);
        }
        let out = self.page.step(host, Task::Key(target, key), SLICE)?;
        self.dispatched(host, out)
    }

    /// Apply the full post-edit public value before firing input. The caller
    /// supplies inserted data separately and never forwards private edits.
    pub fn input(
        &mut self,
        host: &mut dyn PageHost,
        target: NodeId,
        value: Control<'_>,
        data: Option<&str>,
    ) -> Result<bool, Termination> {
        if !self.attached(host, target)? {
            return Ok(false);
        }
        let data = match value {
            Control::Text(_) => data,
            Control::Checkbox(_) => None,
        };
        if data.is_some_and(|s| s.len() > td_html::html5::MAX_ATTRIBUTE_BYTES) {
            return Ok(false);
        }
        let changed = self
            .page
            .dom
            .controls
            .write(target, value, true)
            .map_err(|t| self.stop(t))?;
        if !changed {
            return Ok(false);
        }
        let out = self.page.step(host, Task::Input(target, data), SLICE)?;
        self.dispatched(host, out)
    }

    /// Commit the current edit, after any input events for that control.
    pub fn change(&mut self, host: &mut dyn PageHost, target: NodeId) -> Result<bool, Termination> {
        if !self.attached(host, target)? || self.control(target).is_none() {
            return Ok(false);
        }
        let out = self
            .page
            .step(host, Task::Dispatch("change", target), SLICE)?;
        self.dispatched(host, out)
    }

    fn dispatched(&mut self, host: &mut dyn PageHost, out: Outcome) -> Result<bool, Termination> {
        if self.finish(host, out)? != Outcome::Normal {
            return Err(self.stop(Fault::Corrupt.into()));
        }
        Ok(self.page.default_prevented())
    }

    /// A module load holds the source allowance until it returns.
    pub fn take_worker(&mut self) -> Option<workers::WorkerRequest> {
        if self.importing.is_some() {
            return None;
        }
        self.page
            .dom
            .workers
            .as_mut()?
            .take(|| self.graph.as_mut().is_some_and(Graph::allow_worker))
    }

    /// Supply a verified source or a refusal. Execution always waits
    /// for a separate worker slice.
    pub fn deliver_worker(
        &mut self,
        request: &workers::WorkerRequest,
        source: Option<&str>,
    ) -> Result<bool, Termination> {
        if let Some(t) = self.page.stopped {
            return Err(t);
        }
        let Some(pool) = &mut self.page.dom.workers else {
            return Ok(false);
        };
        pool.supply(request, source).map_err(|t| self.stop(t))
    }

    /// Whether a worker or one of its replies can make progress.
    pub fn worker_pending(&self) -> bool {
        self.page
            .dom
            .workers
            .as_ref()
            .is_some_and(workers::Pool::pending)
    }

    /// Run one worker slice or deliver one reply as a complete page task.
    pub fn run_worker_slice(&mut self, host: &mut dyn PageHost) -> Result<bool, Termination> {
        if let Some(t) = self.page.stopped {
            return Err(t);
        }
        if !self.worker_pending() {
            return Ok(false);
        }
        dom::check(host).map_err(|t| self.stop(t))?;
        let pool = self.page.dom.workers.as_mut().ok_or(Fault::Corrupt)?;
        if let Some((id, wire)) = pool.step(host, SLICE).map_err(|t| self.stop(t))? {
            let out = self.page.step(host, Task::Worker(id, &wire), SLICE)?;
            self.dispatched(host, out)?;
        }
        Ok(true)
    }

    /// Some while observing, true for a pending initial sample.
    pub fn observations(&self) -> Option<bool> {
        self.page.dom.observations
    }

    /// Deliver one sample after publication or a viewport change.
    pub fn run_observers(&mut self, host: &mut dyn PageHost) -> Result<(), Termination> {
        if self.observations().is_some() {
            self.page.dom.observations = Some(false);
            let args = [td_js::Argument::Text("observe")];
            let out = self.page.step(host, Task::Reply(&args), SLICE)?;
            self.dispatched(host, out)?;
        }
        Ok(())
    }

    /// Earliest absolute deadline on the session's monotonic millisecond clock.
    pub fn next_timer_ms(&self) -> Option<u64> {
        if self.page.stopped.is_some() {
            None
        } else if self.page.engine.cleanup_pending()
            || self.page.dom.history.as_ref().is_some_and(|h| h.due())
        {
            Some(0)
        } else {
            self.page.dom.next_timer
        }
    }

    /// Run at most one due callback and drain its microtasks.
    pub fn run_due_timer(&mut self, host: &mut dyn PageHost) -> Result<bool, Termination> {
        if let Some(stop) = self.page.stopped {
            return Err(stop);
        }
        if let Some(motion) = self.page.dom.history.as_mut().and_then(|h| h.take()) {
            match motion {
                super::history::Motion::Traverse(delta) => self.traverse(host, delta)?,
                super::history::Motion::Fragment(hash) => self.fragment(host, &hash)?,
                super::history::Motion::Location(request) => {
                    let push = request.kind == crate::NavigationKind::Assign;
                    let event = if push { "fragment" } else { "replaceFragment" };
                    self.move_history(host, event, |history, _| history.land(request.url, push))?
                }
            };
            return Ok(true);
        }
        if self
            .page
            .dom
            .next_timer
            .is_some_and(|due| host.now() >= due)
        {
            let out = self.page.step(host, Task::Timer, SLICE)?;
            self.dispatched(host, out)?;
        } else if self.page.engine.cleanup_pending() {
            let out = self.page.step(host, Task::Cleanup, SLICE)?;
            self.finish(host, out)?;
        } else {
            return Ok(false);
        }
        Ok(true)
    }

    pub fn errors(&self) -> u32 {
        self.exceptions.saturating_add(self.page.listener_errors())
    }

    /// Acknowledge an immutable snapshot the host measured or refreshed
    /// with this session's canvas pixels or live control values, then
    /// accepted for publication.
    pub fn acknowledge_layout(&mut self, version: crate::LayoutVersion) -> bool {
        if self.layout_version() != Some(version) {
            return false;
        }
        self.page.acknowledge();
        true
    }

    pub fn layout_version(&self) -> Option<crate::LayoutVersion> {
        self.page.layout_version()
    }

    pub fn canvas(&self, node: NodeId) -> Option<crate::Canvas<'_>> {
        self.page.canvas(node)
    }

    pub fn dirty(&self) -> bool {
        self.page.dirty()
    }

    /// The base that the page's `base` element makes, as its policies have
    /// it; none without one, where the page's address now is the base. A
    /// host joins what a snapshot names to this, not to what the element
    /// says.
    pub fn base(&self) -> Result<Option<BudgetShared<td_url::Url>>, Termination> {
        Ok(self.page.dom.base()?)
    }

    pub fn snapshot(&mut self, tree: &Budget) -> Result<Document, Termination> {
        self.page.snapshot(tree).map_err(dom::refusal)
    }

    pub fn snapshot_over(
        &mut self,
        tree: &Budget,
        previous: Option<&Document>,
    ) -> Result<Document, Termination> {
        self.page
            .snapshot_over(tree, previous)
            .map_err(dom::refusal)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[allow(clippy::unwrap_used)]
    fn shared_address_limit_pin_cannot_mask_a_storage_failure() {
        let url = format!("https://cdn.test/{}", "x".repeat(6000));
        let doc = td_html::document::parse(&format!(
            "<script integrity=x crossorigin src={url}></script>"
        ))
        .unwrap();
        let (element, script) = dom::descendants(&doc, doc.root())
            .find_map(|(_, n)| {
                let e = n.element()?;
                Some((e, classify(e)?))
            })
            .unwrap();
        let b = Budget::new(1024).unwrap();
        let outcome = refused(&b, element, (&script, &url), &[], None, None);
        assert_eq!(outcome, Err(Termination::OutOfMemory));
    }
}
