//! Weak keyed collections (§24.3–4) and ephemeron reachability.
use super::run::{cases, engine, Opts, TestHost};
use crate::Outcome;

#[test]
fn weak_keys() {
    cases(&[
        ("let a={},b=Object.freeze({}),s=Symbol('x'),m=new WeakMap([[a,1],[b,2],[s,3],[Symbol.iterator,4]]);print(m.get(a),m.get(b),m.get(s),m.get(Symbol('x')),m.get(Symbol.iterator));print(m.set(a,undefined)===m,m.has(a),m.delete(s),m.delete(s))","1 2 3 undefined 4\ntrue true true false\n"),
        ("let a={},b=Symbol(),s=new WeakSet([a,b,a]);print(s.has(a),s.add(b)===s,s.has(b),s.delete(b),s.has(b),s.delete(a));print(s.size,s[Symbol.iterator],WeakSet[Symbol.species],Object.prototype.toString.call(s))","true true true true false true\nundefined undefined undefined [object WeakSet]\n"),
        ("let m=new WeakMap(),s=new WeakSet(),n=0;for(let k of [1,true,null,undefined,'x',Symbol.for('x')]){if(m.get(k)!==undefined||m.has(k)||m.delete(k)||s.has(k)||s.delete(k))throw 1;for(let f of [()=>m.set(k,1),()=>s.add(k),()=>m.getOrInsert(k,2),()=>m.getOrInsertComputed(k,()=>{throw 2})])try{f()}catch(e){if(e instanceof TypeError)n++}}print(n)","24\n"),
        ("let k=Symbol(),m=new WeakMap();print(m.getOrInsertComputed(k,x=>{m.set(x,4);return x===k?7:8}),m.getOrInsert(k,9),m.get(k));try{m.getOrInsertComputed(k,null)}catch(e){print(e.name)}","7 7 7\nTypeError\n"),
    ]);
}

#[test]
fn weak_protocols() {
    cases(&[
        ("class M extends WeakMap {get set(){print('set');return super.set}}let x={},m=new M([[x,1],[x,2]]);print(m instanceof M,m.get(x),Object.prototype.toString.call(m))","set\ntrue 2 [object WeakMap]\n"),
        ("function* g(){try{yield [0,1];yield null}finally{print('close')}}for(let C of [WeakMap,WeakSet])try{new C(g())}catch(e){print(e.name)}","close\nTypeError\nclose\nTypeError\n"),
        ("let m=new WeakMap(),s=new WeakSet(),n=0;for(let f of [()=>WeakMap(),()=>WeakSet(),()=>Map.prototype.get.call(m,{}),()=>Set.prototype.has.call(s,{}),()=>Set.prototype.union.call(s,s),()=>m.get.call(new Map(),{}),()=>s.has.call(new Set(),{}),()=>m.has.call(s,{})])try{f()}catch(e){if(e instanceof TypeError)n++}print(n)","8\n"),
    ]);
}

#[test]
fn ephemeron_chains_and_cycles() {
    for limit in [None, Some(0)] {
        let (_, mut e) = engine(Opts {
            verify: true,
            ..Opts::default()
        });
        let mut h = TestHost::default();
        let src = br#"
            let root={}, m=new WeakMap(), n=new WeakMap(), s=new WeakSet();
            (function(){
                let a=Symbol("a".repeat(41)), b={}, c={root}, d={};
                m.set(b,c).set(a,b).set(root,a);
                n.set(a,new WeakMap([[a,d]]));
                s.add(root).add(a).add(b).add(c).add(d);
                return c
            })()
        "#;
        assert_eq!(e.run_script(&mut h, src, u64::MAX), Ok(Outcome::Normal));
        let value = e.result().unwrap();
        assert!(value.object().is_some());
        assert_eq!(
            e.run_script(&mut h, b"void 0", u64::MAX),
            Ok(Outcome::Normal)
        );
        e.heap.mark_stack_limit = limit;
        e.heap.collect().unwrap();
        assert!(e.heap.check(value).is_ok());
        assert_eq!(
            e.run_script(
                &mut h,
                b"print(s.has(n.get(m.get(root)).get(m.get(root))),m.get(m.get(m.get(root))).root===root);root=null",
                u64::MAX
            ),
            Ok(Outcome::Normal)
        );
        assert_eq!(h.out, "true true\n");
        e.heap.collect().unwrap();
        assert!(e.heap.check(value).is_err());
    }
}

