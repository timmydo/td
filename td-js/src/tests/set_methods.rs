//! Set composition and relationships (ECMA-262 2025 §24.2.4).
use super::run::{cases, engine, Opts, TestHost};
use crate::Termination;

#[test]
fn composition_order_and_identity() {
    cases(&[
        (
            r#"
        class Sub extends Set {
            get size(){throw 1}
            keys(){throw 2}
            has(){throw 3}
            static get [Symbol.species](){throw 4}
        }
        let a=new Sub([1,2,3]), b=new Map([[3,0],[2,0],[4,0]]);
        Set.prototype.add=()=>{throw 5};
        for(let k of ['union','difference','intersection','symmetricDifference']){
            let s=a[k](b);
            print(s.constructor===Set, [...s]);
        }
        print([...a], [...a.intersection({size:2,keys(){return b.keys()},has(){throw 6}})]);
        "#,
            "true 1,2,3,4\ntrue 1\ntrue 2,3\ntrue 1,4\n1,2,3 3,2\n",
        ),
        (
            r#"
        let a=new Set([0, NaN, undefined]), b={size:1,has(){throw 1},*keys(){yield -0;yield NaN;yield -0}};
        let i=[...a.intersection(b)];
        print(i.length,1/i[0],i[1],a.isDisjointFrom(b),a.isSupersetOf(b));
        let d=a.symmetricDifference(b);
        print(d.size,d.has(undefined));
        "#,
            "2 Infinity NaN false true\n1 true\n",
        ),
    ]);
}

/// The receiver needs Set data. The operand only needs a Set Record.
#[test]
fn set_operand_checks() {
    cases(&[(
        r#"
        let a=new Set([1]), b=new Map([[1,'a']]), count=0;
        for(let f of [a.union,a.intersection,a.difference,a.symmetricDifference,
                      a.isDisjointFrom,a.isSubsetOf,a.isSupersetOf]){
            for(let receiver of [b,Set.prototype,{}]){
                try{f.call(receiver,a)}catch(e){if(e instanceof TypeError)count++}
            }
            for(let other of [null,1,'',undefined]){
                try{f.call(a,other)}catch(e){if(e instanceof TypeError)count++}
            }
        }
        print(count,a.isSubsetOf(b));
        "#,
        "49 true\n",
    )]);
}

/// GetSetRecord checks both methods even when size decides the answer.
#[test]
fn set_record_observation() {
    cases(&[
        (
            r#"
        let a=new Set([1]), trace='', b={
            get size(){trace+='s';return {valueOf(){trace+='v';return '0.9'}}},
            get has(){trace+='h';return ()=>{throw 1}},
            get keys(){trace+='k';return ()=>{throw 2}}
        };
        try{a.isSubsetOf.call({},b)}catch(e){print(e.name,trace.length)}
        print(a.isSubsetOf(b),trace);
        for(let size of [NaN, -1, -Infinity, Symbol(), -0.9]){
            try{print(a.isSubsetOf({size,has(){},keys(){}}))}catch(e){print(e.name)}
        }
        try{a.isSupersetOf({size:Infinity,has(){},keys:3})}catch(e){print(e.name)}
        "#,
            "TypeError 0\nfalse svhk\nTypeError\nRangeError\nRangeError\nTypeError\nfalse\nTypeError\n",
        ),
        (
            r#"
        let s=new Set([1]), b={get size(){s.add(2);return 1},has(){throw 1},keys(){print(this===b);return [2].values()}};
        print([...s.intersection(b)]);
        "#,
            "true\n2\n",
        ),
    ]);
}

/// Receiver iteration is live except where difference walks a private copy.
#[test]
fn has_mutates_receiver() {
    cases(&[
        (
            r#"
        for(let op of ['difference','intersection','isSubsetOf','isDisjointFrom']){
            let a=new Set([1,2,3]), log=[], b={
                size:Infinity,keys(){throw 1},
                get has(){return function(v){
                    if(this!==b)throw 2;
                    log.push(v);
                    if(log.length===1){a.clear();a.add(4);a.add(1)}
                    return op==='isDisjointFrom'?false:v!==2;
                }}
            };
            let r=a[op](b);
            print(log,typeof r==='boolean'?r:[...r]);
        }
        "#,
            "1,2,3 2\n1,4,1 1,4\n1,4,1 true\n1,4,1 true\n",
        ),
        (
            r#"
        let a=new Set([{id:42}]);
        let i=a.intersection({size:1,has(v){a.clear();return {}},keys(){}});
        print([...i][0].id);
        "#,
            "42\n",
        ),
    ]);
}

/// The snapshot can fall before or after obtaining the keys iterator.
#[test]
fn keys_mutate_receiver() {
    cases(&[(
        r#"
        for(let op of ['union','symmetricDifference','difference','intersection']){
            let a=new Set([1,2]), b={
                size:1,has(){throw 1},keys(){
                    a.add(3);
                    let keys=[2,2,3,5,6,6].values();
                    return {get next(){
                        a.add(4);
                        return ()=>{a.delete(2);a.add(5);return keys.next()};
                    }}
                }
            };
            print([...a[op](b)], [...a]);
        }
        "#,
        "1,2,3,4,5,6 1,3,4,5\n1,2,4,6 1,3,4,5\n1 1,3,4,5\n3,5 1,3,4,5\n",
    )]);
}

/// Early failure closes a keys iterator. An abrupt step propagates directly.
#[test]
fn relationship_shortcuts() {
    cases(&[(
        r#"
        let a=new Set([1,2,3]);
        function b(value){return {size:1,has(){throw 1},keys(){
            return {next(){if(value===4)throw 'step';return {value}},
                return(){print('close',value);if(value===5)return 1;return {}}}
        }}}
        print(a.isDisjointFrom(b(1)),a.isSupersetOf(b(0)));
        for(let v of [4,5])try{a.isSupersetOf(b(v))}catch(e){print(e.name||e)}
        print(a.isSupersetOf(new Set([1,3])),a.isDisjointFrom(new Set([0])));
        let larger={size:Infinity,keys(){throw 1},has(v){print(v);return 0}};
        print(a.isSubsetOf(larger),a.isSupersetOf(larger));
        "#,
        "close 1\nclose 0\nfalse false\nstep\nclose 5\nTypeError\ntrue true\n1\nfalse false\n",
    )]);
}

/// A set-like object's keys helper forwards early return to its source.
#[test]
fn set_like_iterator_helpers() {
    cases(&[(
        r#"
        function* source(){
            try{yield 1;yield 2;yield 3}finally{print('close')}
        }
        let b={size:2,has(){throw 1},keys(){
            return source().filter(x=>x>1).map(x=>{print(x);return x*2})
        }};
        let a=new Set([1,2,4]);
        print(a.isDisjointFrom(b));
        print(a.union(b).values().drop(1).toArray());
        "#,
        "2\nclose\nfalse\n2\n3\nclose\n2,4,6\n",
    )]);
}

#[test]
fn unbounded_walks_observe_deadline() {
    let (_, mut e) = engine(Opts::default());
    let mut host = TestHost {
        deadline: Some(2),
        ..TestHost::default()
    };
    for src in [
        "new Set().union({size:0,has(){},keys(){return {next(){return {value:1}}}}})",
        "let a=new Set([1]);a.isSubsetOf({size:1,has(v){a.delete(v);a.add(v);return true},keys(){}})",
    ] {
        host.clock = 0;
        assert_eq!(
            e.run_script(&mut host, src.as_bytes(), u64::MAX),
            Err(Termination::Deadline)
        );
    }
}
