//! AsyncIteratorClose and ForIn/OfBodyEvaluation (§7.4, §14.7.5),
//! Async-from-Sync Iterator Objects (§27.1.4).
use super::run::{cases, engine, Opts, TestHost};
use crate::interp::I;
use crate::Outcome;

#[test]
fn async_steps() {
    cases(&[
        ("let src={[Symbol.asyncIterator](){return this},get [Symbol.iterator](){throw 9},i:0,get next(){print('get');return function(){print('step',arguments.length);return {done:this.i++>0,value:Promise.resolve(8)}}}};(async()=>{for await(let x of src)print(x instanceof Promise,await x)})();print('end')",
         "get\nstep 0\nend\ntrue 8\nstep 0\n"),
        ("let src={[Symbol.asyncIterator]:null,*[Symbol.iterator](){yield Promise.resolve(4);yield {then(f){f(7)}}}};(async()=>{for await(let x of src)print(x); print('done')})(); Promise.resolve().then(()=>print('job'))",
         "job\n4\n7\ndone\n"),
        ("async function f(){let a=[];for await(const [k,v] of [[1,2],[2,4]]){a.push(()=>k+v);await 0}print(a[0](),a[1]());let async;for await(async of '😀')print(async)} f()",
         "3 6\n😀\n"),
        ("async function f(){let g;for await (let x of (g=()=>x,[1])){try{g()}catch(e){print(e.name)}}}f()",
         "ReferenceError\n"),
        ("let src={[Symbol.asyncIterator](){return this},next(){return {done:true,get value(){throw 8}}}};(async()=>{for await(let x of src);print('done')})()",
         "done\n"),
        ("let src={[Symbol.asyncIterator](){return this},next(){return Promise.reject(8)},return(){print('bad')}};(async()=>{for await(let x of src);})().catch(print)",
         "8\n"),
        ("let src={[Symbol.asyncIterator](){return this},next(){return 1},return(){print('bad')}};(async()=>{for await(let x of src);})().catch(e=>print(e.name))",
         "TypeError\n"),
    ]);
}

#[test]
fn async_close() {
    cases(&[
        ("let src={[Symbol.asyncIterator](){return this},next(){return {}},async return(){print('close',arguments.length);await 0;print('closed');return {}}};async function f(){try{for await(let x of src)return 7}finally{print('finally')}}f().then(print)",
         "close 0\nclosed\nfinally\n7\n"),
        ("let src={[Symbol.asyncIterator](){return this},next(){return {}},return(){return Promise.reject(9)}};async function f(){try{for await(let x of src)break}catch(e){print(e)}for await(let x of src)throw 7}f().catch(print)",
         "9\n7\n"),
        ("let src={[Symbol.asyncIterator](){return this},next(){return {}},return(){return 1}};async function f(){for await(let x of src)return 42}f().catch(e=>print(e.name))",
         "TypeError\n"),
        ("let src={[Symbol.asyncIterator](){return this},next(){return {value:null}},get return(){print('get');throw 8}};async function f(){for await(let {x} of src);}f().catch(e=>print(e.name))",
         "get\nTypeError\n"),
        ("function* g(n){try{yield n}finally{print('close',n)}};(async()=>{outer:for await(let a of g(1)){for await(let b of g(2)){try{continue outer} finally{await 0;print('fin')}}}print('done')})()",
         "fin\nclose 2\nclose 1\ndone\n"),
        ("function* g(){try{yield Promise.reject(4)}finally{print('close');throw 8}};(async()=>{for await(let x of g());})().catch(print)",
         "close\n4\n"),
        ("let p=Promise.resolve(3);Object.defineProperty(p,'constructor',{get(){throw 5}});function* g(){try{yield p}finally{print('close')}};(async()=>{for await(let x of g());})().catch(print);print('end')",
         "close\nend\n5\n"),
        ("let src={[Symbol.iterator](){return this},next(){return {get value(){throw 4}}},return(){print('bad')}};(async()=>{for await(let x of src);})().catch(print)",
         "4\n"),
    ]);
}

// The adapter is hidden from script. Expose one only in this test to
// exercise its inherited methods and both present and absent arguments.
#[test]
fn adapter_protocol() {
    let (_budget, mut e) = engine(Opts {
        stress: true,
        verify: true,
        ..Opts::default()
    });
    let mut host = TestHost::default();
    let make = b"let s={[Symbol.iterator](){return this}, next(x){print('next',arguments.length);return {value:Promise.resolve(x)}}};s";
    assert_eq!(
        e.run_script(&mut host, make, 1_000_000).unwrap(),
        Outcome::Normal
    );
    let s = e.result().unwrap();
    e.rooted(|e| {
        let (it, _) = e.async_iterator_record(&mut host, s)?;
        e.define_data(&mut host, s, e.intr_key(I::Value)?, it)
    })
    .unwrap();
    let use_adapter = br"
        let i=s.value;
        print(i.next.length,i.throw.length,i.return.length);
        print(i[Symbol.asyncIterator]()===i,i[Symbol.asyncIterator].name);
        (async()=>{
            s.next=null;
            print((await i.next(1)).value);
            print((await i.next()).done);
            print((await i.return(7)).value);
            s.return=function(){print('close', arguments.length);return {done:true}};
            try {await i.throw(8)} catch(e){print(e.name)}
            s.throw=function(x){print('throw',arguments.length);return {value:Promise.reject(x)}};
            try {await i.throw(9)} catch(e){print(e)}
            s.return=()=>({value:Promise.reject(3)});
            try {await i.return()} catch(e){print(e)}
        })()";
    assert_eq!(
        e.run_script(&mut host, use_adapter, 1_000_000).unwrap(),
        Outcome::Normal
    );
    assert_eq!(host.out, "0 0 0\ntrue [Symbol.asyncIterator]\nnext 1\n1\nnext 0\nfalse\n7\nclose 0\nTypeError\nthrow 1\nclose 0\n9\n3\n");
}

#[test]
/// ECMA-262 sec-array.fromasync.
fn from_async_builds_in_sequence() {
    super::run::cases(&[
        ("let a=[1,Promise.resolve(3)]; Array.fromAsync(a,async function(v,k){print(v,k,this.n);return v+this.n},{n:1}).then(print);print('sync')",
         "sync\n1 0 1\n3 1 1\n2,4\n"),
        ("let input={get 0(){print('first');return Promise.resolve(7)},get 1(){print('second');return 9},length:2};function C(n){print(n)};Array.fromAsync.call(C,input,x=>{print(x);return x*2}).then(a=>print(a instanceof C,a[0],a[1],a.length));print('sync')",
         "2\nfirst\nsync\n7\nsecond\n9\ntrue 14 18 2\n"),
        ("let p=Promise.resolve(5);let it={[Symbol.asyncIterator](){return this},i:0,next(){return {value:p,done:this.i++>0}}};Array.fromAsync(it).then(a=>print(a[0]===p))",
         "true\n"),
        ("let it={[Symbol.asyncIterator](){return this},next(){return {value:1}},async return(){await 1;print('close');throw 99}};Array.fromAsync(it,async ()=>{throw 42}).catch(print)",
         "close\n42\n"),
        ("let it={[Symbol.iterator](){return this},next(){return {value:Promise.reject(23)}},return(){print('closed');return {}}};Array.fromAsync(it).catch(print)",
         "closed\n23\n"),
    ]);
}
