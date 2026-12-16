//! A seeded random mutator against a model of what it built
//! (td-js/DESIGN.md, "Collection", "Testing"): it allocates, links and
//! drops objects, strings, symbols and closures under random roots, and
//! after every full collection holds that no live referent was freed, no
//! dead one kept, every count matches a recount, and every handle to a
//! dead referent fails its check. Budget stepping refuses each allocation
//! in turn and holds the heap consistent after each refusal.

use super::heap::{assert_exact, budget, heap_with, reachable, KEY};
use crate::{
    Attrs, Heap, HeapOptions, Local, ObjRef, PropertyKey, Rooted, Scope, StrRef, StrView,
    Termination, Value, MAX_SHAPE_PROPERTIES, MAX_TRANSITIONS,
};
use std::collections::HashSet;
use td_alloc::Budget;

struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        self.0 = x;
        x.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }
    fn below(&mut self, n: usize) -> usize {
        (self.next() % n as u64) as usize
    }
}

const KEYS: &[&str] = &[
    "a",
    "b",
    "c",
    "d",
    "e",
    "f",
    "g",
    "length",
    "caf\u{e9}",
    "\u{3b1}\u{3b2}",
];

/// A key's name: the fixed few most of the time, else one of 400 more,
/// so objects pass MAX_SHAPE_PROPERTIES and shapes MAX_TRANSITIONS.
fn key_name(k: usize) -> String {
    KEYS.get(k)
        .map_or_else(|| format!("n{k}"), |name| name.to_string())
}

fn pick_key(rng: &mut Rng) -> usize {
    if rng.below(2) == 0 {
        KEYS.len() + rng.below(400)
    } else {
        rng.below(KEYS.len())
    }
}

#[derive(Clone, Copy, PartialEq, Debug)]
enum Val {
    Imm(Value),
    Node(usize),
}

enum Node {
    Str(Vec<u16>),
    Sym(Option<usize>),
    Obj {
        props: Vec<(usize, Val, Attrs)>,
        proto: Option<usize>,
        env: Option<usize>,
    },
    Env {
        parent: Option<usize>,
        slots: Vec<Val>,
    },
}

enum Hold {
    Root(Rooted),
    Local(Local, usize),
    Register(u32),
}

struct Model {
    nodes: Vec<Option<(Node, Value)>>,
    /// Each root: the node it holds and how.
    roots: Vec<(usize, Hold)>,
    scopes: Vec<Scope>,
}

impl Model {
    fn value(&self, v: Val) -> Value {
        match v {
            Val::Imm(v) => v,
            Val::Node(n) => self.nodes[n].as_ref().unwrap().1,
        }
    }

    fn add(&mut self, node: Node, value: Value) -> usize {
        self.nodes.push(Some((node, value)));
        self.nodes.len() - 1
    }

    fn edges(node: &Node) -> Vec<usize> {
        let of = |v: &Val| match v {
            Val::Node(n) => Some(*n),
            Val::Imm(_) => None,
        };
        match node {
            Node::Str(_) => vec![],
            Node::Sym(d) => d.iter().copied().collect(),
            Node::Obj { props, proto, env } => props
                .iter()
                .filter_map(|(_, v, _)| of(v))
                .chain(proto.iter().copied())
                .chain(env.iter().copied())
                .collect(),
            Node::Env { parent, slots } => slots
                .iter()
                .filter_map(of)
                .chain(parent.iter().copied())
                .collect(),
        }
    }

    fn reachable(&self) -> HashSet<usize> {
        let mut seen = HashSet::new();
        let mut stack: Vec<usize> = self.roots.iter().map(|(n, _)| *n).collect();
        while let Some(n) = stack.pop() {
            if seen.insert(n) {
                stack.extend(Self::edges(&self.nodes[n].as_ref().unwrap().0));
            }
        }
        seen
    }

