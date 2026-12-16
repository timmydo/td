use super::run::{engine, Opts};
use crate::{
    Argument, Binding, BindingError, Engine, Fault, Host, Outcome, Reply, StrView, Termination,
};

#[derive(Default)]
struct Page {
    value: String,
    stop: bool,
    calls: usize,
}
impl Host for Page {
    fn allow_compile_strings(&self) -> bool {
        false
    }
    fn random_u64(&mut self) -> u64 {
        1
    }
    fn print(&mut self, _: StrView<'_>) {}
    fn wall_time_ms(&mut self) -> i64 {
        0
    }
    fn now(&mut self) -> u64 {
        0
    }
    fn deadline(&self) -> Option<u64> {
        None
    }
    fn cancelled(&self) -> bool {
        self.stop
    }
    fn binding(&mut self, call: &mut Binding<'_>) -> Result<Reply<'_>, BindingError> {
        self.calls += 1;
        match call.number(0)? {
            0.0 => Ok(Reply::Number(self.calls as f64)),
            1.0 => {
                self.value.extend(
                    char::decode_utf16(call.text(1)?.units())
                        .map(|c| c.unwrap_or(char::REPLACEMENT_CHARACTER)),
                );
                call.charge(80);
                Ok(Reply::Text(&self.value))
            }
            3.0 => {
                call.charge(10_000);
                Err(BindingError::Range("charged"))
            }
            4.0 => Err(Termination::Cancelled.into()),
            5.0 => Ok(Reply::Bool(true)),
            6.0 => Ok(Reply::Undefined),
            7.0 => Ok(Reply::Null),
            8.0 => Ok(Reply::Text(&self.value)),
            9.0 => {
                let (a, b) = call.texts(1, 2)?;
                assert!(a.units().eq([97; 128].into_iter().chain([0xd800])));
                assert!(b.units().eq([0xdc00].into_iter().chain([98; 128])));
                Ok(Reply::Utf16(&[0xdc00, 0, 0xd800]))
            }
            10.0 => {
                call.collect_weak_keys(1, 2, || Ok(()))?;
                Ok(Reply::Undefined)
            }
            11.0 => {
                call.collect_weak_keys(1, 2, || Err(Termination::Cancelled))?;
                Ok(Reply::Undefined)
            }
            12.0 => {
                let Some(input) = call.buffer_source(1)? else {
                    return Ok(Reply::Null);
                };
                let mut bytes = call.byte_storage(input.len())?;
                bytes
                    .try_extend_from_slice(call.buffer_source(1)?.unwrap())
                    .unwrap();
                Ok(Reply::ArrayBuffer(bytes))
            }
            13.0 => {
                let other = td_alloc::Budget::new(1024).unwrap();
                Ok(Reply::ArrayBuffer(
                    td_alloc::BudgetVec::new(&other).unwrap(),
                ))
            }
            14.0 => {
                call.byte_storage(usize::MAX)?;
                Ok(Reply::Undefined)
            }
            15.0 => {
                let mut bytes = call.byte_storage(0)?;
                bytes
                    .try_reserve_exact(crate::heap::binary::MAX_BUFFER + 1)
                    .unwrap();
                Ok(Reply::ArrayBuffer(bytes))
            }
            16.0 => {
                call.text_storage(usize::MAX)?;
                Ok(Reply::Undefined)
            }
            17.0 => Ok(call.data_kind(1)?.map_or(Reply::Null, Reply::Text)),
            18.0 => Ok(Reply::Number(call.number(1)?)),
            19.0 => {
                call.charge(100_001);
                let mut s = call.text_storage(4)?;
                s.push_str_within_capacity("okay")
                    .map_err(Termination::from)?;
                self.value.clear();
                self.value.push_str(&s);
                Ok(Reply::Text(&self.value))
            }
            20.0 => {
                let too_big = crate::BINDING_BYTES - 10;
                assert!(matches!(
                    call.byte_storage(too_big),
                    Err(BindingError::Range(_))
                ));
                assert!(matches!(
                    call.text_storage(too_big),
                    Err(BindingError::Range(_))
                ));
                let budget = td_alloc::Budget::new(1024).unwrap();
                let mut data = td_alloc::BudgetVec::new(&budget).unwrap();
                let mut utf16 = td_alloc::BudgetVec::new(&budget).unwrap();
                assert!(matches!(
                    call.encode_request(&mut data),
                    Err(BindingError::Terminate(Termination::Fault(Fault::Corrupt)))
                ));
                assert!(matches!(
                    call.decode_reply(&data, &mut utf16),
                    Err(BindingError::Terminate(Termination::Fault(Fault::Corrupt)))
                ));
                Ok(Reply::Bool(false))
            }
            _ => Err(BindingError::Type("Unknown operation")),
        }
    }
}

fn complete(e: &mut Engine, p: &mut Page, mut out: Outcome) -> Outcome {
    while out == Outcome::Suspended {
        out = e.resume(p, 1).unwrap()
    }
    out
}

#[test]
fn private_binding_and_resumable_callbacks() {
    let (_, mut e) = engine(Opts {
        stress: true,
        verify: true,
        ..Opts::default()
    });
    let mut p = Page::default();
    let setup = br#"(host => {
      let count = 0;
      return input => {
        count++;
        let s = host(1, input + count);
        Promise.resolve().then(()=>host(1,"!"));
        return s
      }
    })"#;
    assert_eq!(e.run_script(&mut p, setup, 1000), Ok(Outcome::Normal));
    let init = e.retain_callback().unwrap().unwrap();
    assert_eq!(
        e.run_callback(&mut p, &init, &[Argument::Binding], 1000),
        Ok(Outcome::Normal)
    );
    e.release_callback(init).unwrap();
    let listener = e.retain_callback().unwrap().unwrap();
    assert_eq!(
        e.run_script(&mut p, b"typeof host === 'undefined'", 1000),
        Ok(Outcome::Normal)
    );
    assert_eq!(e.result().unwrap().as_bool(), Some(true));
    for text in ["abcdefghijklmnopqrstuvwxyz0123456789", "\u{1f340}"] {
        let out = e
            .run_callback(&mut p, &listener, &[Argument::Text(text)], 1)
            .unwrap();
        assert_eq!(out, Outcome::Suspended);
        assert!(e.retain_callback().is_err());
        assert_eq!(
            e.run_script(&mut p, b"0", 1),
            Err(Termination::Fault(Fault::Corrupt))
        );
        assert_eq!(complete(&mut e, &mut p, out), Outcome::Normal);
    }
    assert_eq!(p.value, "abcdefghijklmnopqrstuvwxyz01234567891!\u{1f340}2!");
    assert_eq!(p.calls, 4);
    let (_, mut other) = engine(Opts::default());
    assert_eq!(
        other.run_callback(&mut p, &listener, &[], 100),
        Err(Termination::Fault(Fault::ForeignHandle))
    );
    e.release_callback(listener).unwrap();
}