#[test]
fn weak_only_paths() {
    let (_, mut e) = engine(Opts {
        verify: true,
        ..Opts::default()
    });
    let mut h = TestHost::default();
    for src in [
        "let m=new WeakMap(),s=new WeakSet(); (function(){let k={},v={k};m.set(k,v);s.add(k);return v})()",
        "let key=Symbol();(function(){let v={};new WeakMap([[key,v]]);return v})()",
        "let weak=new WeakSet();(function(){let v=Symbol();weak.add(v);return v})()",
    ] {
        assert_eq!(
            e.run_script(&mut h, src.as_bytes(), u64::MAX),
            Ok(Outcome::Normal)
        );
        let v = e.result().unwrap();
        assert_eq!(
            e.run_script(&mut h, b"void 0", u64::MAX),
            Ok(Outcome::Normal)
        );
        e.heap.collect().unwrap();
        assert!(e.heap.check(v).is_err());
    }
}

#[test]
fn reverse_symbol_chain() {
    let (_, mut e) = engine(Opts {
        verify: true,
        ..Opts::default()
    });
    let mut h = TestHost::default();
    let src = br#"
        let map = new WeakMap(), holder;
        (function() {
            let next = {end:true};
            for (let i=0; i<10000; ++i) {
                let key = Symbol();
                map.set(key, next);
                next = key;
            }
            holder = {[next]: true};
        })()
    "#;
    assert_eq!(e.run_script(&mut h, src, u64::MAX), Ok(Outcome::Normal));
    e.heap.mark_stack_limit = Some(0);
    e.heap.collect().unwrap();
    let read = br#"
        (function() {
            let key = Object.getOwnPropertySymbols(holder)[0];
            for (let i=0; i<10000; ++i) key = map.get(key);
            return key
        })()
    "#;
    assert_eq!(e.run_script(&mut h, read, u64::MAX), Ok(Outcome::Normal));
    let end = e.result().unwrap();
    assert!(end.object().is_some());
    assert_eq!(
        e.run_script(&mut h, b"holder=null", u64::MAX),
        Ok(Outcome::Normal)
    );
    e.heap.collect().unwrap();
    assert!(e.heap.check(end).is_err());
}

#[test]
fn prune_weak_storage() {
    use super::heap::{budget, heap_with, KEY};
    use crate::heap::{
        collection::{Collection, Kind},
        object::Class,
    };
    for kind in [Kind::WeakMap, Kind::WeakSet] {
        let b = budget();
        let mut heap = heap_with(&b, false);
        let table = Collection::new(&b, kind).unwrap();
        let o = heap.alloc_class(None, Class::Collection(table)).unwrap();
        heap.push_register(o.into()).unwrap();
        for _ in 0..1000 {
            let key = heap.alloc_symbol(None).unwrap();
            heap.push_register(key.into()).unwrap();
        }
        let empty = b.used();
        for i in (1..heap.registers_len()).rev() {
            let key = heap.register(i).unwrap();
            let Class::Collection(t) = heap.class_mut(o).unwrap() else {
                panic!()
            };
            t.put(KEY, key, key).unwrap();
        }
        // Only the last inserted key survives, then none.
        heap.truncate_registers(2);
        heap.collect().unwrap();
        let Class::Collection(t) = heap.class(o).unwrap() else {
            panic!()
        };
        let key = heap.register(1).unwrap();
        assert_eq!(t.get(KEY, key), Some(key));
        let compact = t.at(1).is_none();
        heap.truncate_registers(1);
        heap.collect().unwrap();
        assert_eq!(b.used(), empty);
        assert!(compact);
    }
}

