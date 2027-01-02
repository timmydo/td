//! The heap and its collector (td-js/DESIGN.md, "Values and the heap",
//! "Collection", "Strings"), one test per invariant, and a reachability
//! walk of the tests' own that holds a collection exact.

use crate::heap::object::{Class, PropertyCache, Props};
use crate::heap::Edge;
use crate::{
    Attrs, Counts, Fault, Heap, HeapOptions, ObjRef, PropertyKey, StrView, Termination, Value,
    MAX_SHAPE_PROPERTIES, MAX_STRING, MAX_TRANSITIONS,
};
use td_alloc::{Budget, BudgetVec};

pub(crate) const KEY: [u64; 2] = [0x5EED_0000_0000_0011, 0x5EED_0000_0000_0012];

pub(crate) fn heap_with(budget: &Budget, stress: bool) -> Heap {
    let mut options = HeapOptions::new(KEY);
    options.stress = stress;
    options.verify = true;
    Heap::new(budget, options).unwrap()
}

pub(crate) fn budget() -> Budget {
    Budget::new(256 << 20).unwrap()
}

const STALE: Termination = Termination::Fault(Fault::StaleHandle);

pub(crate) fn key(heap: &mut Heap, name: &str) -> PropertyKey {
    PropertyKey::String(heap.intern_str(name).unwrap())
}

/// What the roots reach, by a walk of the tests' own, not the collector's.
pub(crate) fn reachable(heap: &Heap) -> Counts {
    let mut seen = [
        vec![false; heap.objects.len() as usize],
        vec![false; heap.strings.len() as usize],
        vec![false; heap.symbols.len() as usize],
        vec![false; heap.shapes.len() as usize],
        vec![false; heap.envs.len() as usize],
    ];
    let mut stack: Vec<Edge> = vec![Edge::Shape(heap.root_shape)];
    for index in 0..heap.roots.len() {
        if let Some(&v) = heap.roots.live_at(index) {
            stack.push(Edge::Value(v));
        }
    }
    stack.extend(heap.locals.iter().map(|&(v, _)| Edge::Value(v)));
    stack.extend(heap.registers.iter().map(|&v| Edge::Value(v)));
    while let Some(edge) = stack.pop() {
        let (arena, index) = match edge {
            Edge::Value(v) => {
                if let Some(r) = v.object() {
                    (0, r.0.index)
                } else if let Some(r) = v.string() {
                    (1, r.0.index)
                } else if let Some(r) = v.symbol() {
                    (2, r.0.index)
                } else {
                    continue;
                }
            }
            Edge::Shape(r) => (3, r.0.index),
            Edge::Env(r) => (4, r.0.index),
        };
        if std::mem::replace(&mut seen[arena][index as usize], true) {
            continue;
        }
        match arena {
            0 => {
                let o = heap.objects.live_at(index).unwrap();
                match &o.props {
                    Props::Shaped(s, _) => stack.push(Edge::Shape(*s)),
                    Props::Dict(d) => stack.extend(
                        d.entries
                            .iter()
                            .filter_map(|e| e.key)
                            .map(|k| Edge::Value(k.value())),
                    ),
                }
                if let Some(p) = o.proto {
                    stack.push(Edge::Value(p.into()));
                }
                if let Class::Closure { env: Some(env), .. } = o.class {
                    stack.push(Edge::Env(env));
                }
                for slot in 0..o.len {
                    stack.push(Edge::Value(o.slot(slot).unwrap()));
                }
            }
            2 => {
                if let Some(d) = heap.symbols.live_at(index).unwrap().description {
                    stack.push(Edge::Value(d.into()));
                }
            }
            3 => {
                let s = heap.shapes.live_at(index).unwrap();
                if let Some(p) = s.parent {
                    stack.push(Edge::Shape(p));
                }
                if let Some(k) = s.key {
                    stack.push(Edge::Value(k.value()));
                }
            }
            4 => {
                let e = heap.envs.live_at(index).unwrap();
                if let Some(p) = e.parent {
                    stack.push(Edge::Env(p));
                }
                stack.extend(e.slots.iter().map(|&v| Edge::Value(v)));
            }
            _ => {}
        }
    }
    let count = |s: &Vec<bool>| s.iter().filter(|&&b| b).count() as u32;
    Counts {
        objects: count(&seen[0]),
        strings: count(&seen[1]),
        symbols: count(&seen[2]),
        shapes: count(&seen[3]),
        envs: count(&seen[4]),
    }
}

/// After a full collection the heap holds exactly what its roots reach.
#[track_caller]
pub(crate) fn assert_exact(heap: &mut Heap) {
    heap.collect().unwrap();
    heap.verify().unwrap();
    assert_eq!(heap.counts(), reachable(heap));
}

/// A reference kept past its referent's life fails its check, and so
/// does it after the slot is reused: the generation moved on ("Values and
/// the heap").
#[test]
fn stale_handles_fail_their_check() {
    let b = budget();
    let mut heap = heap_with(&b, false);
    let k = key(&mut heap, "x");
    let k_root = heap.root(k.value()).unwrap();
    let dead = heap.alloc_object(None).unwrap();
    heap.define_own(dead, k, Value::int(1), Attrs::DEFAULT)
        .unwrap();
    heap.collect().unwrap();
    assert_eq!(heap.get_own(dead, k), Err(STALE));
    assert_eq!(heap.check(dead.into()), Err(STALE));
    assert_eq!(
        heap.define_own(dead, k, Value::int(2), Attrs::DEFAULT),
        Err(STALE)
    );
    assert_eq!(heap.root(dead.into()).unwrap_err(), STALE);
    // The slot is reused by the next object, at the next generation.
    let fresh = heap.alloc_object(None).unwrap();
    assert_eq!(fresh.raw().index(), dead.raw().index());
    assert_eq!(fresh.raw().generation(), dead.raw().generation() + 1);
    assert_eq!(heap.get_own(dead, k), Err(STALE));
    assert_eq!(heap.get_own(fresh, k), Ok(None));
    // A live object holding the stale reference is refused.
    assert_eq!(heap.set_own(fresh, k, dead.into()), Err(STALE));
    heap.unroot(k_root).unwrap();
}

/// A slot whose generation would wrap is retired, never reused, so no
/// reference to any of its 65,536 lives ever names a later one.
#[test]
fn spent_generations_retire_their_slot() {
    let b = budget();
    let mut heap = heap_with(&b, false);
    heap.verify_each = false;
    let first = heap.alloc_object(None).unwrap();
    let index = first.raw().index();
    let mut last = first;
    for gen in 0..=u16::MAX {
        let o = if gen == 0 {
            first
        } else {
            heap.alloc_object(None).unwrap()
        };
        assert_eq!((o.raw().index(), o.raw().generation()), (index, gen));
        last = o;
        heap.collect().unwrap();
    }
    assert_eq!(heap.stats().retired, 1);
    heap.verify().unwrap();
    let next = heap.alloc_object(None).unwrap();
    assert_ne!(next.raw().index(), index);
    assert_eq!(heap.check(first.into()), Err(STALE));
    assert_eq!(heap.check(last.into()), Err(STALE));
    assert!(heap.check(next.into()).is_ok());
}

/// A handle one heap gave out is refused by another ("Values and the
/// heap": heap identity).
#[test]
fn handles_from_another_heap_are_refused() {
    let b = budget();
    let mut a = heap_with(&b, false);
    let mut c = heap_with(&b, false);
    assert_ne!(a.id(), c.id());
    let o = a.alloc_object(None).unwrap();
    let rooted = a.root(o.into()).unwrap();
    let foreign = Termination::Fault(Fault::ForeignHandle);
    // The other heap has a live root at the same slot, so only identity
    // tells them apart.
    let theirs = c.root(Value::int(7)).unwrap();
    assert_eq!(c.rooted(&rooted), Err(foreign));
    assert_eq!(c.set_rooted(&rooted, Value::NULL), Err(foreign));
    let scope = a.open_scope().unwrap();
    let local = a.local(&scope, o.into()).unwrap();
    let their_scope = c.open_scope().unwrap();
    let _their_local = c.local(&their_scope, Value::int(1)).unwrap();
    assert_eq!(c.get_local(local), Err(foreign));
    assert_eq!(c.set_local(local, Value::NULL), Err(foreign));
    assert_eq!(c.local(&scope, Value::NULL), Err(foreign));
    assert_eq!(c.close_scope(&scope), Err(foreign));
    assert_eq!(c.unroot(rooted), Err(foreign));
    assert_eq!(c.rooted(&theirs), Ok(Value::int(7)));
    c.close_scope(&their_scope).unwrap();
}

/// The host's root table keeps a value until unrooted; the handle is then
/// stale ("Collection": the host's rooted handles).
#[test]
fn rooted_values_live_until_unrooted() {
    let b = budget();
    let mut heap = heap_with(&b, false);
    let o = heap.alloc_object(None).unwrap();
    let r = heap.root(o.into()).unwrap();
    heap.collect().unwrap();
    assert_eq!(heap.rooted(&r), Ok(o.into()));
    assert!(heap.check(o.into()).is_ok());
    let s = heap.alloc_str("kept").unwrap();
    heap.set_rooted(&r, s.into()).unwrap();
    heap.collect().unwrap();
    assert_eq!(heap.check(o.into()), Err(STALE));
    assert!(matches!(heap.string(s), Ok(StrView::Latin1(b"kept"))));
    let again = heap.root(Value::TRUE).unwrap();
    heap.unroot(r).unwrap();
    heap.collect().unwrap();
    assert_eq!(heap.string(s).unwrap_err(), STALE);
    assert_eq!(heap.rooted(&again), Ok(Value::TRUE));
    // An unrooted handle's slot is reused at a later generation; the old
    // handle is stale, not the new root.
    let r2 = heap.root(Value::FALSE).unwrap();
    assert_eq!(heap.rooted(&r2), Ok(Value::FALSE));
    assert_eq!(heap.counts(), reachable(&heap));
}