#[test]
fn a_private_collection_checkpoint_retains_only_reachable_groups() {
    let (_, mut e) = engine(Opts {
        stress: true,
        verify: true,
        ..Opts::default()
    });
    let mut p = Page::default();
    let setup = br#"(host=>{
        const weak=new WeakMap(), live=new Set(), first={};
        function prepare(){
            const second={},dead={};
            weak.set(first,[second]);
            weak.set(second,[first]);
            weak.set(dead,[dead]);
        }
        prepare();
        host(10,weak,live);
        return live.size===2 && live.has(first) && live.has(weak.get(first)[0]);
    })"#;
    assert_eq!(e.run_script(&mut p, setup, 1000), Ok(Outcome::Normal));
    let init = e.retain_callback().unwrap().unwrap();
    let out = e
        .run_callback(&mut p, &init, &[Argument::Binding], 1)
        .unwrap();
    assert_eq!(complete(&mut e, &mut p, out), Outcome::Normal);
    assert_eq!(e.result().unwrap().as_bool(), Some(true));
    e.release_callback(init).unwrap();
}

#[test]
fn a_private_collection_checkpoint_validates_both_arguments_and_checks_cancellation() {
    let corrupt = Termination::Fault(Fault::Corrupt);
    for (src, expected) in [
        ("host=>host(10,new Map(),new Set())", corrupt),
        ("host=>host(10,new WeakMap(),new WeakSet())", corrupt),
        ("host=>host(10,new WeakMap(),new Set([1]))", corrupt),
        (
            "host=>host(11,new WeakMap(),new Set())",
            Termination::Cancelled,
        ),
    ] {
        let (_, mut e) = engine(Opts::default());
        let mut page = Page::default();
        assert_eq!(
            e.run_script(&mut page, src.as_bytes(), 1000),
            Ok(Outcome::Normal)
        );
        let cb = e.retain_callback().unwrap().unwrap();
        e.clear_result().unwrap();
        assert!(e.result().unwrap().is_undefined());
        assert_eq!(
            e.run_callback(&mut page, &cb, &[Argument::Binding], 1000),
            Err(expected)
        );
    }
}