#[test]
fn incremental_weak_table_edits() {
    use super::heap::{budget, heap_with, KEY};
    use crate::heap::{
        collection::{Collection, Kind},
        object::Class,
    };
    let b = budget();
    let mut heap = heap_with(&b, false);
    heap.set_gc_threshold(usize::MAX);
    let mut chain = None;
    for _ in 0..2048 {
        chain = Some(heap.alloc_object(chain).unwrap());
    }
    heap.push_register(chain.unwrap().into()).unwrap();
    let table = Collection::new(&b, Kind::WeakMap).unwrap();
    let map = heap.alloc_class(None, Class::Collection(table)).unwrap();
    heap.push_register(map.into()).unwrap();
    let other = Collection::new(&b, Kind::WeakMap).unwrap();
    let unchanged = heap.alloc_class(None, Class::Collection(other)).unwrap();
    heap.push_register(unchanged.into()).unwrap();
    let k = heap.alloc_symbol(None).unwrap();
    let linked = heap.alloc_object(None).unwrap();
    let Class::Collection(t) = heap.class_mut(unchanged).unwrap() else {
        panic!()
    };
    t.put(KEY, k.into(), linked.into()).unwrap();
    let dead = heap.alloc_object(None).unwrap();
    let Class::Collection(t) = heap.class_mut(map).unwrap() else {
        panic!()
    };
    t.put(KEY, dead.into(), dead.into()).unwrap();
    heap.set_gc_threshold(0);
    heap.safepoint().unwrap();
    assert!(heap.marking);
    assert!(!heap.objects.revisit(unchanged.0.index));
    assert!(!heap.symbols.is_marked(k.0.index));
    heap.push_register(k.into()).unwrap();
    for _ in 0..12 {
        let fresh = heap.alloc_symbol(None).unwrap();
        let Class::Collection(t) = heap.class_mut(map).unwrap() else {
            panic!()
        };
        t.put(KEY, fresh.into(), fresh.into()).unwrap();
    }
    assert!(heap.marking);
    let value = heap.alloc_object(None).unwrap();
    let Class::Collection(t) = heap.class_mut(map).unwrap() else {
        panic!()
    };
    t.put(KEY, k.into(), value.into()).unwrap();
    for _ in 0..4096 {
        if !heap.marking {
            break;
        }
        heap.safepoint().unwrap();
    }
    assert!(!heap.marking);
    heap.verify().unwrap();
    assert_eq!(heap.proto(value), Ok(None));
    assert_eq!(heap.proto(linked), Ok(None));
    assert!(heap.proto(dead).is_err());
}

#[test]
fn dereference_keeps_until_checkpoint_or_cancellation() {
    let (_, mut e) = engine(Opts {
        verify: true,
        ..Opts::default()
    });
    let mut h = TestHost::default();
    assert_eq!(
        e.run_script(&mut h, b"let strong={}, ref=new WeakRef(strong)", 10000)
            .unwrap(),
        Outcome::Normal
    );
    e.heap.collect().unwrap();
    let mut out = e
        .run_script(
            &mut h,
            b"ref.deref();strong=null; Promise.resolve().then(()=>print(typeof ref.deref()))",
            1,
        )
        .unwrap();
    while out == Outcome::Suspended {
        e.heap.collect().unwrap();
        out = e.resume(&mut h, 3).unwrap();
    }
    assert_eq!(h.out, "object\n");
    e.heap.collect().unwrap();
    assert_eq!(
        e.run_script(
            &mut h,
            b"print(ref.deref());ref=new WeakRef({});for(;;){}",
            5000
        )
        .unwrap(),
        Outcome::Suspended
    );
    h.cancel = true;
    assert_eq!(e.resume(&mut h, 50000), Err(crate::Termination::Cancelled));
    h.cancel = false;
    e.heap.collect().unwrap();
    assert_eq!(
        e.run_script(&mut h, b"print(ref.deref())", 5000).unwrap(),
        Outcome::Normal
    );
    assert_eq!(h.out, "object\nundefined\nundefined\n");
}