/// Handle scopes root values for Rust code across allocation, nest, and
/// release their locals when closed ("Collection": built-ins keep no
/// value in a Rust local across an allocation).
#[test]
fn handle_scopes_root_and_release() {
    let b = budget();
    let mut heap = heap_with(&b, true);
    let outer = heap.open_scope().unwrap();
    let o = heap.alloc_object(None).unwrap();
    let lo = heap.local(&outer, o.into()).unwrap();
    let inner = heap.open_scope().unwrap();
    let s = heap.alloc_str("inner").unwrap();
    let ls = heap.local(&inner, s.into()).unwrap();
    let order = Termination::Fault(Fault::ScopeOrder);
    heap.alloc_object(None).unwrap(); // collects (stress)
    assert_eq!(heap.get_local(lo), Ok(o.into()));
    assert_eq!(heap.get_local(ls), Ok(s.into()));
    heap.close_scope(&inner).unwrap();
    assert_eq!(heap.close_scope(&inner), Err(order), "closed twice");
    assert_eq!(heap.local(&inner, Value::NULL), Err(order));
    heap.collect().unwrap();
    // The inner local is gone, the outer kept.
    assert_eq!(heap.get_local(ls), Err(STALE));
    assert_eq!(heap.string(s).unwrap_err(), STALE);
    assert_eq!(heap.get_local(lo), Ok(o.into()));
    // A later scope reusing the index does not revive the old local.
    let again = heap.open_scope().unwrap();
    let l2 = heap.local(&again, Value::int(3)).unwrap();
    assert_eq!(heap.get_local(ls), Err(STALE));
    assert_eq!(heap.get_local(l2), Ok(Value::int(3)));
    heap.set_local(l2, Value::int(4)).unwrap();
    assert_eq!(heap.get_local(l2), Ok(Value::int(4)));
    // Rooting into the outer scope while an inner one is open is refused,
    // and changes nothing.
    assert_eq!(heap.local(&outer, Value::int(5)), Err(order));
    assert_eq!(heap.get_local(l2), Ok(Value::int(4)));
    // Closing the outer scope closes the inner one left open too, as a
    // built-in's error path leaves it.
    heap.close_scope(&outer).unwrap();
    assert_eq!(heap.get_local(l2), Err(STALE));
    assert_eq!(heap.close_scope(&again), Err(order));
    assert_eq!(heap.local(&again, Value::NULL), Err(order));
    assert_eq!(heap.get_local(lo), Err(STALE));
    assert!(heap.scopes.is_empty() && heap.locals.is_empty());
    assert_exact(&mut heap);
    assert_eq!(heap.counts().objects, 0);
}

/// The register stack is a root, traced up to its length.
#[test]
fn registers_are_roots() {
    let b = budget();
    let mut heap = heap_with(&b, true);
    let o = heap.alloc_object(None).unwrap();
    let i = heap.push_register(o.into()).unwrap();
    let s = heap.alloc_str("r").unwrap();
    heap.push_register(s.into()).unwrap();
    heap.collect().unwrap();
    assert_eq!(heap.register(i), Ok(o.into()));
    heap.truncate_registers(1);
    heap.collect().unwrap();
    assert_eq!(heap.string(s).unwrap_err(), STALE);
    assert_eq!(heap.register(1), Err(Termination::Fault(Fault::Bound)));
    heap.set_register(0, Value::NULL).unwrap();
    heap.collect().unwrap();
    assert_eq!(heap.check(o.into()), Err(STALE));
    assert_eq!(heap.registers_len(), 1);
}

/// A cycle nothing reaches is collected; one a root reaches is kept
/// whole ("Collection").
#[test]
fn cycles_are_collected() {
    let b = budget();
    let mut heap = heap_with(&b, false);
    let next = key(&mut heap, "next");
    let keep = heap.root(next.value()).unwrap();
    let a = heap.alloc_object(None).unwrap();
    let ra = heap.root(a.into()).unwrap();
    let c = heap.alloc_object(Some(a)).unwrap();
    heap.define_own(a, next, c.into(), Attrs::DEFAULT).unwrap();
    heap.define_own(c, next, a.into(), Attrs::DEFAULT).unwrap();
    assert_exact(&mut heap);
    assert_eq!(heap.counts().objects, 2);
    assert_eq!(heap.proto(c), Ok(Some(a)));
    heap.unroot(ra).unwrap();
    assert_exact(&mut heap);
    assert_eq!(heap.counts().objects, 0);
    assert_eq!(heap.counts().shapes, 1, "only the root shape");
    heap.unroot(keep).unwrap();
}

/// Strings are Latin-1 while every unit fits, else UTF-16; no longer
/// than MAX_STRING ("Strings").
#[test]
fn strings_narrow_to_latin1() {
    let b = budget();
    let mut heap = heap_with(&b, false);
    let a = heap.alloc_str("caf\u{e9}").unwrap();
    assert!(matches!(heap.string(a), Ok(StrView::Latin1(b"caf\xe9"))));
    let e = heap.alloc_str("\u{20ac}1").unwrap();
    assert!(matches!(
        heap.string(e),
        Ok(StrView::Utf16(&[0x20ac, 0x31]))
    ));
    let n = heap
        .alloc_string(StrView::Utf16(&[0x68, 0xFF, 0x69]))
        .unwrap();
    assert!(matches!(
        heap.string(n),
        Ok(StrView::Latin1(&[0x68, 0xFF, 0x69]))
    ));
    let lone = heap.alloc_string(StrView::Utf16(&[0xD800])).unwrap();
    assert!(matches!(heap.string(lone), Ok(StrView::Utf16(&[0xD800]))));
    let empty = heap.alloc_str("").unwrap();
    assert!(heap.string(empty).unwrap().is_empty());
    let long = vec![b'a'; MAX_STRING + 1];
    assert_eq!(
        heap.alloc_string(StrView::Latin1(&long)),
        Err(Termination::Fault(Fault::Bound))
    );
    let fits = heap
        .alloc_string(StrView::Latin1(&long[..MAX_STRING]))
        .unwrap();
    assert_eq!(heap.string(fits).unwrap().len(), MAX_STRING);
    heap.verify().unwrap();
}

/// Atoms: one per contents, whatever the representation it was asked in;
/// weak, so an atom nothing holds is collected and the table rebuilt
/// ("Strings": interned atoms compared by identity).
#[test]
fn atoms_are_unique_and_weak() {
    let b = budget();
    let mut heap = heap_with(&b, false);
    let a = heap.intern_str("length").unwrap();
    let ra = heap.root(a.into()).unwrap();
    assert_eq!(heap.intern_str("length"), Ok(a));
    let copy = heap
        .alloc_string(StrView::Utf16(&"length".encode_utf16().collect::<Vec<_>>()))
        .unwrap();
    assert!(!heap.is_atom(copy).unwrap());
    assert_eq!(heap.intern(copy), Ok(a));
    let other = heap.alloc_str("caf\u{e9}").unwrap();
    let ro = heap.root(other.into()).unwrap();
    let atom = heap.intern(other).unwrap();
    assert_eq!(atom, other, "a string with no atom becomes it");
    assert_eq!(heap.intern_str("caf\u{e9}"), Ok(other));
    // Many atoms grow the table; dropping them shrinks the count.
    for i in 0..1000 {
        heap.intern_str(&format!("name{i}")).unwrap();
    }
    assert_eq!(heap.atom_count, 1002);
    heap.verify().unwrap();
    assert_exact(&mut heap);
    assert_eq!(heap.atom_count, 2);
    assert_eq!(heap.intern_str("length"), Ok(a));
    heap.unroot(ra).unwrap();
    heap.unroot(ro).unwrap();
    assert_exact(&mut heap);
    assert_eq!(heap.atom_count, 0);
    assert_eq!(heap.counts().strings, 0);
    // A probe compares contents, not only hashes.
    let a = heap.intern_str("one").unwrap();
    let ra = heap.root(a.into()).unwrap();
    let units: Vec<u16> = "two".encode_utf16().collect();
    assert_eq!(
        heap.find_atom(heap.str_ref(a).unwrap().hash, StrView::Utf16(&units)),
        None
    );
    heap.unroot(ra).unwrap();
    // A long name (past the lookup buffer) still interns to one atom.
    let long = "x".repeat(200);
    let l1 = heap.intern_str(&long).unwrap();
    let r1 = heap.root(l1.into()).unwrap();
    assert_eq!(heap.intern_str(&long), Ok(l1));
    heap.unroot(r1).unwrap();
}

/// A string property key must be an atom (keys compare by identity).
#[test]
fn keys_must_be_atoms() {
    let b = budget();
    let mut heap = heap_with(&b, false);
    let o = heap.alloc_object(None).unwrap();
    let s = heap.alloc_str("k").unwrap();
    assert_eq!(
        heap.define_own(o, PropertyKey::String(s), Value::NULL, Attrs::DEFAULT),
        Err(Termination::Fault(Fault::NotAtom))
    );
    let sym = heap.alloc_symbol(None).unwrap();
    let o = heap.alloc_object(None).unwrap();
    heap.define_own(o, PropertyKey::Symbol(sym), Value::TRUE, Attrs::DEFAULT)
        .unwrap();
    assert_eq!(
        heap.get_own(o, PropertyKey::Symbol(sym)),
        Ok(Some((Value::TRUE, Attrs::DEFAULT)))
    );
}

/// Objects given the same keys in the same order share one shape;
/// transitions are weak, so shapes die with the objects using them.
#[test]
fn shapes_are_shared_and_weak() {
    let b = budget();
    let mut heap = heap_with(&b, false);
    let scope = heap.open_scope().unwrap();
    let ks: Vec<_> = ["a", "b", "c", "d", "e", "f"]
        .iter()
        .map(|n| {
            let k = key(&mut heap, n);
            heap.local(&scope, k.value()).unwrap();
            k
        })
        .collect();
    let mut objs = Vec::new();
    for _ in 0..10 {
        let o = heap.alloc_object(None).unwrap();
        heap.local(&scope, o.into()).unwrap();
        for (i, &k) in ks.iter().enumerate() {
            heap.define_own(o, k, Value::int(i as i32), Attrs::DEFAULT)
                .unwrap();
        }
        objs.push(o);
    }
    let shape_of = |heap: &Heap, o: ObjRef| match heap.obj(o).unwrap().props {
        Props::Shaped(s, _) => s,
        Props::Dict(_) => panic!("dictionary"),
    };
    let s0 = shape_of(&heap, objs[0]);
    assert!(objs.iter().all(|&o| shape_of(&heap, o) == s0));
    assert_exact(&mut heap);
    assert_eq!(heap.counts().shapes, 1 + ks.len() as u32);
    // The same key with other attributes is another transition.
    let ro = Attrs::new(Attrs::ENUMERABLE);
    let p = heap.alloc_object(None).unwrap();
    heap.local(&scope, p.into()).unwrap();
    let q = heap.alloc_object(None).unwrap();
    heap.local(&scope, q.into()).unwrap();
    heap.define_own(p, ks[0], Value::TRUE, Attrs::DEFAULT)
        .unwrap();
    heap.define_own(q, ks[0], Value::FALSE, ro).unwrap();
    assert_ne!(shape_of(&heap, p), shape_of(&heap, q));
    assert!(!heap.is_dictionary(q).unwrap());
    assert_eq!(heap.get_own(q, ks[0]), Ok(Some((Value::FALSE, ro))));
    assert_eq!(
        heap.get_own(p, ks[0]),
        Ok(Some((Value::TRUE, Attrs::DEFAULT)))
    );
    assert_exact(&mut heap);
    assert_eq!(heap.counts().shapes, 1 + ks.len() as u32 + 1);
    // Another order is another chain, sharing the prefix.
    let o = heap.alloc_object(None).unwrap();
    heap.local(&scope, o.into()).unwrap();
    for &k in [ks[0], ks[2]].iter() {
        heap.define_own(o, k, Value::NULL, Attrs::DEFAULT).unwrap();
    }
    assert_exact(&mut heap);
    assert_eq!(heap.counts().shapes, 1 + ks.len() as u32 + 2);
    // Values and order read back; inline and overflow slots alike.
    let mut keys = BudgetVec::new(&b).unwrap();
    heap.own_keys(objs[3], &mut keys).unwrap();
    assert_eq!(keys.as_slice(), ks.as_slice());
    for (i, &k) in ks.iter().enumerate() {
        assert_eq!(
            heap.get_own(objs[3], k),
            Ok(Some((Value::int(i as i32), Attrs::DEFAULT)))
        );
    }
    heap.close_scope(&scope).unwrap();
    assert_exact(&mut heap);
    assert_eq!(heap.counts().shapes, 1);
}

