//! A script realm over one mutable HTML document. The caller owns
//! admission, clocks, task scheduling and publication of snapshots.
#![cfg_attr(not(test), no_std)]
#![forbid(unsafe_code)]

pub mod address;
mod blob;
pub mod content;
mod dom;
mod fetch;
mod geometry;
mod history;
pub use history::{Navigation, NavigationKind};
pub mod isolate;
use isolate::{Callback, Engine};
#[derive(Debug, Clone, Copy)]
pub struct HistoryState<'a> {
    pub url: &'a str,
    pub revision: u64,
    pub entry: u64,
    pub pushes: u64,
    pub back: usize,
    pub forward: usize,
    pub fragment_entry: bool,
}
/// Borrowed straight RGBA pixels. An empty slice is fully transparent.
#[derive(Clone, Copy, Debug)]
pub struct Canvas<'a> {
    pub width: usize,
    pub height: usize,
    pub rgba: &'a [u8],
    pub revision: u64,
}
pub use dom::controls::{Control, KeyEvent, KeyKind};
/// Untrusted WebAuthn intent. Only the browser supplies the origin.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PasskeyRequest {
    pub challenge: [u8; 32],
    /// Present for creating a discoverable credential.
    pub handle: Option<[u8; 32]>,
}

/// WebAuthn output fields copied into fresh page buffers.
#[derive(Clone, Copy)]
pub struct PasskeyResponse<'a> {
    pub client: &'a [u8],
    pub authenticator: &'a [u8],
    pub raw_id: &'a [u8],
    pub user: &'a [u8],
    pub signature: &'a [u8],
}

/// A page intent without authority to navigate or read private controls.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FormRequest {
    pub form: NodeId,
    pub button: Option<NodeId>,
    /// If present, only report this invalid control. Never navigate.
    pub invalid: Option<NodeId>,
}
pub use fetch::{FetchBody, FetchCredentials, FetchMethod, FetchReply, FetchRequest, FetchTicket};
pub use geometry::{Geometry, LayoutSource, LayoutVersion, PageHost, ResolvedStyle};
pub mod script;
mod session;
mod socket;
pub use socket::{SocketEvent, SocketRequest, SocketTicket, SocketWrite, MAX_SOCKETS};
mod storage;
mod ui;
mod url;
mod workers;
pub use dom::window::{FocusRequest, ScrollAxis, ScrollRequest, WindowRequests, WindowState};
pub use session::{ImportRequest, Prepared, Session};
pub use storage::{Databases, Storage, StoredSession, DATABASE_BYTES};
pub use ui::{UiEvent, UiInterest, UiKind};
pub use url::escaped_fragment;
pub use workers::{WorkerRequest, WorkerScript, MAX_WORKER_SOURCE};
#[cfg(test)]
mod tests;

use dom::{Dom, Environment};
use td_alloc::Budget;
use td_html::document::{mutable::MutationError, Document, NodeId};
use td_html::html5::ParseLimits;
use td_js::{Argument, EngineOptions, Fault, Outcome, Termination};

/// The host's suggested slow-script warning interval. It is not a
/// deadline. A stop arrives through the host's cancellation check.
pub const SLOW_TASK_MS: u64 = 10_000;

/// Notifications for one task, including its jobs and collection.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TaskPhase {
    Started,
    Suspended,
    Finished,
}

#[derive(Default)]
struct Grants<'a> {
    strings: bool,
    site: Option<isolate::Link>,
    storage: bool,
    workers: Option<workers::Pool>,
    sockets: Option<socket::Queue>,
    fetch: Option<&'a Budget>,
    document_cookie: bool,
    address: Option<td_alloc::BudgetString>,
    rules: Option<td_alloc::BudgetShared<script::Resources>>,
}

pub struct Page {
    engine: Engine,
    dispatch: Callback,
    dom: Dom,
    stopped: Option<Termination>,
    collecting: Option<Outcome>,
    defer_collection: bool,
    prevented: bool,
}

