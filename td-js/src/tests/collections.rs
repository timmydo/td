//! Keyed collections (§24.1, §24.2).
use super::run::{cases, engine, Opts, TestHost};
use crate::{Outcome, Termination};

#[test]
fn keyed_identity() {
    cases(&[
        ("let a={},b={},s=Symbol(),t=Symbol();let m=new Map([[a,1],[s,2],[b,3],[t,4],[NaN,5],[-0,6],[0,7]]);print(m.size,m.get(a),m.get(b),m.get(t),m.get(s),m.get(0/0),m.get(-0));print(1/[...m.keys()][5],m.delete(-0),m.delete(0))", "6 1 3 4 2 5 7\nInfinity true false\n"),
        ("let s=new Set([1,1,'1',-0,0,null,undefined,NaN,NaN]);print(s.size,s.add(1)===s,s.has(NaN),s.delete('1'),s.has('1'),s.has(1));print(s.clear(),s.size)", "6 true true true false true\nundefined 0\n"),
        ("let k='a'.repeat(50),m=new Map([[k+'😀', {x:3}]]);print(m.get('a'.repeat(25).repeat(2)+'😀').x,m.has(k),m.set('a'.repeat(50)+'😀',4)===m,m.size)", "3 false true 1\n"),
        ("let x={toString(){throw 1},valueOf(){throw 2}},m=new Map([[x,undefined]]);Object.freeze(m);print(m.has(x),m.get(x),m.set(m,m).get(m)===m)", "true undefined true\n"),
    ]);
}

#[test]
fn live_order() {
    cases(&[
        ("let m=new Map([[1,'a'],[2,'b'],[3,'c']]);let i=m.entries();print(i.next().value);m.delete(2);m.set(1,'d');m.set(3,'e');m.set(2,'f');print(i.next().value,i.next().value);m.clear();m.set(4,'g');print(i.next().value,i.next().done);m.set(5,'h');print(i.next().done)", "1,a\n3,e 2,f\n4,g true\ntrue\n"),
        ("let s=new Set([1,2,3]);s.forEach(function(v,k,o){print(v,k,o===s,this.x);if(v===1){s.clear();s.add(4);s.add(5)}},{x:6});print([...s.entries()])", "1 1 true 6\n4 4 true 6\n5 5 true 6\n4,4,5,5\n"),
        ("let m=new Map([[1,'a'],[2,'b']]);m.forEach((v,k,o)=>{print(v,k,o===m);if(v==='a'){m.delete(1);m.set(1,'c');m.set(2,'d')}})", "a 1 true\nd 2 true\nc 1 true\n"),
        ("let s=new Set();for(let k=0;k<16;k++)s.add(k);let i=s.keys();print(i.next().value);for(let k=0;k<14;k++)s.delete(k);for(let k=16;k<22;k++)s.add(k);print([...i]);print([...s])", "0\n14,15,16,17,18,19,20,21\n14,15,16,17,18,19,20,21\n"),
    ]);
}

#[test]
fn collection_protocols() {
    cases(&[
        ("let m=new Map([['a',1],['b',2]]);let i=m.entries().map(([k,v])=>k+v);print(i.next().value);m.delete('b');m.set('c',3);print(i.toArray());let s=new Set(m.values().filter(v=>v>1));print(Iterator.from(s).reduce((x,y)=>x+y,0))", "a1\nc3\n3\n"),
        ("class M extends Map {get set(){print('set');return super.set}}let m=new M([[1,2],[3,4]]);print(m instanceof M,m.size,M[Symbol.species]===M,Map.prototype[Symbol.iterator]===Map.prototype.entries);print(Set.prototype.keys===Set.prototype.values,Set.prototype[Symbol.iterator]===Set.prototype.values)", "set\ntrue 2 true true\ntrue true\n"),
        ("class S extends Set { add(v){print(v);if(v===2)throw 8} }function* g(){try{yield 1;yield 2}finally{print('close');throw 9}}try{new S(g())}catch(e){print(e)}try{new Map(g())}catch(e){print(e.name)}", "1\n2\nclose\n8\nclose\nTypeError\n"),
        ("let m=new Map(),s=new Set();for(let f of [()=>Map(),()=>Set(),()=>m.has.call(s,1),()=>s.add.call(m,1),()=>m.keys().next.call(s.keys()),()=>s.values().next.call([][Symbol.iterator]())])try{f()}catch(e){print(e.name)}", "TypeError\nTypeError\nTypeError\nTypeError\nTypeError\nTypeError\n"),
        ("for(let o of [new Map(),new Set()])print(Object.prototype.toString.call(o),Object.prototype.toString.call(o.entries()))", "[object Map] [object Map Iterator]\n[object Set] [object Set Iterator]\n"),
    ]);
}