#[test]
fn repeated_property_layouts_still_share_after_the_root_saturates() {
    let b = budget();
    let mut heap = heap_with(&b, false);
    let keep = heap.open_scope().unwrap();
    for i in 0..MAX_TRANSITIONS {
        let k = key(&mut heap, &format!("prefix{i}"));
        let obj = heap.alloc_object(None).unwrap();
        heap.local(&keep, obj.into()).unwrap();
        heap.define_own(obj, k, Value::NULL, Attrs::DEFAULT)
            .unwrap();
    }
    let keys = ["point", "width", "height", "fill"].map(|name| {
        let k = key(&mut heap, name);
        heap.local(&keep, k.value()).unwrap();
        k
    });
    let batch = heap.open_scope().unwrap();
    for n in 0..512 {
        let point = heap.alloc_object(None).unwrap();
        heap.local(&batch, point.into()).unwrap();
        for k in keys {
            heap.define_own(point, k, Value::int(n), Attrs::DEFAULT)
                .unwrap();
            assert_eq!(
                heap.get_own(point, k).unwrap(),
                Some((Value::int(n), Attrs::DEFAULT))
            );
        }
    }
    assert_exact(&mut heap);
    assert_eq!(
        heap.counts().shapes,
        1 + MAX_TRANSITIONS + keys.len() as u32
    );
    heap.close_scope(&batch).unwrap();
    assert_exact(&mut heap);
    assert_eq!(heap.counts().shapes, 1 + MAX_TRANSITIONS);
    let point = heap.alloc_object(None).unwrap();
    heap.local(&keep, point.into()).unwrap();
    for k in keys {
        heap.define_own(point, k, Value::FALSE, Attrs::DEFAULT)
            .unwrap();
        assert_eq!(
            heap.get_own(point, k).unwrap(),
            Some((Value::FALSE, Attrs::DEFAULT))
        );
    }
    heap.close_scope(&keep).unwrap();
    assert_exact(&mut heap);
    assert_eq!(heap.counts().shapes, 1);
}

/// A shape records at most MAX_TRANSITIONS in its linked list.
#[test]
fn transitions_are_bounded() {
    let b = budget();
    let mut heap = heap_with(&b, false);
    let scope = heap.open_scope().unwrap();
    let n = MAX_TRANSITIONS + 6;
    let mut objs = Vec::new();
    for i in 0..n {
        let k = key(&mut heap, &format!("t{i}"));
        let o = heap.alloc_object(None).unwrap();
        heap.local(&scope, o.into()).unwrap();
        heap.define_own(o, k, Value::int(i as i32), Attrs::DEFAULT)
            .unwrap();
        objs.push((o, k));
    }
    assert_eq!(
        heap.shapes.get(heap.root_shape.0).unwrap().children,
        MAX_TRANSITIONS
    );
    heap.verify().unwrap();
    for (i, &(o, k)) in objs.iter().enumerate() {
        assert_eq!(
            heap.get_own(o, k),
            Ok(Some((Value::int(i as i32), Attrs::DEFAULT)))
        );
    }
    // Releasing them unlinks every transition.
    heap.close_scope(&scope).unwrap();
    assert_exact(&mut heap);
    assert_eq!(heap.shapes.get(heap.root_shape.0).unwrap().children, 0);
}

#[test]
fn overflow_stays_reachable_across_a_refused_dictionary_then_retry() {
    let b = budget();
    let mut heap = heap_with(&b, false);
    let scope = heap.open_scope().unwrap();
    let owner = heap.alloc_object(None).unwrap();
    heap.local(&scope, owner.into()).unwrap();
    let first = key(&mut heap, "p0");
    for i in 0..crate::heap::object::INLINE_SLOTS {
        let k = key(&mut heap, &format!("p{i}"));
        heap.define_own(owner, k, Value::TRUE, Attrs::DEFAULT)
            .unwrap();
    }
    let extra = key(&mut heap, "extra");
    let child = heap.alloc_object(None).unwrap();
    heap.define_own(owner, extra, child.into(), Attrs::DEFAULT)
        .unwrap();
    let expected = Ok(Some((child.into(), Attrs::DEFAULT)));
    heap.collect().unwrap();
    let pressure = b.charge(b.limit() - b.used()).unwrap();
    assert_eq!(heap.delete_own(owner, first), Err(Termination::OutOfMemory));
    drop(pressure);
    assert!(!heap.is_dictionary(owner).unwrap());
    assert_exact(&mut heap);
    assert_eq!(heap.get_own(owner, extra), expected);
    assert_eq!(heap.delete_own(owner, first), Ok(true));
    assert!(heap.is_dictionary(owner).unwrap());
    assert_exact(&mut heap);
    assert_eq!(heap.get_own(owner, extra), expected);
    heap.close_scope(&scope).unwrap();
}

#[test]
fn ordinary_objects_leave_room_for_their_live_roots() {
    let b = Budget::new(2560 << 10).unwrap();
    let mut heap = heap_with(&b, false);
    let scope = heap.open_scope().unwrap();
    for _ in 0..10_000 {
        let o = heap.alloc_object(None).unwrap();
        heap.local(&scope, o.into()).unwrap();
    }
    heap.collect().unwrap();
    assert_eq!(heap.counts().objects, 10_000);
    heap.close_scope(&scope).unwrap();
    assert_exact(&mut heap);
}

/// Past MAX_SHAPE_PROPERTIES an object keeps its own dictionary, its
/// keys still in order; a delete or an attribute change does too.
#[test]
fn dictionaries_keep_order() {
    let b = budget();
    let mut heap = heap_with(&b, false);
    let scope = heap.open_scope().unwrap();
    let o = heap.alloc_object(None).unwrap();
    heap.local(&scope, o.into()).unwrap();
    let n = MAX_SHAPE_PROPERTIES + 40;
    let mut ks = Vec::new();
    for i in 0..n {
        let k = key(&mut heap, &format!("p{i}"));
        heap.local(&scope, k.value()).unwrap();
        heap.define_own(o, k, Value::int(i as i32), Attrs::DEFAULT)
            .unwrap();
        assert_eq!(heap.is_dictionary(o).unwrap(), i >= MAX_SHAPE_PROPERTIES);
        ks.push(k);
    }
    heap.verify().unwrap();
    let mut keys = BudgetVec::new(&b).unwrap();
    heap.own_keys(o, &mut keys).unwrap();
    assert_eq!(keys.as_slice(), ks.as_slice());
    // Deleting most of them compacts in place, keeping order and values.
    for (i, &k) in ks.iter().enumerate() {
        if i % 4 != 0 {
            assert_eq!(heap.delete_own(o, k), Ok(true));
        }
    }
    assert_eq!(heap.delete_own(o, ks[1]), Ok(false));
    let extra = key(&mut heap, "extra");
    heap.define_own(o, extra, Value::TRUE, Attrs::DEFAULT)
        .unwrap();
    assert_eq!(heap.obj(o).unwrap().len, heap.property_count(o).unwrap());
    let mut keys = BudgetVec::new(&b).unwrap();
    heap.own_keys(o, &mut keys).unwrap();
    let mut want: Vec<_> = ks.iter().copied().step_by(4).collect();
    want.push(extra);
    assert_eq!(keys.as_slice(), want.as_slice());
    for (i, &k) in ks.iter().enumerate() {
        let expect = (i % 4 == 0).then_some((Value::int(i as i32), Attrs::DEFAULT));
        assert_eq!(heap.get_own(o, k), Ok(expect));
    }
    assert_exact(&mut heap);
    // A shaped object turns dictionary on a delete and on new attributes.
    let p = heap.alloc_object(None).unwrap();
    heap.local(&scope, p.into()).unwrap();
    for &k in &ks[..6] {
        heap.define_own(p, k, Value::NULL, Attrs::DEFAULT).unwrap();
    }
    let ro = Attrs::new(Attrs::ENUMERABLE);
    heap.define_own(p, ks[2], Value::int(9), ro).unwrap();
    assert!(heap.is_dictionary(p).unwrap());
    assert_eq!(heap.get_own(p, ks[2]), Ok(Some((Value::int(9), ro))));
    assert_eq!(
        heap.get_own(p, ks[5]),
        Ok(Some((Value::NULL, Attrs::DEFAULT)))
    );
    let q = heap.alloc_object(None).unwrap();
    heap.local(&scope, q.into()).unwrap();
    for &k in &ks[..6] {
        heap.define_own(q, k, Value::NULL, Attrs::DEFAULT).unwrap();
    }
    assert!(!heap.is_dictionary(q).unwrap());
    assert_eq!(heap.set_own(q, ks[4], Value::int(4)), Ok(true));
    assert_eq!(heap.delete_own(q, ks[0]), Ok(true));
    assert!(heap.is_dictionary(q).unwrap());
    assert_eq!(
        heap.get_own(q, ks[4]),
        Ok(Some((Value::int(4), Attrs::DEFAULT)))
    );
    assert_eq!(heap.get_own(q, ks[0]), Ok(None));
    assert_eq!(heap.set_own(q, ks[0], Value::TRUE), Ok(false));
    assert_exact(&mut heap);
    heap.close_scope(&scope).unwrap();
}

/// Closures keep their environments, environments their parents and
/// bindings; symbols their descriptions.
#[test]
fn closures_environments_and_symbols_trace() {
    let b = budget();
    let mut heap = heap_with(&b, true);
    let scope = heap.open_scope().unwrap();
    let s = heap.alloc_str("bound").unwrap();
    heap.local(&scope, s.into()).unwrap();
    let outer = heap.alloc_env(None, 2).unwrap();
    heap.env_set(outer, 1, s.into()).unwrap();
    // `outer` is pinned by the next call, then held by `inner`, which is
    // pinned by the call after, then held by `f`.
    let inner = heap.alloc_env(Some(outer), 1).unwrap();
    let f = heap.alloc_closure(None, inner).unwrap();
    heap.local(&scope, f.into()).unwrap();
    let d = heap.alloc_str("desc").unwrap();
    heap.env_set(inner, 0, d.into()).unwrap();
    let desc = heap.env_get(inner, 0).unwrap().string().unwrap();
    let sym = heap.alloc_symbol(Some(desc)).unwrap();
    heap.env_set(inner, 0, sym.into()).unwrap();
    assert_exact(&mut heap);
    assert_eq!(heap.closure_env(f), Ok(Some(inner)));
    assert_eq!(heap.env_parent(inner), Ok(Some(outer)));
    assert_eq!(heap.env_get(outer, 1), Ok(s.into()));
    assert_eq!(heap.env_get(outer, 0), Ok(Value::UNDEFINED));
    assert_eq!(
        heap.env_get(outer, 2),
        Err(Termination::Fault(Fault::Bound))
    );
    assert_eq!(heap.symbol_description(sym), Ok(Some(d)));
    assert!(matches!(heap.string(d), Ok(StrView::Latin1(b"desc"))));
    assert_eq!(heap.counts().envs, 2);
    heap.close_scope(&scope).unwrap();
    assert_exact(&mut heap);
    assert_eq!(
        heap.counts(),
        Counts {
            shapes: 1,
            ..Counts::default()
        }
    );
}