    /// A rooted node of a kind `pick` accepts, if any.
    fn rooted(&self, rng: &mut Rng, pick: impl Fn(&Node) -> bool) -> Option<usize> {
        let found: Vec<usize> = self
            .roots
            .iter()
            .map(|(n, _)| *n)
            .filter(|&n| pick(&self.nodes[n].as_ref().unwrap().0))
            .collect();
        (!found.is_empty()).then(|| found[rng.below(found.len())])
    }
}

fn atom(heap: &Heap, name: &str) -> Option<StrRef> {
    let units: Vec<u16> = name.encode_utf16().collect();
    let view = StrView::Utf16(&units);
    heap.find_atom(heap.atom_hash(view.units()), view)
}

fn random_units(rng: &mut Rng) -> Vec<u16> {
    let len = rng.below(12);
    let wide = rng.below(3) == 0;
    (0..len)
        .map(|_| {
            if wide && rng.below(2) == 0 {
                0x100 + rng.below(0xD000) as u16
            } else {
                0x20 + rng.below(0xE0) as u16
            }
        })
        .collect()
}

fn hold(heap: &mut Heap, model: &mut Model, rng: &mut Rng, n: usize) -> Result<(), Termination> {
    let value = model.nodes[n].as_ref().unwrap().1;
    let hold = match rng.below(3) {
        0 => Hold::Root(heap.root(value)?),
        1 if !model.scopes.is_empty() => {
            let depth = model.scopes.len() - 1;
            Hold::Local(heap.local(&model.scopes[depth], value)?, depth)
        }
        _ => Hold::Register(heap.push_register(value)?),
    };
    model.roots.push((n, hold));
    Ok(())
}

