//! GeneratorDeclarationInstantiation, YieldExpression and GeneratorResume
//! (§15.5, §27.3, §27.5), in slices with collection at every safepoint.
use super::classes::cases;

#[test]
fn instantiation_and_resume() {
    cases(&[
        ("function* g(x=print('param')){print('body'); let y=yield 1; return y}let i=g();print('start');print(JSON.stringify(i.next(9)),JSON.stringify(i.next(42)),i.next().done)", "param\nstart\nbody\n{\"value\":1,\"done\":false} {\"value\":42,\"done\":true} true\n"),
        ("let f=function* inner(x){yield ()=>++x; yield arguments[0]; yield eval('x+1'); yield inner.name};let i=f(1);print(i.next().value(),i.next().value,i.next().value,i.next().value)", "2 2 3 inner\n"),
        ("function* g(){yield\n2;yield yield 3}let i=g();print(i.next().value,i.next().value,i.next(4).value,i.next().done)", "undefined 3 4 true\n"),
        ("let o={__proto__:{v:5},*g(){yield super.v+this.x},x:2};class A{*#m(){yield this.y}*g(){yield* this.#m()}y=3}print(...o.g(),...new A().g())","7 3\n"),
        ("function* g(){try{i.next()}catch(e){yield e.name}}let i=g();print(...i);for(let f of [()=>new g,()=>i.next.call({}),()=>i.throw(4)])try{f()}catch(e){print(e.name||e)}","TypeError\nTypeError\nTypeError\n4\n"),
        ("function* g(){throw 8}let i=g();try{i.next()}catch(e){print(e,i.next().done)}let j=g();print(j.return(3).value,j.next().done);try{g().throw(7)}catch(e){print(e)}","8 true\n3 true\n7\n"),
        ("function* g({a}){yield a}try{g()}catch(e){print(e.name)};{function* local(){}}print(typeof local)", "TypeError\nundefined\n"),
    ]);
}

#[test]
fn abrupt_resumption() {
    cases(&[
        ("function* g(){try{yield 1}catch(e){yield e}finally{yield 3}}let i=g();print(i.next().value,i.throw(2).value,i.return(4).value,i.next().value,i.next().done)", "1 2 3 4 true\n"),
        ("function* g(){try{yield 1}finally{yield 2}}let i=g();print(i.next().value,i.throw(9).value);try{i.next()}catch(e){print(e,i.next().done)}", "1 2\n9 true\n"),
        ("function* a(){try{yield 1}finally{print('closed')}}function* b(){for(let x of a())yield x}let i=b();print(i.next().value);print(i.return(4).value)", "1\nclosed\n4\n"),
        ("function* a(){try{yield undefined}finally{print('closed')}}function* b(){let [x=yield 1]=a()}let i=b();print(i.next().value);print(i.return(4).value)", "1\nclosed\n4\n"),
        ("function* g(){try{class C{[yield 3](){return C}}}finally{sloppy=1;print(sloppy)}}let i=g();print(i.next().value);print(i.return(4).value)", "3\n1\n4\n"),
    ]);
}

#[test]
fn delegate_completion() {
    cases(&[
        ("let r={get value(){throw 1}},o={[Symbol.iterator](){return this},next(x){print(arguments.length,x);return r},throw(x){return {value:x,done:true}}};function* g(){return (yield* o)+1}let i=g();print(i.next()===r,i.next(7)===r,i.throw(3).value)", "1 undefined\n1 7\ntrue true 4\n"),
        ("function* g(){try{yield*{[Symbol.iterator](){return this},next(){return {}},return(){print('closed');return {}}}}catch(e){yield e.name}}let i=g();i.next();print(i.throw(42).value)", "closed\nTypeError\n"),
        ("function* g(){try{yield* [1,2]}finally{print('outer')}}let i=g();i.next();print(i.return(8).value)", "outer\n8\n"),
        ("function* g(){yield*{[Symbol.iterator](){return this},next(){return {}},return(x){return {done:true,value:x+1}}};throw 1}let i=g();i.next();print(i.return(5).value)","6\n"),
    ]);
}

#[test]
fn intrinsics() {
    cases(&[
        ("function* g(){}let p=Object.getPrototypeOf(g),G=p.constructor;print(g.name,G.name,G.length,Object.getPrototypeOf(G)===Function,g instanceof G,g() instanceof g,Object.getPrototypeOf(g.prototype)===p.prototype,g().constructor===p)", "g GeneratorFunction 1 true true true true true\n"),
        ("let G=(function*(){}).constructor;let f=new G('x','yield x');print(...f(7));print(f.toString());try{G('yield','')}catch(e){print(e.name)}", "7\nfunction* anonymous(x\n) {\nyield x\n}\nSyntaxError\n"),
        ("function* g(){}g.prototype=null;print(Object.prototype.toString.call(g()),Object.prototype.toString.call(g))","[object Generator] [object GeneratorFunction]\n"),
    ]);
}

#[test]
fn yield_grammar() {
    for src in [
        "function* g(yield){}",
        "function* g(){let\nyield 1;}",
        "{function* g(){} function g(){}}",
        "function* g(a=yield 1){}",
        "function* g(){ (a=yield 1)=>a }",
        "function* g(){1+yield 1}",
        "function* g(){ yield*; }",
        "(function* yield(){})",
        "function* g(){var y\\u0069eld;}",
    ] {
        super::err(src);
    }
    super::ok(
        "function* yield(){ (function yield(yield){return yield});let o={yield:1};yield o.yield }",
    );
}

#[test]
fn cancelled_resume_completes_generator() {
    use super::run::{engine, Opts, TestHost};
    use crate::{Outcome, Termination};
    let (_, mut e) = engine(Opts::default());
    let mut h = TestHost {
        cancel_after_lines: Some(1),
        ..TestHost::default()
    };
    let src = b"function* g(){print(1);while(true){}}let i=g();i.next()";
    assert_eq!(
        e.run_script(&mut h, src, u64::MAX),
        Err(Termination::Cancelled)
    );
    let mut h = TestHost::default();
    assert_eq!(
        e.run_script(&mut h, b"print(i.next().done)", u64::MAX),
        Ok(Outcome::Normal)
    );
    assert_eq!(h.out, "true\n");
}