/// An operation's own arguments survive the collections inside it: they
/// are pinned for its length.
#[test]
fn arguments_survive_their_operation() {
    let b = budget();
    let mut heap = heap_with(&b, true);
    let p = heap.alloc_object(None).unwrap();
    // Stress collects inside this call, before the new object exists.
    let o = heap.alloc_object(Some(p)).unwrap();
    assert_eq!(heap.proto(o), Ok(Some(p)));
    let r = heap.root(o.into()).unwrap();
    let k = heap.alloc_str("key").unwrap();
    // `intern` collects with `k` pinned.
    let k = heap.intern(k).unwrap();
    let rk = heap.root(k.into()).unwrap();
    let k = PropertyKey::String(k);
    // `define_own` collects with all three pinned, `v` held by nothing
    // else.
    let v = heap.alloc_str("value").unwrap();
    heap.define_own(o, k, v.into(), Attrs::DEFAULT).unwrap();
    heap.unroot(rk).unwrap();
    heap.verify().unwrap();
    assert_eq!(heap.get_own(o, k), Ok(Some((v.into(), Attrs::DEFAULT))));
    assert_exact(&mut heap);
    assert_eq!(heap.counts().objects, 2);
    heap.unroot(r).unwrap();
}

/// A value Rust code holds across an allocation without rooting it is a
/// rooting hole; under stress it is freed at once and its next use fails
/// its check, never reading another object.
#[test]
fn rooting_holes_are_loud_under_stress() {
    let b = budget();
    let mut heap = heap_with(&b, true);
    let held = heap.alloc_object(None).unwrap();
    let _other = heap.alloc_str("allocates").unwrap();
    assert_eq!(heap.check(held.into()), Err(STALE));
    assert_eq!(heap.alloc_object(Some(held)), Err(STALE));
    assert_eq!(heap.root(held.into()).unwrap_err(), STALE);
    // Every operation that may collect is a safepoint stress collects at:
    // rooting, opening a scope, rooting a local, pushing a register.
    let scope = heap.open_scope().unwrap();
    for i in 0..4 {
        let held = heap.alloc_object(None).unwrap();
        match i {
            0 => {
                let _ = heap.local(&scope, Value::TRUE).unwrap();
            }
            1 => drop(heap.root(Value::TRUE).unwrap()),
            2 => {
                let _ = heap.push_register(Value::TRUE).unwrap();
            }
            _ => drop(heap.open_scope().unwrap()),
        }
        assert_eq!(heap.check(held.into()), Err(STALE), "operation {i}");
    }
}

#[test]
fn pressure_release_cannot_grow_a_block_past_its_index_range() {
    use crate::heap::arena::{Arena, Slot};
    let size = core::mem::size_of::<Slot<u64>>();
    let b = Budget::new(1 << 20).unwrap();
    let mut arena = Arena::new(&b).unwrap();
    for i in 0..256_u64 {
        arena.reserve().unwrap();
        arena.insert(i).unwrap();
    }
    let base = b.used() - 256 * size;
    let pressure = b.charge(b.limit() - b.used() - 300 * size).unwrap();
    arena.reserve().unwrap();
    arena.insert(256).unwrap();
    drop(pressure);
    for i in 257..512 {
        arena.reserve().unwrap();
        arena.insert(i).unwrap();
    }
    assert_eq!(b.used(), base + 512 * size);
}

#[test]
fn large_arena_growth_does_not_need_a_second_full_copy() {
    use crate::heap::arena::{Arena, Slot};
    const COUNT: usize = 10000;
    type Payload = [u32; 32];
    let b = Budget::new(core::mem::size_of::<Slot<Payload>>() * (COUNT + 1024)).unwrap();
    let start = b.used();
    let mut arena = Arena::new(&b).unwrap();
    let mut held = Vec::new();
    for i in 0..COUNT {
        arena.reserve().unwrap();
        let handle = arena.insert([i as u32; 32]).unwrap();
        assert_eq!(handle.index(), i as u32);
        held.push(handle);
    }
    let pressure = b.charge(b.limit() - b.used()).unwrap();
    for (i, &handle) in held.iter().enumerate().step_by(127) {
        assert_eq!(arena.release(handle.index()).unwrap()[0], i as u32);
        assert!(arena.get(handle).is_none());
    }
    for i in (0..COUNT).step_by(127).rev() {
        arena.reserve().unwrap();
        let new = arena.insert([u32::MAX; 32]).unwrap();
        assert_eq!(new.index(), held[i].index());
        assert_ne!(new.generation(), held[i].generation());
        assert!(arena.get(held[i]).is_none());
        held[i] = new;
    }
    for (i, &id) in held.iter().enumerate() {
        let expected = if i % 127 == 0 { u32::MAX } else { i as u32 };
        assert_eq!(arena.get(id).unwrap()[0], expected);
    }
    drop(pressure);
    drop(arena);
    assert_eq!(b.used(), start);
}

#[test]
fn a_half_full_heap_collects_before_doubling_the_live_slots() {
    assert_collects_under_pressure(4096, 2);
}

#[test]
fn a_three_quarters_full_heap_collects_before_half_as_many_more_slots() {
    assert_collects_under_pressure(8192, 3);
}

fn assert_collects_under_pressure(live: u32, quarters: usize) {
    let b = Budget::new(8 << 20).unwrap();
    let mut h = heap_with(&b, false);
    h.set_gc_threshold(usize::MAX);
    let mut head = None;
    for _ in 0..live {
        head = Some(h.alloc_object(head).unwrap());
    }
    h.push_register(head.unwrap().into()).unwrap();
    let _payload = b.charge(b.limit() / 4 * quarters - b.used()).unwrap();
    h.collect().unwrap();
    let before = h.stats();
    for _ in 0..3072 {
        h.alloc_object(None).unwrap();
    }
    assert!(h.stats().collections > before.collections);
    assert_eq!(h.stats().refusals, before.refusals);
    assert!(h.counts().objects >= live);
    h.verify().unwrap();
}

/// The budget grown past the headroom a collection set triggers the next
/// one at a safepoint.
#[test]
fn growth_triggers_collection() {
    let b = budget();
    let mut heap = heap_with(&b, false);
    heap.verify_each = false;
    for _ in 0..20_000 {
        heap.alloc_str("garbage that fills the headroom").unwrap();
    }
    assert!(heap.stats().collections > 0);
    assert!(heap.counts().strings < 20_000);
}

/// Reoccupying freed slots spends no more budget. This must still
/// collect before a new reservation becomes necessary ("Collection").
#[test]
fn recycled_slots_advance_collection() {
    let b = budget();
    let mut h = heap_with(&b, false);
    let keep = h.alloc_object(None).unwrap();
    h.push_register(keep.into()).unwrap();
    let mut last = None;
    for _ in 0..8192 {
        last = Some(h.alloc_object(last).unwrap());
    }
    h.collect().unwrap();
    assert_eq!(h.counts().objects, 1);
    let before = h.stats();
    let used = b.used();
    // Headroom is at least one quarter of the previous footprint.
    for _ in 0..2048 {
        h.alloc_object(None).unwrap();
    }
    assert_eq!(h.stats().collections, before.collections);
    for _ in 2048..8192 {
        h.alloc_object(None).unwrap();
    }
    assert_eq!(b.used(), used);
    assert_eq!(h.stats().refusals, before.refusals);
    assert!(h.stats().collections > before.collections);
    assert!(h.counts().objects < 8192);
    assert_eq!(h.proto(keep), Ok(None));
    h.verify().unwrap();
}

#[test]
fn sustained_object_churn_avoids_forced_retries() {
    let b = Budget::new(4 << 20).unwrap();
    let mut h = heap_with(&b, false);
    for _ in 0..100_000 {
        h.alloc_object(None).unwrap();
    }
    assert!(h.stats().collections > 1);
    assert_eq!(h.stats().refusals, 0);
    h.verify().unwrap();
}

/// A mark stack that cannot grow falls back to rescanning the arenas for
/// marked referents, and still marks everything reachable.
#[test]
fn mark_stack_overflow_rescans() {
    let b = budget();
    let mut heap = heap_with(&b, false);
    let next = key(&mut heap, "next");
    let head = heap.alloc_object(None).unwrap();
    let root = heap.root(head.into()).unwrap();
    let mut at = head;
    for i in 0..3000 {
        let o = heap.alloc_object(None).unwrap();
        heap.define_own(at, next, o.into(), Attrs::DEFAULT).unwrap();
        let k = key(&mut heap, &format!("w{}", i % 300));
        heap.define_own(head, k, o.into(), Attrs::DEFAULT).unwrap();
        at = o;
    }
    let before = heap.counts();
    heap.mark_stack_limit = Some(1);
    heap.collect().unwrap();
    assert!(heap.stats().rescans > 0);
    assert_eq!(heap.counts(), before);
    assert_eq!(heap.counts(), reachable(&heap));
    heap.mark_stack_limit = Some(0);
    heap.unroot(root).unwrap();
    assert_exact(&mut heap);
    assert_eq!(heap.counts().objects, 0);
}

/// Marking, sweeping and verifying never recurse: a 200,000-long chain is
/// collected on a 256 KiB thread.
#[test]
fn collection_does_not_recurse() {
    std::thread::Builder::new()
        .stack_size(256 << 10)
        .spawn(|| {
            let b = budget();
            let mut heap = heap_with(&b, false);
            heap.verify_each = false;
            let next = key(&mut heap, "next");
            let head = heap.alloc_object(None).unwrap();
            let root = heap.root(head.into()).unwrap();
            // An object chain from the root, and an environment chain
            // under the closure register 0 holds.
            let env = heap.alloc_env(None, 1).unwrap();
            let f = heap.alloc_closure(None, env).unwrap();
            heap.push_register(f.into()).unwrap();
            let mut obj = head;
            for _ in 0..100_000 {
                let o = heap.alloc_object(None).unwrap();
                heap.define_own(obj, next, o.into(), Attrs::DEFAULT)
                    .unwrap();
                obj = o;
                let f = heap.register(0).unwrap().object().unwrap();
                let tip = heap.closure_env(f).unwrap().unwrap();
                let e = heap.alloc_env(Some(tip), 0).unwrap();
                let g = heap.alloc_closure(None, e).unwrap();
                heap.set_register(0, g.into()).unwrap();
            }
            heap.collect().unwrap();
            heap.verify().unwrap();
            assert_eq!(heap.counts().objects, 100_002);
            assert_eq!(heap.counts().envs, 100_001);
            assert_eq!(heap.counts(), reachable(&heap));
            heap.unroot(root).unwrap();
            heap.truncate_registers(0);
            heap.collect().unwrap();
            assert_eq!(heap.counts().objects, 0);
            assert_eq!(heap.counts().envs, 0);
        })
        .unwrap()
        .join()
        .unwrap();
}