#[test]
fn grouping_and_upsert() {
    cases(&[
        ("let k={},a=[k,2,k,4];let m=Map.groupBy(a,(x,i)=>x===k?k:-0);print(m.size,m.get(k)[1]===k,m.get(0),1/[...m.keys()][1])", "2 true 2,4 Infinity\n"),
        ("let m=new Map([[1,undefined]]);print(m.getOrInsert(1,2),m.getOrInsertComputed(-0,x=>{print(1/x);m.set(x,4);m.set(2,3);return 5}));print([...m.keys()],m.get(0));try{m.getOrInsertComputed(1,null)}catch(e){print(e.name)}", "Infinity\nundefined 5\n1,0,2 5\nTypeError\n"),
    ]);
}

#[test]
fn collection_churn() {
    let (_, mut e) = engine(Opts {
        budget: 2 << 20,
        verify: true,
        ..Opts::default()
    });
    let mut h = TestHost::default();
    let src = b"let m=new Map();for(let k=0;k<60000;k++){m.set(k,k);m.delete(k-40)}print(m.size,[...m.keys()][0])";
    assert_eq!(e.run_script(&mut h, src, u64::MAX), Ok(Outcome::Normal));
    assert_eq!(h.out, "40 59960\n");
    h.cancel_after_lines = Some(2);
    assert_eq!(
        e.run_script(
            &mut h,
            b"m.forEach((v,k)=>{m.delete(k);m.set(k,k);if(k===59960)print(k)})",
            u64::MAX
        ),
        Err(Termination::Cancelled)
    );
    assert_eq!(
        e.run_script(&mut TestHost::default(), b"m.clear()", u64::MAX),
        Ok(Outcome::Normal)
    );
}

#[test]
fn refused_growth_preserves_entries() {
    use crate::heap::collection::{Collection, Kind};
    use crate::Value;
    let budget = td_alloc::Budget::new(1024).unwrap();
    let mut m = Collection::new(&budget, Kind::Map).unwrap();
    let empty = budget.used();
    let hash = super::KEY;
    let mut count = 0;
    loop {
        match m.put(hash, Value::int(count), Value::int(-count)) {
            Ok(()) => count += 1,
            Err(t) => {
                assert_eq!(t, Termination::OutOfMemory);
                break;
            }
        }
    }
    assert!(count >= 4);
    assert_eq!(m.len(), count as usize);
    for i in 0..count {
        assert_eq!(m.get(hash, Value::int(i)), Some(Value::int(-i)));
    }
    for i in (0..count).step_by(2) {
        assert!(m.delete(hash, Value::int(i)).unwrap());
    }
    // Reusing the holes needs no extra room.
    for i in (0..count).step_by(2) {
        m.put(hash, Value::int(i), Value::int(i)).unwrap();
    }
    for i in 0..count {
        let expected = if i % 2 == 0 { i } else { -i };
        assert_eq!(m.get(hash, Value::int(i)), Some(Value::int(expected)));
    }
    m.clear();
    assert_eq!(budget.used(), empty);
}