#[test]
fn raw_utf16_with_two_ropes() {
    let (_, mut e) = engine(Opts {
        stress: true,
        verify: true,
        ..Opts::default()
    });
    let mut p = Page::default();
    let setup =
        br#"(host=>host(9,'a'.repeat(128)+'\ud800','\udc00'+'b'.repeat(128))==='\udc00\0\ud800')"#;
    assert_eq!(e.run_script(&mut p, setup, 1000), Ok(Outcome::Normal));
    let init = e.retain_callback().unwrap().unwrap();
    let out = e
        .run_callback(&mut p, &init, &[Argument::Binding], 1)
        .unwrap();
    assert_eq!(complete(&mut e, &mut p, out), Outcome::Normal);
    assert_eq!(e.result().unwrap().as_bool(), Some(true));
    e.release_callback(init).unwrap();
}

#[test]
fn exceptions_cancellation_and_reuse() {
    let (_, mut e) = engine(Opts::default());
    let mut p = Page::default();
    assert_eq!(e.run_script(&mut p, b"Math.abs", 1000), Ok(Outcome::Normal));
    assert!(e.retain_callback().unwrap().is_none());
    let script =
        br#"((host,x) => { try {return host(x)} catch(e) {if(e instanceof TypeError)throw 42} })"#;
    assert_eq!(e.run_script(&mut p, script, 1000), Ok(Outcome::Normal));
    let callback = e.retain_callback().unwrap().unwrap();
    assert_eq!(
        e.run_callback(
            &mut p,
            &callback,
            &[Argument::Binding, Argument::Number(2.)],
            1000
        ),
        Ok(Outcome::Threw)
    );
    assert_eq!(e.result().unwrap().as_int(), Some(42));
    p.stop = true;
    assert_eq!(
        e.run_callback(
            &mut p,
            &callback,
            &[Argument::Binding, Argument::Number(0.)],
            1000
        ),
        Err(Termination::Cancelled)
    );
    p.stop = false;
    assert_eq!(
        e.run_callback(
            &mut p,
            &callback,
            &[Argument::Binding, Argument::Number(0.)],
            1000
        ),
        Ok(Outcome::Normal)
    );
    assert_eq!(e.result().unwrap().as_int(), Some(2));
    e.release_callback(callback).unwrap();
}