/// A refusal after a full collection is out of memory, uncatchable; the
/// heap stays consistent, and once memory is let go it allocates again
/// ("Collection").
#[test]
fn refusal_after_collection_is_out_of_memory() {
    let b = Budget::new(1 << 20).unwrap();
    let mut heap = heap_with(&b, false);
    heap.verify_each = false;
    let mut roots = Vec::new();
    let err = loop {
        match heap.alloc_str("held until the budget refuses") {
            Ok(s) => match heap.root(s.into()) {
                Ok(r) => roots.push(r),
                Err(e) => break e,
            },
            Err(e) => break e,
        }
    };
    assert_eq!(err, Termination::OutOfMemory);
    assert_eq!(err.message(), "out of memory");
    assert!(heap.stats().refusals > 0);
    heap.verify().unwrap();
    for r in roots.drain(..) {
        heap.unroot(r).unwrap();
    }
    heap.collect().unwrap();
    heap.verify().unwrap();
    assert!(heap.alloc_str("room again").is_ok());
}

/// A refused reservation collects and is tried again in place, so
/// garbage never makes an allocation fail ("Collection").
#[test]
fn refusal_collects_and_retries() {
    let b = Budget::new(1 << 20).unwrap();
    let mut heap = heap_with(&b, false);
    heap.verify_each = false;
    let kept = heap.alloc_str("kept").unwrap();
    let r = heap.root(kept.into()).unwrap();
    for i in 0..50_000 {
        // No safepoint collects on growth: only refusals do.
        heap.set_gc_threshold(usize::MAX);
        heap.alloc_str("garbage that fills the budget").unwrap();
        let o = heap.alloc_object(None).unwrap();
        if i % 7 == 0 {
            heap.alloc_env(None, 8).unwrap();
            heap.alloc_symbol(None).unwrap();
        }
        let _ = o;
    }
    assert!(heap.stats().refusals > 0);
    assert_eq!(heap.stats().refusals, heap.stats().collections);
    assert!(matches!(heap.string(kept), Ok(StrView::Latin1(b"kept"))));
    heap.unroot(r).unwrap();
    heap.verify().unwrap();
}

/// A budget's refusal may be met by a collection; a size that overflowed
/// is a fault, and no collection is tried for it.
#[test]
fn overflow_is_a_fault_not_out_of_memory() {
    use td_alloc::BudgetError;
    assert_eq!(
        Termination::from(BudgetError::Overflow),
        Termination::Fault(Fault::CounterOverflow)
    );
    assert_eq!(
        Termination::from(BudgetError::Limit),
        Termination::OutOfMemory
    );
    assert_eq!(
        Termination::from(BudgetError::Allocation),
        Termination::OutOfMemory
    );
}

/// An object whose one property's slot holds a reference to `dead`'s
/// slot, now reused by a live object at the next generation: consistent
/// in every way but that one stale reference.
fn planted(verify: bool) -> (Heap, ObjRef, Value) {
    let b = budget();
    let mut heap = heap_with(&b, false);
    heap.verify_each = verify;
    let o = heap.alloc_object(None).unwrap();
    heap.root(o.into()).unwrap();
    let k = key(&mut heap, "k");
    heap.define_own(o, k, Value::NULL, Attrs::DEFAULT).unwrap();
    let dead = heap.alloc_object(None).unwrap();
    heap.collect().unwrap();
    let fresh = heap.alloc_object(None).unwrap();
    heap.root(fresh.into()).unwrap();
    assert_eq!(fresh.raw().index(), dead.raw().index());
    heap.verify().unwrap();
    (heap, o, dead.into())
}

/// The verifier finds each broken invariant it checks: a live object
/// holding a stale reference, a mark left set, a free count wrong; and
/// a collection run with verification turns what it finds into a fault.
#[test]
fn verifier_finds_corruption() {
    let (mut heap, o, dead) = planted(true);
    heap.objects.get_mut(o.0).unwrap().inline[0] = dead;
    assert_eq!(heap.verify().unwrap_err().what, "object slot");
    heap.objects.get_mut(o.0).unwrap().inline[0] = Value::NULL;
    heap.verify().unwrap();
    heap.objects.slots.get_mut(o.0.index as usize).unwrap().mark = true;
    assert!(heap.verify().is_err());
    heap.objects.slots.get_mut(o.0.index as usize).unwrap().mark = false;
    heap.objects.free_len += 1;
    assert!(heap.verify().is_err());
    // The collector does not read the count; the verification after it
    // does.
    assert_eq!(heap.collect(), Err(Termination::Fault(Fault::Corrupt)));
    let corrupt = Termination::Fault(Fault::Corrupt);
    heap.objects.free_len -= 1;
    assert_eq!(
        heap.alloc_object(None),
        Err(corrupt),
        "a failed verification poisons"
    );
}

/// The collector itself refuses a stale reference it meets, verifier or
/// not, even one naming a reused slot; the heap then refuses whatever
/// would allocate.
#[test]
fn collector_refuses_stale_references() {
    let (mut heap, o, dead) = planted(false);
    heap.objects.get_mut(o.0).unwrap().inline[0] = dead;
    assert_eq!(heap.collect(), Err(Termination::Fault(Fault::Corrupt)));
    heap.objects.get_mut(o.0).unwrap().inline[0] = Value::NULL;
    let corrupt = Termination::Fault(Fault::Corrupt);
    assert_eq!(heap.collect(), Err(corrupt));
    assert_eq!(heap.alloc_object(None), Err(corrupt));
    assert_eq!(heap.alloc_str("after").unwrap_err(), corrupt);
    assert_eq!(heap.open_scope().unwrap_err(), corrupt);
}

/// Every property operation checks its key as `define_own` does: a stale
/// string or symbol is an engine fault, and a string key must be an atom
/// ("Values and the heap": a stale reference fails its check; property
/// keys are atoms or symbols).
#[test]
fn every_property_operation_checks_its_key() {
    let b = budget();
    let mut heap = heap_with(&b, false);
    let o = heap.alloc_object(None).unwrap();
    let ro = heap.root(o.into()).unwrap();
    let gone = heap.intern_str("gone").unwrap();
    let sym = heap.alloc_symbol(None).unwrap();
    heap.collect().unwrap();
    let plain = heap.alloc_str("k").unwrap();
    let not_atom = Termination::Fault(Fault::NotAtom);
    for (k, want) in [
        (PropertyKey::String(gone), STALE),
        (PropertyKey::Symbol(sym), STALE),
        (PropertyKey::String(plain), not_atom),
    ] {
        assert_eq!(heap.get_own(o, k), Err(want), "get_own {k:?}");
        assert_eq!(heap.set_own(o, k, Value::NULL), Err(want), "set_own {k:?}");
        assert_eq!(heap.delete_own(o, k), Err(want), "delete_own {k:?}");
    }
    heap.unroot(ro).unwrap();
}

/// An operation that may collect is a safepoint on every path, its fast
/// ones too, so a stressed heap collects wherever a caller's rooting
/// hole could show, and a poisoned heap refuses it ("Collection").
#[test]
fn interning_and_deleting_are_safepoints_on_every_path() {
    let b = budget();
    let mut heap = heap_with(&b, true);
    let o = heap.alloc_object(None).unwrap();
    let ro = heap.root(o.into()).unwrap();
    let a = heap.intern_str("here").unwrap();
    let ra = heap.root(a.into()).unwrap();
    let long = "y".repeat(100);
    let l = heap.intern_str(&long).unwrap();
    let rl = heap.root(l.into()).unwrap();
    let absent = key(&mut heap, "absent");
    let rk = heap.root(absent.value()).unwrap();
    let long2 = long.clone();
    type Step<'a> = &'a dyn Fn(&mut Heap) -> Result<(), Termination>;
    let steps: &[Step] = &[
        &|h| h.intern(a).map(drop),
        &|h| h.intern_str("here").map(drop),
        &|h| h.intern_str(&long2).map(drop),
        &|h| h.delete_own(o, absent).map(drop),
    ];
    for (i, step) in steps.iter().enumerate() {
        let before = heap.stats().collections;
        step(&mut heap).unwrap();
        assert!(heap.stats().collections > before, "step {i} collected");
    }
    heap.faulted = true;
    for (i, step) in steps.iter().enumerate() {
        assert_eq!(
            step(&mut heap),
            Err(Termination::Fault(Fault::Corrupt)),
            "step {i} on a poisoned heap"
        );
    }
    heap.faulted = false;
    heap.unroot(ro).unwrap();
    heap.unroot(ra).unwrap();
    heap.unroot(rl).unwrap();
    heap.unroot(rk).unwrap();
}

/// Interning a string an atom already holds grows no table and copies
/// nothing, however long the string ("Strings").
#[test]
fn interning_an_existing_atom_allocates_nothing() {
    let b = budget();
    let mut heap = heap_with(&b, false);
    heap.verify_each = false;
    let long = "z".repeat(300);
    let l = heap.intern_str(&long).unwrap();
    let rl = heap.root(l.into()).unwrap();
    let copy = heap.alloc_str("first").unwrap();
    let rc = heap.root(copy.into()).unwrap();
    let first = heap.intern_str("first").unwrap();
    let rf = heap.root(first.into()).unwrap();
    // Fill the table to the load the next new atom would grow it at.
    let mut held = Vec::new();
    let mut i = 0;
    while (heap.atom_count as usize + 1) * 2 <= heap.atoms.len() {
        let s = heap.intern_str(&format!("fill{i}")).unwrap();
        held.push(heap.root(s.into()).unwrap());
        i += 1;
    }
    let size = heap.atoms.len();
    let strings = heap.counts().strings;
    let used = b.used();
    heap.set_gc_threshold(usize::MAX);
    assert_eq!(heap.intern(copy), Ok(first));
    assert_eq!(heap.intern_str("first"), Ok(first));
    assert_eq!(heap.intern_str(&long), Ok(l));
    assert_eq!(heap.atoms.len(), size, "the table did not grow");
    assert_eq!(heap.counts().strings, strings, "no string was made");
    assert_eq!(b.used(), used);
    for r in held.drain(..).chain([rl, rc, rf]) {
        heap.unroot(r).unwrap();
    }
    heap.verify().unwrap();
}