enum Task<'a> {
    Script(&'a [u8], Option<usize>),
    Graph(&'a session::modules::Graph, Option<usize>, bool),
    Module(&'a dyn td_js::ModuleLoader, usize),
    Dispatch(&'static str, NodeId),
    History(&'static str, &'a str),
    Key(NodeId, KeyEvent<'a>),
    Input(NodeId, Option<&'a str>),
    Timer,
    Worker(usize, &'a workers::Delivery),
    Cleanup,
    Reply(&'a [Argument<'a>]),
    Resume,
}

const SETUP: &[u8] = concat!(
    "(",
    include_str!("platform.js"),
    ")(",
    include_str!("blob.js"),
    ",",
    include_str!("geometry.js"),
    ",",
    include_str!("forms.js"),
    ")"
)
.as_bytes();
const CODEC: &[u8] = concat!("(", include_str!("codec.js"), ")(native)").as_bytes();
const FETCH: &[u8] = concat!(
    "(events,socket,blobs,collect)=>(",
    include_str!("fetch.js"),
    ")(native,blobs,events,(",
    include_str!("xhr.js"),
    "),socket,(",
    include_str!("live.js"),
    "),serializeForm,(",
    include_str!("headers.js"),
    "),collect,(",
    include_str!("form_data.js"),
    "))"
)
.as_bytes();

/// Only a length crosses to the host. Discard the entire result on refusal.
fn random_bytes(
    host: &mut dyn PageHost,
    call: &mut td_js::Binding<'_>,
) -> Result<td_js::Reply<'static>, td_js::BindingError> {
    let requested = call.number(1)?;
    let len = requested as usize;
    if len > 65536 || len as f64 != requested {
        return Err(td_js::BindingError::Range("Invalid random byte count"));
    }
    call.charge(64 + len as u32);
    dom::check(host)?;
    let mut bytes = call.byte_storage(len)?;
    let zeroes = [0u8; 1024];
    while bytes.len() < len {
        dom::check(host)?;
        let part = zeroes.get(..len - bytes.len()).unwrap_or(&zeroes);
        bytes
            .try_extend_from_slice(part)
            .map_err(Termination::from)?;
    }
    let filled = len == 0 || host.fill_random(&mut bytes);
    dom::check(host)?;
    Ok(if filled {
        td_js::Reply::ArrayBuffer(bytes)
    } else {
        td_js::Reply::Null
    })
}

fn platform(
    engine: &mut Engine,
    env: &mut Environment<'_>,
    storage: bool,
) -> Result<(), Termination> {
    let fetch = env.dom.fetch.is_some();
    // Combine only trusted installers, without retaining a separate
    // copy of platform.js in the binary for every grant combination.
    let parts: &[&[u8]] = &[
        br#"((native,root)=>{const maxAddress=native("url","limit"),
        addressFits=s=>s.length<=maxAddress||native("url","overlong",s.length),
        serializeForm=("#,
        include_bytes!("url.js"),
        b")(native);return (",
        SETUP,
        b")(native,root,",
        CODEC,
        b",",
        if fetch { FETCH } else { b"undefined" },
        b",",
        if storage {
            include_bytes!("indexed.js")
        } else {
            b"undefined"
        },
        b",",
        if env.dom.sockets.is_some() {
            include_bytes!("socket.js")
        } else {
            b"undefined"
        },
        b")})",
    ];
    let len = parts.iter().map(|s| s.len()).sum();
    let mut program = td_alloc::BudgetVec::with_capacity(env.dom.tree.budget(), len)?;
    for part in parts {
        program.try_extend_from_slice(part)?;
    }
    install(engine, env, &program)
}

fn install(
    engine: &mut Engine,
    env: &mut Environment<'_>,
    program: &[u8],
) -> Result<(), Termination> {
    let root = Argument::Number(env.dom.tree.root().index() as f64);
    bootstrap(engine, env, program, root)
}

fn bootstrap(
    engine: &mut Engine,
    env: &mut dyn td_js::Host,
    program: &[u8],
    arg: Argument<'_>,
) -> Result<(), Termination> {
    if engine.run_script(env, program, u64::MAX)? != Outcome::Normal {
        return Err(Fault::Corrupt.into());
    }
    let init = engine.retain_callback()?.ok_or(Fault::Corrupt)?;
    if engine.run_callback(env, &init, &[Argument::Binding, arg], u64::MAX)? != Outcome::Normal {
        return Err(Fault::Corrupt.into());
    }
    engine.release_callback(init)
}

impl Page {
    /// The document, its heap and all binding storage share the
    /// document's caller-supplied script budget.
    pub fn new(
        doc: Document,
        limits: ParseLimits,
        options: EngineOptions,
        host: &mut dyn PageHost,
    ) -> Result<Self, Termination> {
        // A standalone page has no document policy beyond the host.
        Self::new_inner(
            doc,
            limits,
            options,
            host,
            Grants {
                strings: true,
                ..Grants::default()
            },
        )
    }

    fn new_inner(
        doc: Document,
        limits: ParseLimits,
        options: EngineOptions,
        host: &mut dyn PageHost,
        grants: Grants<'_>,
    ) -> Result<Self, Termination> {
        dom::check(host)?;
        let seed = options.hash_key;
        let mut engine = Engine::new(doc.budget(), options, grants.site.map(|l| (l, 0)))?;
        let mut dom = Dom::new(doc, limits, seed, grants.strings)?;
        if host.has_canvas() {
            dom.canvases = Some(dom::canvas::Bitmaps::new(dom.tree.budget())?);
        }
        dom.document_cookie = grants.document_cookie;
        dom.address = grants.address;
        dom.rules = grants.rules;
        dom.workers = grants.workers;
        if let Some(url) = dom.address.as_ref().filter(|_| host.has_history()) {
            dom.history = Some(history::History::new(host, url)?);
        }
        dom.settle_base(host, |_| {})?;
        let mut env = Environment {
            dom: &mut dom,
            host,
        };
        // Only the fixed setup programs receive the native binding.
        install(&mut engine, &mut env, include_bytes!("exception.js"))?;
        if grants.storage {
            install(&mut engine, &mut env, include_bytes!("storage.js"))?;
        }
        if let Some(budget) = grants.fetch {
            env.dom.sockets = grants.sockets;
            env.dom.fetch = Some(fetch::Queue::new(budget)?);
        }
        install(&mut engine, &mut env, include_bytes!("text.js"))?;
        install(&mut engine, &mut env, include_bytes!("intl.js"))?;
        let realm = if env
            .dom
            .address
            .as_deref()
            .is_some_and(|s| s.starts_with("https://"))
        {
            "https"
        } else {
            "page"
        };
        bootstrap(
            &mut engine,
            &mut env,
            include_bytes!("navigator.js"),
            Argument::Text(realm),
        )?;
        platform(&mut engine, &mut env, grants.storage)?;
        let dispatch = engine.retain_callback()?.ok_or(Fault::Corrupt)?;
        Ok(Self {
            engine,
            dispatch,
            dom,
            stopped: None,
            collecting: None,
            defer_collection: false,
            prevented: false,
        })
    }

    pub fn document(&self) -> &Document {
        self.dom.tree.document()
    }

    /// Evaluate a classic script admitted by the caller's policy.
    pub fn run_script(
        &mut self,
        host: &mut dyn PageHost,
        source: &[u8],
        fuel: u64,
    ) -> Result<Outcome, Termination> {
        self.step(host, Task::Script(source, None), fuel)
    }

    /// Link a closed, host-admitted module graph. Resume as for a script.
    pub fn run_module(
        &mut self,
        host: &mut dyn PageHost,
        loader: &dyn td_js::ModuleLoader,
        entry: usize,
        fuel: u64,
    ) -> Result<Outcome, Termination> {
        self.step(host, Task::Module(loader, entry), fuel)
    }

    /// Dispatch an input hit against the current tree. A detached
    /// target falls back to the document.
    pub fn click(
        &mut self,
        host: &mut dyn PageHost,
        target: NodeId,
        fuel: u64,
    ) -> Result<Outcome, Termination> {
        let id = self.dom.event_target(target);
        self.step(host, Task::Dispatch("click", id), fuel)
    }

    pub fn resume(&mut self, host: &mut dyn PageHost, fuel: u64) -> Result<Outcome, Termination> {
        self.step(host, Task::Resume, fuel)
    }

    fn step(
        &mut self,
        host: &mut dyn PageHost,
        task: Task<'_>,
        fuel: u64,
    ) -> Result<Outcome, Termination> {
        if let Some(t) = self.stopped {
            return Err(t);
        }
        let active = self.engine.suspended();
        let starting = !matches!(task, Task::Resume) && !active;
        if starting {
            host.task_phase(TaskPhase::Started);
        }
        let result = dom::check(host).and_then(|()| {
            let mut env = Environment {
                dom: &mut self.dom,
                host,
            };
            let mut outcome = match task {
                Task::Module(loader, entry) => {
                    self.engine.run_module(&mut env, loader, entry, fuel)
                }
                Task::Script(source, id) => self.engine.run_script_at(&mut env, source, id, fuel),
                Task::Graph(g, id, import) => self.engine.graph(&mut env, g, id, import, fuel),
                Task::History(name, old) => self.engine.run_callback(
                    &mut env,
                    &self.dispatch,
                    &[Argument::Text(name), Argument::Text(old)],
                    fuel,
                ),
                Task::Dispatch(name, id) => self.engine.run_callback(
                    &mut env,
                    &self.dispatch,
                    &[Argument::Text(name), Argument::Number(id.index() as f64)],
                    fuel,
                ),
                Task::Key(id, key) => self.engine.run_callback(
                    &mut env,
                    &self.dispatch,
                    &[
                        Argument::Text(key.name()),
                        Argument::Number(id.index() as f64),
                        Argument::Text(key.key),
                        Argument::Text(key.code),
                        Argument::Number(key.flags()),
                    ],
                    fuel,
                ),
                Task::Input(id, data) => self.engine.run_callback(
                    &mut env,
                    &self.dispatch,
                    &[
                        Argument::Text("input"),
                        Argument::Number(id.index() as f64),
                        data.map_or(Argument::Number(0.0), Argument::Text),
                    ],
                    fuel,
                ),
                Task::Cleanup => Ok(self
                    .engine
                    .run_cleanup(&mut env, fuel)?
                    .unwrap_or(Outcome::Normal)),
                Task::Worker(id, wire) => self.engine.run_callback(
                    &mut env,
                    &self.dispatch,
                    &[
                        Argument::Text("worker"),
                        Argument::Number(id as f64),
                        wire.argument(),
                    ],
                    fuel,
                ),
                Task::Timer => self.engine.run_callback(
                    &mut env,
                    &self.dispatch,
                    &[Argument::Text("timer")],
                    fuel,
                ),
                Task::Reply(args) => self
                    .engine
                    .run_callback(&mut env, &self.dispatch, args, fuel),
                Task::Resume => self.engine.resume(&mut env, fuel),
            }?;
            if outcome == Outcome::Suspended {
                return Ok(outcome);
            }
            if self.collecting.is_none() {
                self.prevented = self.engine.prevented();
                self.engine.clear_result()?;
                if self.defer_collection || !env.dom.due() {
                    return Ok(outcome);
                }
                // The page's jobs have drained. Preserve its outcome while
                // the private wrapper pass runs in the same sliced task.
                self.collecting = Some(outcome);
                env.dom.end_lookups();
                env.dom.sweeping = true;
                outcome = self.engine.run_callback(
                    &mut env,
                    &self.dispatch,
                    &[Argument::Text("sweep")],
                    0,
                )?;
                if outcome == Outcome::Suspended {
                    return Ok(outcome);
                }
            }
            if outcome != Outcome::Normal || !env.dom.swept {
                return Err(Fault::Corrupt.into());
            }
            env.dom.discard_sweep();
            self.collecting.take().ok_or(Fault::Corrupt.into())
        });
        let result = result.and_then(|outcome| {
            self.dom.settle_base(host, |_| {})?;
            Ok(outcome)
        });
        // The task includes its entire microtask checkpoint.
        if result != Ok(Outcome::Suspended) {
            self.dom.timer_level = 0;
            self.dom.end_lookups();
        }
        self.dom.trim();
        self.stopped = result.err();
        if self.stopped.is_some() {
            self.dom.fetch = None;
            self.dom.sockets = None;
            self.dom.workers = None;
            self.dom.discard_sweep();
        }
        if starting || active {
            host.task_phase(if result == Ok(Outcome::Suspended) {
                TaskPhase::Suspended
            } else {
                TaskPhase::Finished
            });
        }
        result
    }

    /// Read immediately after a normal dispatch, before another task.
    pub fn default_prevented(&self) -> bool {
        self.stopped.is_none() && !self.engine.suspended() && self.prevented
    }

    /// Read after a completed task along with the HTML snapshot.
    pub fn control(&self, target: NodeId) -> Option<Control<'_>> {
        if self.stopped.is_some() || self.engine.suspended() {
            return None;
        }
        self.dom.controls.read(target)
    }

    pub fn canvas(&self, node: NodeId) -> Option<Canvas<'_>> {
        if self.stopped.is_some() || self.engine.suspended() {
            return None;
        }
        LayoutSource(&self.dom).canvas(node)
    }

    pub fn listener_errors(&self) -> u32 {
        self.dom.errors
    }

    pub fn layout_version(&self) -> Option<LayoutVersion> {
        if self.stopped.is_some() || self.engine.suspended() {
            return None;
        }
        LayoutSource(&self.dom).version()
    }

    pub fn dirty(&self) -> bool {
        self.dom.canvases.as_ref().is_some_and(|c| c.dirty)
            || self.dom.shadow_dirty
            || self.dom.controls.dirty
            || self.dom.tree.dropped_records() != 0
            || self.dom.tree.records().next().is_some()
    }

    /// Publish only a complete task. A refused snapshot leaves the
    /// change records intact for a later attempt.
    pub fn snapshot(&mut self, memory: &Budget) -> Result<Document, MutationError> {
        self.publish(|dom| dom.project(memory, None, false))
    }

    /// Reuse unchanged blocks from a previous publication on this budget.
    pub fn snapshot_over(
        &mut self,
        memory: &Budget,
        previous: Option<&Document>,
    ) -> Result<Document, MutationError> {
        self.publish(|dom| dom.project(memory, previous, true))
    }

    fn publish(
        &mut self,
        copy: impl FnOnce(&Dom) -> Result<Document, MutationError>,
    ) -> Result<Document, MutationError> {
        if self.stopped.is_some() || self.engine.suspended() {
            return Err(MutationError::State);
        }
        let doc = copy(&self.dom)?;
        self.acknowledge();
        Ok(doc)
    }

    fn acknowledge(&mut self) {
        self.dom.clear_records();
        self.dom.shadow_dirty = false;
        self.dom.controls.dirty = false;
        if let Some(maps) = &mut self.dom.canvases {
            maps.dirty = false
        }
    }
}