/// One random step. Every allocation it asks for may collect.
fn step(heap: &mut Heap, model: &mut Model, rng: &mut Rng) -> Result<(), Termination> {
    match rng.below(16) {
        0 | 1 => {
            let units = random_units(rng);
            let s = heap.alloc_string(StrView::Utf16(&units))?;
            let n = model.add(Node::Str(units), s.into());
            hold(heap, model, rng, n)?;
        }
        2 | 3 => {
            let proto = if rng.below(3) == 0 {
                model.rooted(rng, |n| matches!(n, Node::Obj { .. }))
            } else {
                None
            };
            let p = proto.map(|p| model.value(Val::Node(p)).object().unwrap());
            let o = heap.alloc_object(p)?;
            let n = model.add(
                Node::Obj {
                    props: vec![],
                    proto,
                    env: None,
                },
                o.into(),
            );
            hold(heap, model, rng, n)?;
        }
        4 => {
            let d = model.rooted(rng, |n| matches!(n, Node::Str(_)));
            let ds = d.map(|d| model.value(Val::Node(d)).string().unwrap());
            let sym = heap.alloc_symbol(ds)?;
            let n = model.add(Node::Sym(d), sym.into());
            hold(heap, model, rng, n)?;
        }
        5 => {
            // A closure over a fresh environment whose bindings are
            // rooted values; the environment is held only by the closure.
            let a = model.rooted(rng, |_| true);
            let len = 1 + rng.below(3) as u32;
            let env = heap.alloc_env(None, len)?;
            let mut slots = vec![Val::Imm(Value::UNDEFINED); len as usize];
            if let Some(a) = a {
                heap.env_set(env, 0, model.value(Val::Node(a)))?;
                slots[0] = Val::Node(a);
            }
            let f = heap.alloc_closure(None, env)?;
            let e = model.add(
                Node::Env {
                    parent: None,
                    slots,
                },
                Value::UNDEFINED,
            );
            let n = model.add(
                Node::Obj {
                    props: vec![],
                    proto: None,
                    env: Some(e),
                },
                f.into(),
            );
            hold(heap, model, rng, n)?;
        }
        6..=9 => {
            // Half the time the first object rooted, a hub that grows past
            // the shape bound into a dictionary.
            let hub = model
                .roots
                .iter()
                .map(|(n, _)| *n)
                .find(|&n| matches!(model.nodes[n].as_ref().unwrap().0, Node::Obj { .. }));
            let to_hub = rng.below(2) == 0;
            let chosen = if to_hub {
                hub
            } else {
                model.rooted(rng, |n| matches!(n, Node::Obj { .. }))
            };
            let Some(o) = chosen else {
                return Ok(());
            };
            let k = if to_hub {
                KEYS.len() + rng.below(400)
            } else {
                pick_key(rng)
            };
            let attrs = if rng.below(6) == 0 {
                Attrs::new(Attrs::ENUMERABLE)
            } else {
                Attrs::DEFAULT
            };
            let v = match rng.below(3) {
                0 => Val::Imm(Value::int(rng.below(100) as i32)),
                _ => model
                    .rooted(rng, |_| true)
                    .map_or(Val::Imm(Value::NULL), Val::Node),
            };
            let key = PropertyKey::String(heap.intern_str(&key_name(k))?);
            let obj = model.value(Val::Node(o)).object().unwrap();
            heap.define_own(obj, key, model.value(v), attrs)?;
            let Some((Node::Obj { props, .. }, _)) = model.nodes[o].as_mut() else {
                panic!()
            };
            match props.iter_mut().find(|(pk, _, _)| *pk == k) {
                Some(p) => (p.1, p.2) = (v, attrs),
                None => props.push((k, v, attrs)),
            }
        }
        10 => {
            let Some(o) = model.rooted(rng, |n| matches!(n, Node::Obj { .. })) else {
                return Ok(());
            };
            let k = pick_key(rng);
            let obj = model.value(Val::Node(o)).object().unwrap();
            let gone = match atom(heap, &key_name(k)) {
                Some(a) => heap.delete_own(obj, PropertyKey::String(a))?,
                None => false,
            };
            let Some((Node::Obj { props, .. }, _)) = model.nodes[o].as_mut() else {
                panic!()
            };
            let had = props.iter().position(|(pk, _, _)| *pk == k);
            assert_eq!(gone, had.is_some());
            if let Some(i) = had {
                props.remove(i);
            }
        }
        11 | 12 => {
            if model.roots.is_empty() {
                return Ok(());
            }
            // The first root stays, so the hub (the first object root) changes
            // less often.
            let i = rng.below(model.roots.len());
            if i == 0 {
                return Ok(());
            }
            match &model.roots[i].1 {
                Hold::Root(_) => {
                    let (_, Hold::Root(r)) = model.roots.remove(i) else {
                        panic!()
                    };
                    heap.unroot(r)?;
                }
                Hold::Register(reg) => {
                    let reg = *reg;
                    heap.set_register(reg, Value::UNDEFINED)?;
                    model.roots.remove(i);
                }
                Hold::Local(..) => {}
            }
        }
        13 => {
            if model.scopes.len() < 4 && rng.below(2) == 0 {
                model.scopes.push(heap.open_scope()?);
            } else if let Some(scope) = model.scopes.pop() {
                heap.close_scope(&scope)?;
                let depth = model.scopes.len();
                model
                    .roots
                    .retain(|(_, h)| !matches!(h, Hold::Local(_, d) if *d >= depth));
            }
        }
        14 => {
            // Garbage: made and dropped at once.
            let o = heap.alloc_object(None)?;
            let s = heap.alloc_str("garbage")?;
            let _ = (o, s);
        }
        _ => check(heap, model),
    }
    Ok(())
}