/// A refused allocation is met by at most one collection, however many
/// reservations it makes ("Collection": a refusal after a full
/// collection is out of memory).
#[test]
fn one_refusal_one_collection() {
    for kind in ["string", "environment"] {
        let b = Budget::new(4 << 20).unwrap();
        let mut heap = heap_with(&b, false);
        heap.verify_each = false;
        heap.set_gc_threshold(usize::MAX);
        // Fill the arena so the next allocation must grow its storage.
        let mut held = Vec::new();
        loop {
            let full = if kind == "string" {
                heap.strings.slots.len() == heap.strings.slots.capacity()
            } else {
                heap.envs.slots.len() == heap.envs.slots.capacity()
            };
            if held.len() >= 4000 && full {
                break;
            }
            let v: Value = if kind == "string" {
                heap.alloc_str("s").unwrap().into()
            } else {
                let e = heap.alloc_env(None, 0).unwrap();
                heap.alloc_closure(None, e).unwrap().into()
            };
            held.push(heap.root(v).unwrap());
        }
        // Reclaim exactly the payload of the new request, with no slot
        // of its kind. The retry can copy it but cannot grow the arena.
        let text = "u".repeat(2000);
        let count = (text.len() / core::mem::size_of::<Value>()) as u32;
        if kind == "string" {
            heap.alloc_env(None, count).unwrap();
        } else {
            heap.alloc_str(&text).unwrap();
        }
        // Hold the rest of the budget, leaving less than the request.
        let left = b.limit() - b.used();
        let fill = BudgetVec::<u8>::with_capacity(&b, left - 16).unwrap();
        let before = heap.stats();
        let err = if kind == "string" {
            heap.alloc_str(&text).map(drop)
        } else {
            heap.alloc_env(None, count).map(drop)
        };
        assert_eq!(err, Err(Termination::OutOfMemory), "{kind}");
        let after = heap.stats();
        assert_eq!(after.refusals - before.refusals, 1, "{kind}");
        assert_eq!(after.collections - before.collections, 1, "{kind}");
        drop(fill);
        for r in held.drain(..) {
            heap.unroot(r).unwrap();
        }
        heap.collect().unwrap();
        heap.verify().unwrap();
    }
}

/// A corrupt atom table, shape chain, handle scope or transition list is
/// a fault, never silently read past ("Collection": the verifier checks
/// atoms, shapes, transitions and roots).
#[test]
fn corruption_is_found_not_read_past() {
    // An atom-table entry that is no atom faults the table's growth.
    let b = budget();
    let mut heap = heap_with(&b, false);
    let plain = heap.alloc_str("plain").unwrap();
    heap.root(plain.into()).unwrap();
    let first = heap.intern_str("first").unwrap();
    heap.root(first.into()).unwrap();
    let free = heap.atoms.iter().position(|e| e.is_none()).unwrap();
    heap.atoms[free] = Some(plain);
    let mut held = Vec::new();
    let err = loop {
        match heap.intern_str(&format!("grow{}", held.len())) {
            Ok(s) => held.push(heap.root(s.into()).unwrap()),
            Err(e) => break e,
        }
    };
    assert_eq!(err, Termination::Fault(Fault::Corrupt));
    assert_eq!(heap.alloc_object(None), Err(err), "poisoned");

    // A shape chain that cycles is refused by every walk of it.
    let b = budget();
    let mut heap = heap_with(&b, false);
    let o = heap.alloc_object(None).unwrap();
    heap.root(o.into()).unwrap();
    let k = key(&mut heap, "k");
    heap.define_own(o, k, Value::NULL, Attrs::DEFAULT).unwrap();
    let Props::Shaped(top, _) = heap.objects.get(o.0).unwrap().props else {
        panic!("shaped");
    };
    heap.shapes.get_mut(top.0).unwrap().parent = Some(top);
    let mut keys = BudgetVec::with_capacity(&b, 512).unwrap();
    let corrupt = Termination::Fault(Fault::Corrupt);
    assert_eq!(heap.own_keys(o, &mut keys), Err(corrupt));
    assert!(keys.is_empty());
    assert_eq!(heap.delete_own(o, k), Err(corrupt));

    // A local that belongs to no open scope, or to another.
    let b = budget();
    let mut heap = heap_with(&b, false);
    let scope = heap.open_scope().unwrap();
    heap.local(&scope, Value::TRUE).unwrap();
    heap.verify().unwrap();
    heap.locals[0].1 ^= 1;
    assert_eq!(heap.verify().unwrap_err().what, "local outside its scope");
    heap.locals[0].1 ^= 1;
    heap.close_scope(&scope).unwrap();
    heap.locals.try_reserve(1).unwrap();
    heap.locals.push_within_capacity((Value::TRUE, 0)).unwrap();
    assert_eq!(heap.verify().unwrap_err().what, "local outside its scope");
    heap.locals.clear();
    heap.verify().unwrap();

    // A transition count past what a shape records, round a cycle.
    let b = budget();
    let mut heap = heap_with(&b, false);
    let o = heap.alloc_object(None).unwrap();
    heap.root(o.into()).unwrap();
    let k = key(&mut heap, "k");
    heap.define_own(o, k, Value::NULL, Attrs::DEFAULT).unwrap();
    let Props::Shaped(child, _) = heap.objects.get(o.0).unwrap().props else {
        panic!("shaped");
    };
    heap.shapes.get_mut(child.0).unwrap().next_sibling = Some(child);
    let root = heap.root_shape;
    heap.shapes.get_mut(root.0).unwrap().children = MAX_TRANSITIONS + 1;
    assert_eq!(
        heap.verify().unwrap_err().what,
        "more transitions than a shape records"
    );
}

/// A symbol's description may be a rope; its pieces are marked with it
/// ("Collection": a rope's pieces over a stack, a symbol's description
/// with it).
#[test]
fn a_symbol_keeps_its_rope_description_whole() {
    let b = budget();
    let mut heap = heap_with(&b, true);
    let left = heap.alloc_str("a description long enough").unwrap();
    let rl = heap.root(left.into()).unwrap();
    let right = heap.alloc_str(" to be made a rope").unwrap();
    let rope = heap.concat(left, right).unwrap();
    heap.unroot(rl).unwrap();
    assert!(heap.string(rope).is_err(), "a rope");
    let sym = heap.alloc_symbol(Some(rope)).unwrap();
    let rs = heap.root(sym.into()).unwrap();
    heap.collect().unwrap();
    let d = heap.symbol_description(sym).unwrap().unwrap();
    heap.flatten(d).unwrap();
    let text: String = char::decode_utf16(heap.string(d).unwrap().units())
        .map(|c| c.unwrap())
        .collect();
    assert_eq!(text, "a description long enough to be made a rope");
    heap.unroot(rs).unwrap();
    assert_exact(&mut heap);
}

/// `intern_units` is a safepoint on every path too, an atom found
/// included, and makes no string for one ("Collection").
#[test]
fn interning_units_is_a_safepoint_on_every_path() {
    let b = budget();
    let mut heap = heap_with(&b, true);
    let a = heap.intern_str("units").unwrap();
    let ra = heap.root(a.into()).unwrap();
    let units: Vec<u16> = "units".encode_utf16().collect();
    let (before, strings) = (heap.stats().collections, heap.counts().strings);
    assert_eq!(heap.intern_units(&units), Ok(a));
    assert!(heap.stats().collections > before);
    assert_eq!(heap.counts().strings, strings);
    heap.faulted = true;
    assert_eq!(
        heap.intern_units(&units),
        Err(Termination::Fault(Fault::Corrupt))
    );
    heap.faulted = false;
    heap.unroot(ra).unwrap();
}

/// The mark stack's room is counted by live slots: a heap whose objects
/// were all freed reuses their slots with the budget otherwise full,
/// however many slots its arenas once grew to ("Collection": every slot
/// is made with room reserved for it on the mark stack).
#[test]
fn freed_slots_are_reused_on_a_full_budget() {
    let b = Budget::new(4 << 20).unwrap();
    let mut heap = heap_with(&b, false);
    heap.set_gc_threshold(usize::MAX);
    let mut held = Vec::new();
    for _ in 0..5000 {
        let o = heap.alloc_object(None).unwrap();
        held.push(heap.root(o.into()).unwrap());
    }
    for r in held.drain(..) {
        heap.unroot(r).unwrap();
    }
    heap.collect().unwrap();
    assert_eq!(heap.counts().objects, 0);
    heap.set_gc_threshold(usize::MAX);
    // A mark stack as small as one per arena slot, all the budget held.
    let slots = (heap.objects.len() + heap.shapes.len() + heap.envs.len()) as usize;
    heap.mark_stack = BudgetVec::with_capacity(&b, slots).unwrap();
    heap.verify().unwrap();
    let fill = BudgetVec::<u8>::with_capacity(&b, b.limit() - b.used()).unwrap();
    let before = heap.stats();
    let o = heap.alloc_object(None).unwrap();
    assert_eq!(heap.stats().refusals, before.refusals, "no refusal");
    assert_eq!(heap.stats().collections, before.collections);
    drop(fill);
    let r = heap.root(o.into()).unwrap();
    heap.collect().unwrap();
    heap.unroot(r).unwrap();
}

/// A transition already made is taken without room for a new shape, so
/// a full budget still adds a property every object of that shape has
/// ("Values and the heap": objects given the same keys in the same order
/// share one shape through the parent's transitions).
#[test]
fn a_known_transition_needs_no_room() {
    let b = Budget::new(4 << 20).unwrap();
    let mut heap = heap_with(&b, false);
    heap.set_gc_threshold(usize::MAX);
    let x = key(&mut heap, "x");
    let a = heap.alloc_object(None).unwrap();
    let ra = heap.root(a.into()).unwrap();
    heap.define_own(a, x, Value::int(1), Attrs::DEFAULT)
        .unwrap();
    let c = heap.alloc_object(None).unwrap();
    let rc = heap.root(c.into()).unwrap();
    // The shape arena with no free slot and no spare capacity.
    let mut held = Vec::new();
    let mut i = 0;
    while held.len() < 64 || heap.shapes.slots.len() < heap.shapes.slots.capacity() {
        let k = key(&mut heap, &format!("k{i}"));
        let o = heap.alloc_object(None).unwrap();
        held.push(heap.root(o.into()).unwrap());
        heap.define_own(o, k, Value::NULL, Attrs::DEFAULT).unwrap();
        i += 1;
    }
    let fill = BudgetVec::<u8>::with_capacity(&b, b.limit() - b.used()).unwrap();
    assert_eq!(heap.define_own(c, x, Value::int(2), Attrs::DEFAULT), Ok(()));
    assert_eq!(
        heap.get_own(c, x),
        Ok(Some((Value::int(2), Attrs::DEFAULT)))
    );
    let shape = |h: &Heap, o: ObjRef| match h.objects.get(o.0).unwrap().props {
        Props::Shaped(s, _) => s,
        Props::Dict(_) => panic!("shaped"),
    };
    assert_eq!(shape(&heap, a), shape(&heap, c), "one shared shape");
    drop(fill);
    for r in held.drain(..).chain([ra, rc]) {
        heap.unroot(r).unwrap();
    }
    assert_exact(&mut heap);
}