#[test]
fn pending_registry_does_not_root_its_owner() {
    let (_, mut e) = engine(Opts::default());
    let mut h = TestHost::default();
    assert_eq!(
        e.run_script(
            &mut h,
            b"let r=new FinalizationRegistry(print); r.register({},'gone')",
            10000
        )
        .unwrap(),
        Outcome::Normal
    );
    e.heap.collect().unwrap();
    assert_eq!(
        e.run_script(&mut h, b"r=null", 1000).unwrap(),
        Outcome::Normal
    );
    e.heap.collect().unwrap();
    e.heap.verify().unwrap();
    assert_eq!(e.run_cleanup(&mut h, 1).unwrap(), None);
}

#[test]
fn incremental_registry_write_and_cleanup_links() {
    use super::heap::{budget, heap_with};
    use crate::heap::object::{Cell, Class};
    use crate::Value;
    let b = budget();
    let mut h = heap_with(&b, false);
    h.set_gc_threshold(usize::MAX);
    let mut chain = None;
    for _ in 0..2048 {
        chain = Some(h.alloc_object(chain).unwrap());
    }
    h.push_register(chain.unwrap().into()).unwrap();
    let callback = h.alloc_object(None).unwrap();
    let reg = h
        .alloc_class(
            None,
            Class::Registry {
                callback: callback.into(),
                cells: td_alloc::BudgetVec::new(&b).unwrap(),
                pending: 0,
                next: None,
            },
        )
        .unwrap();
    h.push_register(reg.into()).unwrap();
    let held = h.alloc_object(None).unwrap();
    let key = h.alloc_symbol(None).unwrap();
    h.set_gc_threshold(0);
    h.safepoint().unwrap();
    assert!(h.marking);
    let Class::Registry { cells, .. } = h.class_mut(reg).unwrap() else {
        panic!()
    };
    cells
        .try_push(Cell {
            target: key.into(),
            held: held.into(),
            token: key.into(),
        })
        .unwrap();
    for _ in 0..4096 {
        if !h.marking {
            break;
        }
        h.safepoint().unwrap();
    }
    assert!(!h.marking);
    h.verify().unwrap();
    let Class::Registry { cells, next, .. } = h.class_mut(reg).unwrap() else {
        panic!()
    };
    assert_eq!(cells[0].token, Value::UNDEFINED);
    *next = Some(reg.0.index);
    assert!(h.verify().is_err());
    let Class::Registry { next, .. } = h.class_mut(reg).unwrap() else {
        panic!()
    };
    *next = None;
    assert_eq!(
        h.take_cleanup().unwrap(),
        Some((callback.into(), held.into()))
    );
    let Class::Registry { cells, .. } = h.class(reg).unwrap() else {
        panic!()
    };
    assert_eq!(cells.capacity(), 0);
    h.verify().unwrap();
}

#[test]
fn cleanup_moves_an_unscanned_cell_before_the_resume_offset() {
    use super::heap::{budget, heap_with};
    use crate::heap::object::{Cell, Class};
    use crate::Value;
    let b = budget();
    let mut h = heap_with(&b, false);
    h.set_gc_threshold(usize::MAX);
    let callback = h.alloc_object(None).unwrap();
    let dead = h.alloc_object(None).unwrap();
    let held = h.alloc_object(None).unwrap();
    let mut cells = td_alloc::BudgetVec::filled(
        &b,
        1025,
        Cell {
            target: callback.into(),
            held: Value::NULL,
            token: Value::UNDEFINED,
        },
    )
    .unwrap();
    cells[0].target = dead.into();
    cells[1024].held = held.into();
    let registry = h
        .alloc_class(
            None,
            Class::Registry {
                callback: callback.into(),
                cells,
                pending: 0,
                next: None,
            },
        )
        .unwrap();
    h.push_register(registry.into()).unwrap();
    h.collect().unwrap();
    h.set_gc_threshold(0);
    h.safepoint().unwrap();
    assert!(h.marking);
    assert!(!h.objects.is_marked(held.0.index));
    assert_eq!(
        h.take_cleanup().unwrap(),
        Some((callback.into(), Value::NULL))
    );
    for _ in 0..4 {
        if !h.marking {
            break;
        }
        h.safepoint().unwrap();
    }
    assert!(!h.marking);
    h.verify().unwrap();
    assert_eq!(h.proto(held), Ok(None));
}
