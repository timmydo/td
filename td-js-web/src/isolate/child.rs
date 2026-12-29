use super::*;
use td_js::{Binding, BindingError, Reply};

/// Trusted implementation in the child. Each callback is synchronous,
/// and gets no authority outside the current command.
pub trait Peer: Host {
    fn exchange(&mut self, msg: &[u8]) -> Result<&[u8]>;
}

struct Relay<'a> {
    peer: &'a mut dyn Peer,
    page: bool,
    dynamic: bool,
    strings: bool,
    request: Bytes,
    text: BudgetVec<u16>,
}

impl Host for Relay<'_> {
    fn allow_dynamic_import(&self) -> bool {
        self.page && self.dynamic
    }
    fn allow_compile_strings(&self) -> bool {
        self.page && self.strings && self.peer.allow_compile_strings()
    }
    fn print(&mut self, _: StrView<'_>) {}
    fn random_u64(&mut self) -> u64 {
        self.peer.random_u64()
    }
    fn wall_time_ms(&mut self) -> i64 {
        self.peer.wall_time_ms()
    }
    fn utc_offset_seconds(&self, s: i64) -> i32 {
        if self.page {
            self.peer.utc_offset_seconds(s)
        } else {
            0
        }
    }
    fn time_zone_offsets(&self) -> &[i32] {
        if self.page {
            self.peer.time_zone_offsets()
        } else {
            &[]
        }
    }
    fn now(&mut self) -> u64 {
        self.peer.now()
    }
    fn deadline(&self) -> Option<u64> {
        self.peer.deadline()
    }
    fn cancelled(&self) -> bool {
        self.peer.cancelled()
    }
    fn binding(&mut self, call: &mut Binding<'_>) -> core::result::Result<Reply<'_>, BindingError> {
        if self.cancelled() {
            return Err(Termination::Cancelled.into());
        }
        let jobs = call.in_jobs();
        let op = call.text(0)?;
        if jobs && op.same(StrView::Latin1(b"currentScript")) {
            return Ok(Reply::Null);
        }
        if op.same(StrView::Latin1(b"dataKind")) {
            return Ok(call.data_kind(1)?.map_or(Reply::Null, Reply::Text));
        }
        // Only the child holds the wrapper keys. No heap identity is
        // sent to the owner of the document.
        if self.page && op.same(StrView::Latin1(b"sweep")) && call.number(1)? == 1.0 {
            call.collect_weak_keys(2, 3, || crate::dom::check(self.peer))?;
            return Ok(Reply::Undefined);
        }
        call.encode_request(&mut self.request)?;
        let msg = self.peer.exchange(&self.request)?;
        call.decode_reply(msg, &mut self.text)
    }
}

struct Realm {
    document: u64,
    slot: u8,
    engine: td_js::Engine,
    graph: Graph,
    callback: Option<td_js::Callback>,
}

/// One per site. Every document has at most one main realm plus its
/// four dedicated workers. The transport owns document lifetimes.
pub struct Child {
    realms: BudgetVec<Realm>,
}
impl Child {
    pub fn new(b: &Budget) -> Result<Self> {
        Ok(Self {
            realms: BudgetVec::new(b)?,
        })
    }
    pub fn release(&mut self, document: u64) {
        for i in (0..self.realms.len()).rev() {
            if self.realms.get(i).is_some_and(|r| r.document == document) {
                self.realms.remove(i);
            }
        }
    }
    pub fn handle(
        &mut self,
        document: u64,
        packet: &[u8],
        peer: &mut dyn Peer,
        out: &mut Bytes,
    ) -> Result<()> {
        out.clear();
        match self.command(document, Read(packet), peer, out) {
            Ok(()) => Ok(()),
            Err(e) => {
                out.clear();
                put(
                    out,
                    &[match e {
                        Termination::OutOfMemory => 4,
                        Termination::Cancelled => 5,
                        Termination::Deadline => 6,
                        _ => 7,
                    }],
                )
            }
        }
    }
    fn command(
        &mut self,
        document: u64,
        mut input: Read<'_>,
        peer: &mut dyn Peer,
        out: &mut Bytes,
    ) -> Result<()> {
        if input.0.len() > td_js::BINDING_BYTES {
            return Err(BAD);
        }
        let slot = input.byte()?;
        if slot > 4 {
            return Err(BAD);
        }
        let op = input.byte()?;
        let dynamic = input.flag()?;
        let strings = input.flag()?;
        let fuel = input.long()?;
        let b = self.realms.budget().try_clone()?;
        let index = self
            .realms
            .iter()
            .position(|r| r.document == document && r.slot == slot);
        if op == CREATE {
            input.end()?;
            if index.is_some() || self.realms.len() >= 160 {
                return Err(BAD);
            }
            let options = EngineOptions {
                hash_key: [peer.random_u64(), peer.random_u64()],
                stress: false,
                verify: false,
                print: false,
            };
            let budget = b.child(if slot == 0 { 32 << 20 } else { 8 << 20 })?;
            let engine = td_js::Engine::new(&budget, options)?;
            self.realms.try_push(Realm {
                document,
                slot,
                engine,
                graph: Graph::new(&b.child(32 << 20)?)?,
                callback: None,
            })?;
            return put(out, &[0; 4]);
        }
        let realm = self.realms.get_mut(index.ok_or(BAD)?).ok_or(BAD)?;
        let engine = &mut realm.engine;
        let mut host = Relay {
            peer,
            page: slot == 0,
            dynamic,
            strings,
            request: Bytes::new(&b)?,
            text: BudgetVec::new(&b)?,
        };
        let result = match op {
            SCRIPT => {
                let id = input.opt()?;
                let source = input.string()?;
                input.end()?;
                Some(engine.run_script_at(&mut host, source, id, fuel)?)
            }
            UNIT => {
                realm.graph.read_unit(&mut input)?;
                input.end()?;
                None
            }
            BODY => {
                realm.graph.body(input.0)?;
                None
            }
            MODULE | IMPORT => {
                let id = input.opt()?;
                let graph = &mut realm.graph;
                graph.complete()?;
                graph.shared = input.flag()?;
                input.end()?;
                Some(if op == MODULE {
                    engine.run_module(&mut host, graph, id.ok_or(BAD)?, fuel)?
                } else {
                    engine.run_import(&mut host, graph, id, fuel)?
                })
            }
            CALLBACK => {
                let n = input.word()?;
                if n > 64 {
                    return Err(BAD);
                }
                let mut args = td_alloc::BudgetVec::with_capacity(&b, n)?;
                for _ in 0..n {
                    args.try_push(match input.byte()? {
                        0 => Argument::Number(f64::from_bits(input.long()?)),
                        1 => Argument::Text(input.text()?),
                        2 => Argument::Bytes(input.string()?),
                        3 => Argument::Binding,
                        _ => return Err(BAD),
                    })?;
                }
                input.end()?;
                Some(engine.run_callback(
                    &mut host,
                    realm.callback.as_ref().ok_or(BAD)?,
                    &args,
                    fuel,
                )?)
            }
            KEEP => {
                let flags = input.take(input.0.len())?;
                input.end()?;
                realm.graph.retain(flags);
                engine.retain_modules(|id| flags.get(id) == Some(&1))?;
                None
            }
            _ => {
                input.end()?;
                match op {
                    ROOT if realm.callback.is_none() => {
                        realm.callback = Some(engine.retain_callback()?.ok_or(BAD)?);
                        None
                    }
                    RELEASE => {
                        engine.release_callback(realm.callback.take().ok_or(BAD)?)?;
                        None
                    }
                    RESUME => Some(engine.resume(&mut host, fuel)?),
                    CLEANUP => engine.run_cleanup(&mut host, fuel)?,
                    CLEAR => {
                        engine.clear_result()?;
                        None
                    }
                    PENDING => None,
                    _ => return Err(BAD),
                }
            }
        };
        let code = match result {
            None => 0,
            Some(Outcome::Normal) => 1,
            Some(Outcome::Threw) => 2,
            Some(Outcome::Suspended) => 3,
        };
        let yes = code == 1 && engine.result().ok().and_then(|v| v.as_bool()) == Some(true);
        let begun = match engine.begun() {
            Begun::No => 0,
            Begun::Unresolved => 1,
            Begun::Yes => 2,
        };
        put(
            out,
            &[code, engine.cleanup_pending() as u8, yes as u8, begun],
        )?;
        if op == PENDING {
            if let Some((id, name)) = engine.pending_import()? {
                put(out, &[1])?;
                opt(out, id)?;
                // An empty specifier follows the same promise rejection path.
                if name.len() > MAX_URL {
                    word(out, 0)?;
                } else {
                    units(out, name)?;
                }
            } else {
                put(out, &[0])?
            }
        }
        Ok(())
    }
}