/// Interning a new atom is one safepoint, so a stressed heap collects
/// once for it; a refusal of the table's growth leaves no string made
/// ("Collection": a refusal leaves every property, value and root as it
/// was, and is met by at most one collection).
#[test]
fn a_new_atom_is_one_step() {
    let b = budget();
    let mut heap = heap_with(&b, true);
    let before = heap.stats().collections;
    let fresh = heap.intern_str("fresh").unwrap();
    assert_eq!(heap.stats().collections - before, 1);
    assert!(heap.is_atom(fresh).unwrap());

    let b = Budget::new(4 << 20).unwrap();
    let mut heap = heap_with(&b, false);
    heap.verify_each = false;
    heap.set_gc_threshold(usize::MAX);
    let mut held = Vec::new();
    let mut i = 0;
    while held.len() < 100 || (heap.atom_count as usize + 1) * 2 <= heap.atoms.len() {
        let s = heap.intern_str(&format!("fill{i}")).unwrap();
        held.push(heap.root(s.into()).unwrap());
        i += 1;
    }
    // A free string slot, so only the table's growth needs the budget.
    heap.alloc_str("garbage").unwrap();
    heap.collect().unwrap();
    heap.set_gc_threshold(usize::MAX);
    let size = heap.atoms.len();
    let strings = heap.counts().strings;
    let room = size * core::mem::size_of::<Option<crate::value::StrRef>>();
    let fill = BudgetVec::<u8>::with_capacity(&b, b.limit() - b.used() - room).unwrap();
    let before = heap.stats();
    assert_eq!(heap.intern_str("brand new"), Err(Termination::OutOfMemory));
    assert_eq!(heap.stats().collections - before.collections, 1);
    assert_eq!(heap.counts().strings, strings, "no string left behind");
    assert_eq!(heap.atoms.len(), size);
    drop(fill);
    heap.verify().unwrap();
    let s = heap.intern_str("brand new").unwrap();
    assert!(heap.is_atom(s).unwrap());
    for r in held.drain(..) {
        heap.unroot(r).unwrap();
    }
    heap.collect().unwrap();
    heap.verify().unwrap();
}

/// Corruption the walks meet part way: a caller's key storage is left as
/// it was, a transition count past the bound is refused by the pruning,
/// and a dictionary's index naming no entry, or one twice, is found by
/// the verifier ("Collection": shapes, transitions and dictionaries keep
/// their counts and indices).
#[test]
fn corruption_part_way_is_found() {
    let corrupt = Termination::Fault(Fault::Corrupt);
    let b = budget();
    let mut heap = heap_with(&b, false);
    let o = heap.alloc_object(None).unwrap();
    let ro = heap.root(o.into()).unwrap();
    let (ka, kb) = (key(&mut heap, "a"), key(&mut heap, "b"));
    heap.define_own(o, ka, Value::NULL, Attrs::DEFAULT).unwrap();
    heap.define_own(o, kb, Value::NULL, Attrs::DEFAULT).unwrap();
    let Props::Shaped(top, _) = heap.objects.get(o.0).unwrap().props else {
        panic!("shaped");
    };
    let parent = heap.shapes.get(top.0).unwrap().parent.unwrap();
    let stale = crate::value::ShapeRef(crate::value::Ref {
        index: parent.0.index,
        gen: parent.0.gen.wrapping_add(1),
    });
    heap.shapes.get_mut(top.0).unwrap().parent = Some(stale);
    let mut keys = BudgetVec::with_capacity(&b, 8).unwrap();
    keys.push_within_capacity(ka).unwrap();
    assert_eq!(heap.own_keys(o, &mut keys), Err(corrupt));
    assert_eq!(keys.len(), 1, "the caller's storage as it was");
    heap.shapes.get_mut(top.0).unwrap().parent = Some(parent);
    heap.unroot(ro).unwrap();

    let b = budget();
    let mut heap = heap_with(&b, false);
    heap.verify_each = false;
    let o = heap.alloc_object(None).unwrap();
    heap.root(o.into()).unwrap();
    let k = key(&mut heap, "k");
    heap.define_own(o, k, Value::NULL, Attrs::DEFAULT).unwrap();
    let root = heap.root_shape;
    heap.shapes.get_mut(root.0).unwrap().children = MAX_TRANSITIONS + 1;
    assert_eq!(heap.collect(), Err(corrupt));

    for (what, cell) in [
        ("dictionary index past its entries", 99),
        ("dictionary index cells", 1),
    ] {
        let b = budget();
        let mut heap = heap_with(&b, false);
        let o = heap.alloc_object(None).unwrap();
        heap.root(o.into()).unwrap();
        let (ka, kb) = (key(&mut heap, "a"), key(&mut heap, "b"));
        heap.define_own(o, ka, Value::NULL, Attrs::DEFAULT).unwrap();
        heap.define_own(o, kb, Value::NULL, Attrs::DEFAULT).unwrap();
        heap.delete_own(o, kb).unwrap();
        heap.verify().unwrap();
        let object = heap.objects.get_mut(o.0).unwrap();
        let Props::Dict(dict) = &mut object.props else {
            panic!("a dictionary");
        };
        let free = dict.index.iter().position(|&c| c == 0).unwrap();
        dict.index[free] = cell;
        assert_eq!(heap.verify().unwrap_err().what, what);
    }
}

/// "Strings": the ninth atom needs a bigger table only until the sweep.
/// Its copy fits after collection only if that growth was rolled back.
#[test]
fn atom_retry_keeps_table_small() {
    let budget = Budget::new(64 << 10).unwrap();
    let mut h = heap_with(&budget, false);
    for i in 0..8 {
        h.intern_units(&[i]).unwrap();
    }
    let capacity = h.strings.slots.capacity();
    assert_eq!(h.atoms.len(), 16);
    let _held = budget
        .charge(budget.limit() - budget.used() - 1024)
        .unwrap();
    let s = h.intern_units(&[42; 1024]).unwrap();
    assert_eq!(h.string(s).unwrap().len(), 1024);
    assert_eq!(h.atoms.len(), 16);
    assert_eq!(h.atom_count, 1);
    assert_eq!(h.strings.slots.capacity(), capacity);
    h.verify().unwrap();
}

#[test]
fn incremental_writes_and_root_changes() {
    let b = budget();
    let mut heap = heap_with(&b, false);
    heap.set_gc_threshold(usize::MAX);
    let mut tail = None;
    for _ in 0..4096 {
        tail = Some(heap.alloc_object(tail).unwrap());
    }
    let chain = heap.root(tail.unwrap().into()).unwrap();
    let env = heap.alloc_env(None, 1).unwrap();
    let function = heap.alloc_closure(None, env).unwrap();
    let closure = heap.root(function.into()).unwrap();
    let parent = heap.alloc_object(None).unwrap();
    let guard = heap.root(parent.into()).unwrap();
    let slot = key(&mut heap, "child");
    heap.define_own(parent, slot, Value::NULL, Attrs::DEFAULT)
        .unwrap();
    let before = heap.stats().collections;
    heap.set_gc_threshold(0);
    heap.safepoint().unwrap();
    assert_eq!(heap.stats().collections, before);
    heap.verify().unwrap();
    assert!(heap.objects.is_marked(parent.0.index));
    assert!(heap.envs.is_marked(env.0.index));
    let captured = heap.alloc_object(None).unwrap();
    heap.env_set(env, 0, captured.into()).unwrap();
    let fresh = heap.alloc_object(None).unwrap();
    heap.define_own(parent, slot, fresh.into(), Attrs::DEFAULT)
        .unwrap();
    assert!(!heap.objects.is_marked(fresh.0.index));
    assert!(heap.objects.revisit(parent.0.index));
    assert!(heap.envs.revisit(env.0.index));
    let new_root = heap.alloc_object(None).unwrap();
    let late = heap.root(new_root.into()).unwrap();
    heap.unroot(chain).unwrap();
    for _ in 0..4096 {
        if heap.stats().collections != before {
            break;
        }
        heap.safepoint().unwrap();
    }
    assert_eq!(heap.stats().collections, before + 1);
    assert_eq!(heap.proto(captured), Ok(None));
    heap.unroot(closure).unwrap();
    assert_eq!(heap.proto(fresh), Ok(None));
    assert_eq!(heap.proto(new_root), Ok(None));
    heap.unroot(guard).unwrap();
    heap.unroot(late).unwrap();
    assert_exact(&mut heap);
}

#[test]
fn explicit_collection_restarts_partial_mark() {
    let b = budget();
    let mut heap = heap_with(&b, false);
    heap.set_gc_threshold(usize::MAX);
    let mut tail = None;
    for _ in 0..500 {
        tail = Some(heap.alloc_object(tail).unwrap());
    }
    let chain = heap.root(tail.unwrap().into()).unwrap();
    heap.set_gc_threshold(0);
    heap.safepoint().unwrap();
    assert!(!heap.mark_stack.is_empty());
    heap.unroot(chain).unwrap();
    assert_exact(&mut heap);
    assert_eq!(heap.counts().objects, 0);
}

#[test]
fn incremental_retry_and_overflow() {
    for overflow in [true, false] {
        let b = budget();
        let mut heap = heap_with(&b, false);
        heap.set_gc_threshold(usize::MAX);
        let mut tail = None;
        for _ in 0..512 {
            tail = Some(heap.alloc_object(tail).unwrap());
        }
        let chain = heap.root(tail.unwrap().into()).unwrap();
        let text = heap.alloc_str(&"x".repeat(8192)).unwrap();
        let string = heap.root(text.into()).unwrap();
        heap.set_gc_threshold(0);
        heap.safepoint().unwrap();
        assert!(heap.marking);
        heap.unroot(string).unwrap();
        if overflow {
            heap.mark_stack_limit = Some(1);
            heap.safepoint().unwrap();
            assert!(heap.stats().rescans > 0);
            assert_eq!(heap.counts().objects, 512);
        } else {
            let available = b.limit() - b.used();
            let _pressure = b.charge(available).unwrap();
            let _recovered = heap.retry(|_| Ok(b.charge(4096)?)).unwrap();
            assert_eq!(heap.stats().refusals, 1);
            assert!(heap.check(text.into()).is_err());
        }
        assert!(!heap.marking);
        heap.verify().unwrap();
        heap.unroot(chain).unwrap();
    }
}

fn wide_array(h: &mut Heap, len: usize) -> ObjRef {
    let elements = BudgetVec::filled(h.budget(), len, Value::NULL).unwrap();
    h.alloc_class(
        None,
        Class::Array {
            elements,
            length: len as u32,
        },
    )
    .unwrap()
}

#[test]
fn named_property_cache_collisions_use_both_ways() {
    let mut h = heap_with(&budget(), false);
    h.set_gc_threshold(usize::MAX);
    let object = h.alloc_object(None).unwrap();
    let mut fields = Vec::new();
    for i in 0..96 {
        let name = key(&mut h, &format!("field{i}"));
        let value = Value::int(i);
        h.define_own(object, name, value, Attrs::DEFAULT).unwrap();
        fields.push((name.value(), value));
    }
    let mut cache = PropertyCache::new();
    for &(name, value) in fields.iter().chain(fields.iter().rev()) {
        assert_eq!(
            h.named_data(&mut cache, object.into(), name, None),
            Ok(Some(value))
        );
    }
    // Reverse lookup visits retained slots before the evicted ones.
    assert!((33..=64).contains(&cache.hits.0));
}