#[test]
fn binding_costs_and_abrupt_completion() {
    let (_, mut e) = engine(Opts::default());
    let mut p = Page::default();
    let src = br#"((host,code) => {
        if (code===4) Promise.resolve().then(()=>host(1,"old job"));
        try {return host(code)}
        catch(e) {return Boolean(e instanceof RangeError)}
    })"#;
    assert_eq!(e.run_script(&mut p, src, 1000), Ok(Outcome::Normal));
    let cb = e.retain_callback().unwrap().unwrap();
    let invoke = |e: &mut Engine, p: &mut Page, n: f64| {
        e.run_callback(p, &cb, &[Argument::Binding, Argument::Number(n)], 1000)
    };
    assert_eq!(invoke(&mut e, &mut p, 3.), Ok(Outcome::Suspended));
    assert_eq!(e.resume(&mut p, 1000), Ok(Outcome::Normal));
    assert_eq!(e.result().unwrap().as_bool(), Some(true));
    assert_eq!(invoke(&mut e, &mut p, 4.), Err(Termination::Cancelled));
    assert_eq!(invoke(&mut e, &mut p, 5.), Ok(Outcome::Normal));
    assert_eq!(e.result().unwrap().as_bool(), Some(true));
    assert!(p.value.is_empty());
    for n in [6., 7.] {
        assert_eq!(invoke(&mut e, &mut p, n), Ok(Outcome::Normal));
        let v = e.result().unwrap();
        assert!(if n == 6. {
            v.is_undefined()
        } else {
            v.is_null()
        });
    }
    assert_eq!(invoke(&mut e, &mut p, 1.), Ok(Outcome::Normal));
    assert_eq!(e.result().unwrap().as_bool(), Some(false));
    let args: Vec<_> = (0..=crate::interp::MAX_ARGUMENTS)
        .map(|_| Argument::Number(0.))
        .collect();
    assert_eq!(e.run_callback(&mut p, &cb, &args, 1000), Ok(Outcome::Threw));
    p.value = "z".repeat(crate::MAX_STRING + 1);
    assert_eq!(invoke(&mut e, &mut p, 8.), Ok(Outcome::Suspended));
    let oversize = core::mem::take(&mut p.value);
    assert_eq!(e.resume(&mut p, 1000), Ok(Outcome::Normal));
    assert_eq!(e.result().unwrap().as_bool(), Some(true));
    assert_eq!(
        e.run_callback(&mut p, &cb, &[Argument::Text(&oversize)], 1000),
        Ok(Outcome::Threw)
    );
    e.release_callback(cb).unwrap();
}

#[test]
fn fixed_buffer_binding_rechecks_after_collection_and_checks_ownership() {
    let (_, mut e) = engine(Opts {
        stress: true,
        verify: true,
        ..Opts::default()
    });
    let mut page = Page::default();
    let init = br#"((host,op)=>{
        if(op===13) return host(op);
        const b=new ArrayBuffer(5);
        new Uint8Array(b).set([1,2,3,4,5]);
        const a=new Uint16Array(b,2,1), d=new DataView(b,0,2);
        const c=host(op,a);
        if(!(c instanceof ArrayBuffer) || c.resizable || c.immutable) throw 1;
        new Uint8Array(b).fill(0);
        if(new Uint8Array(c).join()!=='3,4' || host(op,d).byteLength!==2 ||
           host(op,new Proxy(b,{}))!==null || host(op,42)!==null) throw 2;
        b.transfer();
        if(host(op,b).byteLength || host(op,a).byteLength || host(op,d).byteLength) throw 3;
        const fixed=c.transferToImmutable();
        if(new Uint8Array(host(op,fixed)).join()!=='3,4') throw 6;
        const r=new ArrayBuffer(1,{maxByteLength:2});
        for(const v of [r,new Uint8Array(r),new DataView(r)]) {
            try{host(op,v);throw 4}catch(e){if(!(e instanceof TypeError))throw e}
        }
        for(const key of [14,16]){
            try{host(key);throw 5}catch(e){if(!(e instanceof RangeError)) throw e}
        }
    })"#;
    assert_eq!(e.run_script(&mut page, init, u64::MAX), Ok(Outcome::Normal));
    let cb = e.retain_callback().unwrap().unwrap();
    let invoke = |e: &mut Engine, p: &mut Page, op| {
        e.run_callback(p, &cb, &[Argument::Binding, Argument::Number(op)], u64::MAX)
    };
    assert_eq!(invoke(&mut e, &mut page, 12.0), Ok(Outcome::Normal));
    assert_eq!(
        invoke(&mut e, &mut page, 13.0),
        Err(Termination::Fault(Fault::Bound))
    );
    e.release_callback(cb).unwrap();
}

#[test]
fn buffer_reply_rejects_unused_excess_capacity() {
    let (_, mut e) = engine(Opts::default());
    let mut page = Page::default();
    assert_eq!(
        e.run_script(&mut page, b"host=>host(15)", u64::MAX),
        Ok(Outcome::Normal)
    );
    let cb = e.retain_callback().unwrap().unwrap();
    assert_eq!(
        e.run_callback(&mut page, &cb, &[Argument::Binding], u64::MAX),
        Err(Termination::Fault(Fault::Bound))
    );
    e.release_callback(cb).unwrap();
}