/// After a full collection: the heap is exactly what the model reaches,
/// and every handle to an unreachable node is stale.
fn check(heap: &mut Heap, model: &mut Model) {
    heap.collect().unwrap();
    heap.verify().unwrap();
    for (n, hold) in &model.roots {
        let held = match hold {
            Hold::Root(r) => heap.rooted(r),
            Hold::Local(l, _) => heap.get_local(*l),
            Hold::Register(i) => heap.register(*i),
        };
        assert_eq!(held, Ok(model.nodes[*n].as_ref().unwrap().1));
    }
    let live = model.reachable();
    let mut counts = crate::Counts::default();
    let mut keys_used = HashSet::new();
    for (i, slot) in model.nodes.iter().enumerate() {
        let Some((node, value)) = slot else { continue };
        if !live.contains(&i) {
            if !value.is_undefined() {
                assert!(heap.check(*value).is_err(), "dead node {i} still live");
            }
            continue;
        }
        match node {
            Node::Str(units) => {
                counts.strings += 1;
                let s = heap.string(value.string().unwrap()).unwrap();
                assert!(s.units().eq(units.iter().copied()), "string {i}");
            }
            Node::Sym(d) => {
                counts.symbols += 1;
                let got = heap.symbol_description(value.symbol().unwrap()).unwrap();
                assert_eq!(got.map(Value::from), d.map(|d| model.value(Val::Node(d))));
            }
            Node::Obj { props, proto, env } => {
                counts.objects += 1;
                let o = value.object().unwrap();
                assert_eq!(heap.property_count(o).unwrap() as usize, props.len());
                for &(k, v, attrs) in props {
                    keys_used.insert(k);
                    let key = PropertyKey::String(atom(heap, &key_name(k)).unwrap());
                    let got = heap.get_own(o, key).unwrap();
                    assert_eq!(got, Some((model.value(v), attrs)), "object {i} key {k}");
                }
                let p = heap.proto(o).unwrap().map(Value::from);
                assert_eq!(p, proto.map(|p| model.value(Val::Node(p))));
                assert_eq!(heap.closure_env(o).unwrap().is_some(), env.is_some());
                if let (Some(e), Some(env)) = (heap.closure_env(o).unwrap(), env) {
                    let Some((Node::Env { slots, .. }, _)) = model.nodes[*env].as_ref() else {
                        panic!()
                    };
                    for (j, &v) in slots.iter().enumerate() {
                        assert_eq!(heap.env_get(e, j as u32).unwrap(), model.value(v));
                    }
                }
            }
            Node::Env { .. } => counts.envs += 1,
        }
    }
    counts.strings += keys_used.len() as u32;
    let got = heap.counts();
    assert_eq!(
        (got.objects, got.strings, got.symbols, got.envs),
        (counts.objects, counts.strings, counts.symbols, counts.envs),
        "heap against model"
    );
    assert_eq!(got, reachable(heap), "heap against the tests' own walk");
    // Forget the dead.
    for (i, slot) in model.nodes.iter_mut().enumerate() {
        if !live.contains(&i) {
            *slot = None;
        }
    }
}

fn run(seed: u64, steps: usize, stress: bool, mark_stack_limit: Option<usize>) {
    let b = budget();
    let mut heap = heap_with(&b, stress);
    heap.mark_stack_limit = mark_stack_limit;
    let mut model = Model {
        nodes: vec![],
        roots: vec![],
        scopes: vec![],
    };
    let mut rng = Rng(seed);
    let (mut wide, mut fanned) = (false, false);
    let mut partial = false;
    for i in 0..steps {
        if !stress && mark_stack_limit.is_none() && i % 32 == 0 {
            heap.set_gc_threshold(0);
        }
        partial |= heap.marking;
        step(&mut heap, &mut model, &mut rng).unwrap();
        fanned |= (0..heap.shapes.len())
            .filter_map(|i| heap.shapes.live_at(i))
            .any(|s| s.children == MAX_TRANSITIONS);
        wide |= model.nodes.iter().flatten().any(|(n, _)| {
            matches!(n, Node::Obj { props, .. } if props.len() as u32 > MAX_SHAPE_PROPERTIES)
        });
    }
    if !stress && mark_stack_limit.is_none() {
        assert!(partial);
    }
    assert!(wide || steps < 2000, "no object passed the shape bound");
    assert!(
        fanned || steps < 4000,
        "no shape reached the transition bound"
    );
    check(&mut heap, &mut model);
    while let Some(scope) = model.scopes.pop() {
        heap.close_scope(&scope).unwrap();
    }
    for (_, hold) in model.roots.drain(..) {
        if let Hold::Root(r) = hold {
            heap.unroot(r).unwrap();
        }
    }
    heap.truncate_registers(0);
    assert_exact(&mut heap);
    assert_eq!(
        heap.counts(),
        crate::Counts {
            shapes: 1,
            ..Default::default()
        }
    );
}