#[test]
fn named_property_cache_rejects_recycled_shapes() {
    let mut h = heap_with(&budget(), false);
    h.set_gc_threshold(usize::MAX);
    let field = key(&mut h, "field");
    h.push_register(field.value()).unwrap();
    let mut cache = PropertyCache::new();
    let shape = |h: &Heap, o| match h.obj(o).unwrap().props {
        Props::Shaped(s, _) => s,
        Props::Dict(_) => panic!("dictionary"),
    };
    let old = h.alloc_object(None).unwrap();
    h.define_own(old, field, Value::TRUE, Attrs::DEFAULT)
        .unwrap();
    let before = shape(&h, old);
    assert_eq!(
        h.named_data(&mut cache, old.into(), field.value(), None),
        Ok(Some(Value::TRUE))
    );
    h.collect().unwrap();
    assert_eq!(h.proto(old), Err(STALE));
    assert_eq!(h.counts().shapes, 1);

    let new = h.alloc_object(None).unwrap();
    let ro = Attrs::new(Attrs::ENUMERABLE);
    h.define_own(new, field, Value::FALSE, ro).unwrap();
    let after = shape(&h, new);
    assert_eq!(before.raw().index(), after.raw().index());
    assert_ne!(before.raw().generation(), after.raw().generation());
    assert_eq!(
        h.named_data(&mut cache, new.into(), field.value(), Some(Value::TRUE)),
        Ok(None)
    );
    assert_eq!(cache.hits, (0, 0));
    assert_eq!(h.get_own(new, field), Ok(Some((Value::FALSE, ro))));
}

#[test]
fn named_property_cache_writes_during_mark() {
    let mut h = heap_with(&budget(), false);
    h.set_gc_threshold(usize::MAX);
    let a = wide_array(&mut h, 4096);
    h.push_register(a.into()).unwrap();
    let receiver = h.alloc_object(None).unwrap();
    h.push_register(receiver.into()).unwrap();
    let field = key(&mut h, "field");
    h.define_own(receiver, field, Value::TRUE, Attrs::DEFAULT)
        .unwrap();
    let mut cache = PropertyCache::new();
    assert_eq!(
        h.named_data(&mut cache, receiver.into(), field.value(), None),
        Ok(Some(Value::TRUE))
    );
    let child = h.alloc_object(None).unwrap();
    h.set_gc_threshold(0);
    h.safepoint().unwrap();
    assert!(h.marking);
    assert!(h.objects.is_marked(receiver.0.index));
    assert!(h.strings.is_marked(field.value().string().unwrap().0.index));
    assert!(!h.objects.is_marked(child.0.index));
    let value = Some(child.into());
    assert_eq!(
        h.named_data(&mut cache, receiver.into(), field.value(), value),
        Ok(value)
    );
    assert_eq!(cache.hits, (0, 1));
    for _ in 0..8 {
        if !h.marking {
            break;
        }
        h.safepoint().unwrap();
    }
    assert!(!h.marking);
    assert_eq!(h.proto(child), Ok(None));
    h.verify().unwrap();
    h.truncate_registers(0);
    assert_exact(&mut h);
    assert_eq!(h.proto(child), Err(STALE));
}

#[test]
fn incremental_mark_yields_inside_an_array() {
    let mut h = heap_with(&budget(), false);
    h.set_gc_threshold(usize::MAX);
    let a = wide_array(&mut h, 4097);
    let root = h.root(a.into()).unwrap();
    let first = h.alloc_str("first").unwrap();
    let next = h.alloc_str("next").unwrap();
    let last = h.alloc_str("last").unwrap();
    if let Class::Array { elements, .. } = h.class_mut(a).unwrap() {
        elements[1023] = first.into();
        elements[1024] = next.into();
        elements[4096] = last.into();
    }
    h.set_gc_threshold(0);
    h.safepoint().unwrap();
    assert!(h.marking);
    assert!(h.strings.is_marked(first.0.index));
    assert!(!h.strings.is_marked(next.0.index));
    h.verify().unwrap();
    h.safepoint().unwrap();
    assert!(h.strings.is_marked(next.0.index));
    for _ in 0..2 {
        h.safepoint().unwrap();
    }
    assert!(h.marking);
    assert!(!h.strings.is_marked(last.0.index));
    h.safepoint().unwrap();
    assert!(!h.marking);
    assert!(h.check(last.into()).is_ok());
    h.unroot(root).unwrap();
    assert_exact(&mut h);
}

#[test]
fn incremental_mark_shares_one_limit_across_tables_arrays_and_properties() {
    use crate::heap::collection::{Collection, Kind};
    let b = budget();
    let mut h = heap_with(&b, false);
    h.set_gc_threshold(usize::MAX);
    let a = wide_array(&mut h, 511);
    h.push_register(a.into()).unwrap();
    let first = h.alloc_str("first").unwrap();
    let next = h.alloc_str("next").unwrap();
    for (name, value) in [("a", first), ("b", next)] {
        let k = key(&mut h, name);
        h.define_own(a, k, value.into(), Attrs::DEFAULT).unwrap();
    }
    let mut table = Collection::new(&b, Kind::Map).unwrap();
    for n in 0..256 {
        table
            .put(KEY, Value::number(f64::from(n)), Value::NULL)
            .unwrap();
    }
    let map = h.alloc_class(None, Class::Collection(table)).unwrap();
    h.push_register(map.into()).unwrap();
    // LIFO. 512 map slots and 511 elements leave one property.
    h.set_gc_threshold(0);
    h.safepoint().unwrap();
    assert!(h.marking);
    assert!(h.strings.is_marked(first.0.index));
    assert!(!h.strings.is_marked(next.0.index));
    h.safepoint().unwrap();
    assert!(!h.marking);
    assert!(h.check(next.into()).is_ok());
}

#[test]
fn incremental_mark_revisits_changed_partial_parents() {
    let mut h = heap_with(&budget(), false);
    h.set_gc_threshold(usize::MAX);
    let env = h.alloc_env(None, 2049).unwrap();
    let function = h.alloc_closure(None, env).unwrap();
    h.push_register(function.into()).unwrap();
    let a = wide_array(&mut h, 4096);
    h.push_register(a.into()).unwrap();
    let fresh = h.alloc_object(None).unwrap();
    let captured = h.alloc_object(None).unwrap();
    let late = h.alloc_object(None).unwrap();
    h.env_set(env, 2048, late.into()).unwrap();
    h.set_gc_threshold(0);
    h.safepoint().unwrap();
    assert!(h.marking);
    assert!(!h.envs.is_marked(env.0.index));
    if let Class::Array { elements, length } = h.class_mut(a).unwrap() {
        elements.truncate(1);
        elements[0] = fresh.into();
        *length = 1;
    }
    h.verify().unwrap();
    h.safepoint().unwrap();
    assert!(h.marking);
    assert!(h.envs.is_marked(env.0.index));
    assert!(!h.objects.is_marked(late.0.index));
    h.env_set(env, 0, captured.into()).unwrap();
    h.safepoint().unwrap();
    assert!(!h.marking);
    for o in [fresh, captured, late] {
        assert_eq!(h.proto(o), Ok(None));
    }
}

#[test]
fn incremental_mark_discards_cursor_on_retry_and_overflow() {
    // Overflow either on requeue or on pushing a child mid-scan.
    for (overflow, child) in [(true, false), (true, true), (false, false)] {
        let b = budget();
        let mut h = heap_with(&b, false);
        h.set_gc_threshold(usize::MAX);
        let a = wide_array(&mut h, 4096);
        let root = h.root(a.into()).unwrap();
        let tail = h.alloc_object(None).unwrap();
        let midway = h.alloc_object(None).unwrap();
        if let Class::Array { elements, .. } = h.class_mut(a).unwrap() {
            if child {
                elements[1024] = midway.into();
            }
            elements[4095] = tail.into();
        }
        h.set_gc_threshold(0);
        h.safepoint().unwrap();
        assert!(h.marking);
        assert!(!h.objects.is_marked(tail.0.index));
        if overflow {
            h.mark_stack_limit = Some(0);
            h.safepoint().unwrap();
            assert!(h.stats().rescans > 0);
            assert_eq!(h.proto(tail), Ok(None));
            assert_eq!(h.proto(midway).is_ok(), child);
            h.unroot(root).unwrap();
        } else {
            h.unroot(root).unwrap();
            let _pressure = b.charge(b.limit() - b.used()).unwrap();
            let _recovered = h.retry(|_| Ok(b.charge(4096)?)).unwrap();
            assert_eq!(h.stats().refusals, 1);
            assert_eq!(h.counts().objects, 0);
        }
        assert!(!h.marking);
        h.verify().unwrap();
    }
}

#[test]
fn incremental_mark_reaches_child_code_after_slicing_constants() {
    use super::run::{engine, Opts, TestHost};
    let (b, mut e) = engine(Opts::default());
    let mut src = td_alloc::BudgetString::with_capacity(&b, 8192).unwrap();
    src.try_push_str("(function(){return [").unwrap();
    for n in 0..1025 {
        src.try_push_str("'").unwrap();
        src.try_push(char::from_u32(0x4e00 + n).unwrap()).unwrap();
        src.try_push_str("',").unwrap();
    }
    src.try_push_str("()=>1]})").unwrap();
    e.heap.set_gc_threshold(usize::MAX);
    assert_eq!(
        e.run_script(&mut TestHost::default(), src.as_bytes(), u64::MAX),
        Ok(crate::Outcome::Normal)
    );
    let f = e.result().unwrap().object().unwrap();
    let h = &mut e.heap;
    let Class::Closure {
        code: Some(code), ..
    } = *h.class(f).unwrap()
    else {
        panic!("expected function");
    };
    let Class::Code(body) = h.class(code).unwrap() else {
        panic!("expected code");
    };
    assert!((1025..2048).contains(&body.consts.len()));
    let child = body.children[0];
    h.push_register(code.into()).unwrap();
    h.set_gc_threshold(0);
    h.safepoint().unwrap();
    assert!(h.objects.is_marked(code.0.index));
    assert!(!h.objects.is_marked(child.0.index));
    h.safepoint().unwrap();
    assert!(h.objects.is_marked(child.0.index));
    h.verify().unwrap();
}

/// In release with --ignored --nocapture, time the longest safepoint
/// in each collection. The arena sweep is tiny and verification off.
#[test]
#[ignore]
fn measure_wide_mark() {
    use std::time::{Duration, Instant};
    let mut h = heap_with(&budget(), false);
    h.verify_each = false;
    h.set_gc_threshold(usize::MAX);
    let array = wide_array(&mut h, 1 << 20);
    let root = h.root(array.into()).unwrap();
    let mut peaks = [Duration::ZERO; 9];
    let mut steps = 0;
    for peak in &mut peaks {
        h.set_gc_threshold(0);
        steps = 0;
        loop {
            let start = Instant::now();
            h.safepoint().unwrap();
            *peak = (*peak).max(start.elapsed());
            steps += 1;
            assert!(steps <= 1 << 20);
            if !h.marking {
                break;
            }
        }
    }
    peaks.sort_unstable();
    eprintln!(
        "1,048,576 elements in {steps} steps, median longest safepoint {:?}, worst {:?}",
        peaks[4], peaks[8]
    );
    h.unroot(root).unwrap();
}