#[test]
fn byte_callback_arguments_copy_sync_and_survive_suspension() {
    let (_, mut e) = engine(Opts {
        stress: true,
        verify: true,
        ..Opts::default()
    });
    let mut page = Page::default();
    assert_eq!(
        e.run_script(&mut page,br#"((b,n)=>{
            if(!(b instanceof ArrayBuffer) || b.resizable || b.immutable || b.byteLength!==n) throw 1;
            const a=new Uint8Array(b);
            if(a[0]!==255 || a[n-1]!==1) throw 2;
            a[0]=2;
        })"#,u64::MAX),
        Ok(Outcome::Normal)
    );
    let cb = e.retain_callback().unwrap().unwrap();
    let mut bytes = [255; 8193];
    *bytes.last_mut().unwrap() = 1;
    let result = e
        .run_callback(
            &mut page,
            &cb,
            &[
                Argument::Bytes(&bytes),
                Argument::Number(bytes.len() as f64),
            ],
            1,
        )
        .unwrap();
    assert_eq!(result, Outcome::Suspended);
    bytes.fill(0);
    assert_eq!(complete(&mut e, &mut page, result), Outcome::Normal);
    e.release_callback(cb).unwrap();
}

#[test]
fn byte_argument_deadline_releases_the_partial_copy_and_excess_input_faults() {
    let (budget, mut e) = engine(Opts::default());
    let mut host = super::run::TestHost::default();
    assert_eq!(
        e.run_script(&mut host, b"b=>print(b.byteLength)", u64::MAX),
        Ok(Outcome::Normal)
    );
    let cb = e.retain_callback().unwrap().unwrap();
    let input = [0; 8193];
    host.deadline = Some(host.clock + 3);
    assert_eq!(
        e.run_callback(&mut host, &cb, &[Argument::Bytes(&input)], u64::MAX),
        Err(Termination::Deadline)
    );
    assert!(host.out.is_empty());
    host.deadline = None;
    assert_eq!(
        e.run_callback(&mut host, &cb, &[Argument::Bytes(&input)], u64::MAX),
        Ok(Outcome::Normal)
    );
    assert_eq!(host.out, "8193\n");
    let large =
        td_alloc::BudgetVec::filled(&budget, crate::heap::binary::MAX_BUFFER + 1, 0u8).unwrap();
    assert_eq!(
        e.run_callback(&mut host, &cb, &[Argument::Bytes(&large)], u64::MAX),
        Err(Termination::Fault(Fault::Bound))
    );
    e.release_callback(cb).unwrap();
}

