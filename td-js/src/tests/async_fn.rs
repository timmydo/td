//! AsyncFunctionStart and Await (§27.7). Each case also runs with
//! one fuel unit per slice and heap verification at every collection.
use super::run::{cases, engine, Opts, TestHost};
use crate::Outcome;

#[test]
fn order_and_adoption() {
    cases(&[
        ("async function f(){print(1);print(await 3);return await Promise.resolve(5)} f().then(print);print(2);Promise.resolve().then(()=>print(4))", "1\n2\n3\n4\n5\n"),
        ("let p=Promise.resolve(42);async function f(){return p}let q=f(); print(p===q, q instanceof Promise); q.then(print)", "false true\n42\n"),
        ("let a={get then(){print('get');return r=>{print('call');r(2);r(4)}}}; (async()=>{print(await a);return a})().then(print);print('sync')", "get\nsync\ncall\n2\nget\ncall\n2\n"),
        ("let p=Promise.resolve(1);p.then=null;Promise=null;(async()=>await p)().then(print)", "1\n"),
        ("let p=(async()=>{await 0; return p})(); p.catch(e=>print(e.name))", "TypeError\n"),
    ]);
}

#[test]
fn rejected_completion() {
    cases(&[
        ("async function f(a=(()=>{throw 3})()){ print('body') } f().catch(print); print(1)", "1\n3\n"),
        ("async function f(){throw 7} function g(){return f()} g().catch(print);print('sync')", "sync\n7\n"),
        ("async function f(){try{return await Promise.reject(4)}catch(e){return e+1}finally{print(await 9)}} f().then(print)", "9\n5\n"),
        ("async function f(){try{throw {x:6}}finally{await 1}} f().catch(e=>print(e.x))", "6\n"),
        ("(async()=>{try{return 1} finally {throw await 2}})().catch(print)", "2\n"),
        ("let p=Promise.resolve(); Object.defineProperty(p,'constructor',{get(){throw 42}}); (async()=>{try{await p}catch(e){print(e)}})();print('end')", "42\nend\n"),
        ("let cb=async()=>{throw 1}; [1].map(cb)[0].catch(print); (async()=>await cb())().catch(print)", "1\n1\n"),
    ]);
}

#[test]
fn captured_context() {
    cases(&[
        ("function f(a){return async x=>{await 0; return this.b+arguments[0]+x}}f.call({b:3},2)(1).then(print)", "6\n"),
        ("class A{f(x){return x+1}} class B extends A{#x=40;async f(){let v=await 1;return super.f(this.#x+v)}}new B().f().then(print)", "42\n"),
        ("let obj={async ['add'](x){await 0; return eval('x+this.y')},y:1}; print(obj.add.name,obj.add.length);obj.add(2).then(print)", "add 1\n3\n"),
        ("async function f(x){arguments[0]++;await 0;x++;return arguments[0]}f(1).then(print)", "3\n"),
        ("(async function named(){let a=[];for(let i of [1,2,3]){await i;a.push(()=>i)}return a.map(f=>f())})().then(print)", "1,2,3\n"),
        ("let s='';function* g(){try{yield 1;yield 2}finally{s+='c'}}(async()=>{for(let i of g()){s+=await i;break}return s})().then(print)", "1c\n"),
        ("{async function f(){}}print(typeof f)", "undefined\n"),
    ]);
}

#[test]
fn async_function_intrinsics() {
    cases(&[
        ("async function f(a,b=1){}let C=f.constructor;print(typeof AsyncFunction, C.name,C.length, C.prototype===Object.getPrototypeOf(f),Object.getPrototypeOf(C)===Function);print(f.name,f.length,'prototype' in f,Object.prototype.toString.call(f));try{new f}catch(e){print(e.name)}", "undefined AsyncFunction 1 true true\nf 1 false [object AsyncFunction]\nTypeError\n"),
        ("const C=(async()=>{}).constructor; let f=new C('x','return await x+1');print(f.name,f.length,f instanceof C);f(41).then(print); print(f.toString())", "anonymous 1 true\nasync function anonymous(x\n) {\nreturn await x+1\n}\n42\n"),
        ("let f=async function inner(x){await 0;return x?inner(x-1):3};f(2).then(print);print(f.name,f.toString())","inner async function inner(x){await 0;return x?inner(x-1):3}\n3\n"),
        ("let f=async x=>await x;print(f.name,f.toString());try{new f()}catch(e){print(e.name)}", "f async x=>await x\nTypeError\n"),
    ]);
}

#[test]
fn pending_across_scripts() {
    let (_, mut e) = engine(Opts {
        stress: true,
        verify: true,
        ..Opts::default()
    });
    let mut host = TestHost::default();
    for (src,want) in [
        ("let resolve; let p=new Promise(r=>resolve=r); (async function(x){return (await p)+x.v})({v:2}).then(print); print('one')", "one\n"),
        ("resolve(40);print('two')", "one\ntwo\n42\n"),
    ] {
        let mut result=e.run_script(&mut host,src.as_bytes(),1).unwrap();
        while result==Outcome::Suspended { result=e.resume(&mut host,1).unwrap() }
        assert_eq!(result,Outcome::Normal);
        assert_eq!(host.out,want);
    }
    host.deny_eval = true;
    let src = b"try{(async()=>{}).constructor('return 1')}catch(e){print(e.name)}";
    assert_eq!(
        e.run_script(&mut host, src, 1_000_000).unwrap(),
        Outcome::Normal
    );
    assert!(host.out.ends_with("EvalError\n"));
}