#[test]
fn random_mutator_matches_its_model() {
    for seed in [0x5EED_0001, 0x5EED_0002, 0x5EED_0003] {
        run(seed, 4000, false, None);
    }
}

#[test]
fn random_mutator_under_stress() {
    for seed in [0x5EED_1001, 0x5EED_1002] {
        run(seed, 700, true, None);
    }
}

#[test]
fn random_mutator_with_a_tiny_mark_stack() {
    run(0x5EED_2001, 2000, false, Some(2));
}

/// Refuses each reservation in turn (the budget's attempts stepped from
/// zero): every refusal is out of memory, never a fault or a panic, and
/// leaves the heap consistent and every rooted value intact.
#[test]
fn budget_stepping_leaves_the_heap_consistent() {
    let mut attempts = 0;
    loop {
        let b = Budget::with_reservation_limit(64 << 20, attempts).unwrap();
        let mut options = HeapOptions::new(KEY);
        options.verify = true;
        let Ok(mut heap) = Heap::new(&b, options) else {
            attempts += 1;
            continue;
        };
        let mut model = Model {
            nodes: vec![],
            roots: vec![],
            scopes: vec![],
        };
        let mut rng = Rng(0x5EED_3001);
        let mut finished = true;
        for _ in 0..400 {
            match step(&mut heap, &mut model, &mut rng) {
                Ok(()) => {}
                Err(e) => {
                    assert_eq!(e, Termination::OutOfMemory, "attempts {attempts}");
                    finished = false;
                    break;
                }
            }
        }
        // A refusal changed nothing the model does not know: the heap,
        // collected, is still exactly the model.
        check(&mut heap, &mut model);
        // What the model holds rooted is still there, unchanged.
        for (n, _) in &model.roots {
            let value = model.nodes[*n].as_ref().unwrap().1;
            heap.check(value).unwrap();
            if let (Some(Node::Str(units)), Some(s)) =
                (model.nodes[*n].as_ref().map(|x| &x.0), value.string())
            {
                assert!(heap.string(s).unwrap().units().eq(units.iter().copied()));
            }
        }
        if finished {
            assert!(attempts > 50, "the run needed only {attempts} reservations");
            break;
        }
        attempts += 1;
    }
}

/// A byte budget stepped up: each refusal is out of memory, and after one,
/// letting go of the roots makes room to allocate again.
#[test]
fn byte_stepping_recovers() {
    for limit in (64 << 10..=1 << 20).step_by(48 << 10) {
        let b = Budget::new(limit).unwrap();
        let mut options = HeapOptions::new(KEY);
        options.verify = true;
        let Ok(mut heap) = Heap::new(&b, options) else {
            continue;
        };
        let mut model = Model {
            nodes: vec![],
            roots: vec![],
            scopes: vec![],
        };
        let mut rng = Rng(0x5EED_4001 ^ limit as u64);
        let mut refused = false;
        for _ in 0..3000 {
            if let Err(e) = step(&mut heap, &mut model, &mut rng) {
                assert_eq!(e, Termination::OutOfMemory);
                refused = true;
                break;
            }
        }
        check(&mut heap, &mut model);
        if !refused {
            continue;
        }
        while let Some(scope) = model.scopes.pop() {
            heap.close_scope(&scope).unwrap();
        }
        for (_, hold) in model.roots.drain(..) {
            if let Hold::Root(r) = hold {
                heap.unroot(r).unwrap();
            }
        }
        heap.truncate_registers(0);
        heap.collect().unwrap();
        let o: ObjRef = heap.alloc_object(None).unwrap();
        heap.check(o.into()).unwrap();
    }
}