struct Relay {
    host: Page,
    suspensions: usize,
    inject: Option<Vec<u8>>,
    request: td_alloc::BudgetVec<u8>,
    reply: td_alloc::BudgetVec<u8>,
    units: td_alloc::BudgetVec<u16>,
}
impl Host for Relay {
    fn allow_compile_strings(&self) -> bool {
        false
    }
    fn random_u64(&mut self) -> u64 {
        1
    }
    fn print(&mut self, _: StrView<'_>) {}
    fn wall_time_ms(&mut self) -> i64 {
        0
    }
    fn now(&mut self) -> u64 {
        0
    }
    fn deadline(&self) -> Option<u64> {
        None
    }
    fn cancelled(&self) -> bool {
        false
    }
    fn binding(&mut self, call: &mut Binding<'_>) -> Result<Reply<'_>, BindingError> {
        if let Some(reply) = &self.inject {
            return call.decode_reply(reply, &mut self.units);
        }
        call.encode_request(&mut self.request)?;
        crate::serve_binding(
            &mut self.host,
            self.request.budget(),
            &self.request,
            &mut self.reply,
        )?;
        call.decode_reply(&self.reply, &mut self.units)
    }
}
impl Relay {
    fn new() -> Self {
        let budget = td_alloc::Budget::new(8 << 20).unwrap();
        Self {
            host: Page::default(),
            suspensions: 0,
            inject: None,
            request: td_alloc::BudgetVec::new(&budget).unwrap(),
            reply: td_alloc::BudgetVec::new(&budget).unwrap(),
            units: td_alloc::BudgetVec::new(&budget).unwrap(),
        }
    }
    fn run(&mut self, source: &str) -> Result<bool, Termination> {
        let (_, mut e) = engine(Opts {
            stress: self.inject.is_none(),
            verify: self.inject.is_none(),
            ..Opts::default()
        });
        let mut outcome = e.run_script(self, source.as_bytes(), 100_000)?;
        while outcome == Outcome::Suspended {
            outcome = e.resume(self, 100_000)?
        }
        assert_eq!(outcome, Outcome::Normal);
        let callback = e.retain_callback()?.unwrap();
        outcome = e.run_callback(self, &callback, &[Argument::Binding], 100_000)?;
        while outcome == Outcome::Suspended {
            self.suspensions += 1;
            outcome = e.resume(self, 100_000)?
        }
        assert_eq!(outcome, Outcome::Normal);
        Ok(e.result().unwrap().as_bool() == Some(true))
    }
}

#[test]
fn synchronous_binding_round_trips_without_heap_handles() {
    let mut relay = Relay::new();
    let source = r#"host=>{
       if (host(0)!==1 || !host(5) || host(6)!==undefined || host(7)!==null) return false;
       if (host(1,"caf\xe9")!=="caf\xe9" || host(8)!=="caf\xe9") return false;
       if (host(9,'a'.repeat(128)+'\ud800','\udc00'+'b'.repeat(128))!=='\udc00\0\ud800') return false;
       const a=new Uint8Array([8,7,6,5]);
       if (!Object.is(host(18,-0),-0) || !Number.isNaN(host(18,NaN)) || host(18,-Infinity)!==-Infinity) return false;
       const kinds=[{},[],new Date(),new Map(),new Set(),a.buffer,new DataView(a.buffer), a];
       if (kinds.map(x=>host(17,x)).join()!=="record,array,date,map,set,buffer,view,typed") return false;
       if (host(17,new Proxy({},{get(){throw 1}}))!==null || host(17,1n)!==null) return false;
       const b=host(12,new DataView(a.buffer,1,2));
       a[1]=0;
       if (!(b instanceof ArrayBuffer) || b.byteLength!==2 || new Uint8Array(b)[0]!==7) return false;
       if (host(12,a.subarray(1,2)).byteLength!==1 || host(12,{} )!==null) return false;
       a.buffer.transfer();
       if (host(12,a).byteLength!==0 || host(12,a.buffer).byteLength!==0 || host(20)!==false) return false;
       const resizable=new ArrayBuffer(0,{maxByteLength:4});
       for (const r of [resizable,new DataView(resizable),new Uint8Array(resizable)]) {
           try { host(12,r);return false } catch(e){ if (!(e instanceof TypeError))return false }
       }
       try { host(3);return false } catch(e) { if (!(e instanceof RangeError))return false }
       try { host(2);return false } catch(e) { if (!(e instanceof TypeError))return false }
       try { host(...new Array(65));return false } catch(e){ if (!(e instanceof RangeError))return false }
       const large=new Uint8Array(1<<23);
       if (host(12,large.subarray(1,3)).byteLength!==2) return false;
       try { host(12,large,large);return false } catch(e){ if (!(e instanceof RangeError))return false }
       return host(19)==="okay";
    }"#;
    assert_eq!(relay.run(source), Ok(true));
    assert!(relay.suspensions > 0);
    assert_eq!(relay.run("host=>host(4)"), Err(Termination::Cancelled));
    assert_eq!(
        relay.run("host=>host(10,new WeakMap(),new Set())"),
        Err(Termination::Fault(Fault::Corrupt))
    );
    assert_eq!(
        relay.run("host=>host(13)"),
        Err(Termination::Fault(Fault::Bound))
    );
    assert!(relay.reply.is_empty());
}

#[test]
fn binding_rejects_malformed_messages_before_dispatch_or_publication() {
    use td_alloc::{Budget, BudgetVec};
    let budget = Budget::new(8 << 10).unwrap();
    let mut reply = BudgetVec::new(&budget).unwrap();
    let mut host = Page::default();
    let mut verify = |request: &[u8]| {
        assert_eq!(
            crate::serve_binding(&mut host, &budget, request, &mut reply),
            Err(Termination::Fault(Fault::Corrupt))
        );
        assert!(reply.is_empty());
    };
    let valid = b"B\x01\x02\x01\0\0\0\0\0\0\0\0\x03\x02\0\0\0\0\xd8";
    for n in 0..valid.len() {
        verify(&valid[..n]);
    }
    verify(&[valid.as_slice(), &[0]].concat());
    for malformed in [
        b"B\x02\x00".as_slice(),
        b"B\x01\x41",
        b"B\x01\x01\xff",
        b"B\x01\x01\x02\xff\xff\xff\xff",
        b"B\x01\x01\x03\x01\0\0\0x",
        b"B\x01\x01\x09\x02\0\0\0x",
    ] {
        verify(malformed);
    }
    verify(&vec![0; crate::BINDING_BYTES + 1]);
    assert_eq!(host.calls, 0);
    crate::serve_binding(&mut host, &budget, valid, &mut reply).unwrap();
    assert_eq!(host.calls, 1);
    let tiny = Budget::with_reservation_limit(1024, 0).unwrap();
    let bad = b"B\x01\x02\x03\x02\0\0\0\0\0\xff";
    assert_eq!(
        crate::serve_binding(&mut host, &tiny, bad, &mut reply),
        Err(Termination::Fault(Fault::Corrupt))
    );
    host.stop = true;
    assert_eq!(
        crate::serve_binding(&mut host, &tiny, valid, &mut reply),
        Err(Termination::Cancelled)
    );
    assert!(reply.is_empty());
    assert_eq!(host.calls, 1);

    let mut relay = Relay::new();
    relay.units = BudgetVec::new(&tiny).unwrap();
    for bytes in [
        b"R\x02\0\0\0\0\0".as_slice(),
        b"R\x01\0\0\0",
        b"R\x01\0\0\0\0\x00x",
        b"R\x01\0\0\0\0\x04\0\0",
        b"R\x01\0\0\0\0\x05\x01\0\0\0\xff",
        b"R\x01\0\0\0\0\x06\x01\0\0\0x",
        b"R\x01\0\0\0\0\x06\x02\0\0\0ab!",
        b"R\x01\0\0\0\0\x07\x02\0\0\0ab!",
        b"R\x01\0\0\0\0\x07\x02\0\0\0x",
        b"R\x01\0\0\0\0\x08x",
        b"R\x01\0\0\0\0\x0a\xff",
        b"R\x01\0\0\0\0\xff",
    ] {
        relay.inject = Some(bytes.to_vec());
        assert_eq!(
            relay.run("host=>host(0)"),
            Err(Termination::Fault(Fault::Corrupt))
        );
    }
}

#[test]
fn binding_allowance_refusals_release_decoded_storage() {
    use td_alloc::{Budget, BudgetVec};
    let mut request = b"B\x01\x03\x01".to_vec();
    request.extend(12.0f64.to_le_bytes());
    request.extend(b"\x0b\x02\0\0\0ab\x03\x02\0\0\0\0\xd8");
    let mut success = false;
    for attempts in 0..32 {
        let budget = Budget::with_reservation_limit(16 << 10, attempts).unwrap();
        let used = budget.used();
        let mut host = Page::default();
        let mut out = BudgetVec::new(&budget).unwrap();
        match crate::serve_binding(&mut host, &budget, &request, &mut out) {
            Err(e) => {
                assert_eq!(e, Termination::OutOfMemory);
                assert!(out.is_empty());
            }
            Ok(()) => {
                assert_eq!(&*out, b"R\x01\0\0\0\0\x07\x02\0\0\0ab");
                success = true;
            }
        }
        drop(out);
        assert_eq!(budget.used(), used);
        if success {
            break;
        }
    }
    assert!(success);
}

#[test]
fn oversized_binding_reply_does_not_publish_a_header() {
    let budget = td_alloc::Budget::new(1024).unwrap();
    let mut reply = td_alloc::BudgetVec::new(&budget).unwrap();
    let mut arg = b"B\x01\x01\x01".to_vec();
    arg.extend(8f64.to_le_bytes());
    let mut host = Page {
        value: "x".repeat(crate::BINDING_BYTES),
        ..Page::default()
    };
    assert_eq!(
        crate::serve_binding(&mut host, &budget, &arg, &mut reply),
        Err(Termination::Fault(Fault::Bound))
    );
    assert!(reply.is_empty());
    assert_eq!(reply.capacity(), 0);
}
