//! Async generator calls, requests and delegation (§15.6, §27.6).
use super::run::{cases, engine, Opts, TestHost};
use crate::{Outcome, Termination};

#[test]
fn request_order() {
    cases(&[
        ("async function* g(a=print(1)){print(3);yield 5;return 6}let it=g();print(2);it.next().then(x=>print(x.value,x.done));it.next().then(x=>print(x.value,x.done));print(4)", "1\n2\n3\n4\n5 false\n6 true\n"),
        ("async function* g(x){try{let y=yield await x;yield x+y}catch(e){yield e}finally{yield 7}}let i=g(2);for(let p of [i.next(),i.next(3),i.throw(6),i.return(8),i.next(),i.next()])p.then(r=>print(r.value,r.done))", "2 false\n5 false\n6 false\n7 false\n8 true\nundefined true\n"),
        ("let i=(async function*(){i.next(42).then(r=>print(r.value));let a=yield 1;print('resumed');yield a})();i.next().then(r=>print(r.value));print('sync')", "sync\nresumed\n1\n42\n"),
        ("async function* g(){throw 7}let it=g();it.next().catch(print);it.next().then(x=>print(x.done));it.throw(8).catch(print);print('now')", "now\n7\ntrue\n8\n"),
        ("let i=(async function*(){throw 9})();i.return(Promise.resolve(1)).then(r=>print(r.value,r.done));i.next().then(r=>print(r.done));i.return(Promise.reject(2)).catch(print);i.throw(3).catch(print)", "1 true\ntrue\n2\n3\n"),
    ]);
}

#[test]
fn completed_requests() {
    cases(&[
        ("let i=(async function*(){})();let once=true,p=Promise.resolve(4);Object.defineProperty(p,'constructor',{get(){print('get');return Promise}});Object.defineProperty(Object.prototype,'then',{get(){if(once){once=false;i.return(p).then(r=>print(r.value));i.next().then(r=>print(r.done));print('after')}}});i.next()", "get\nafter\n4\ntrue\n"),
        ("let i=(async function*(){yield 1;yield 2})();let once=true;Object.defineProperty(Object.prototype,'then',{get(){if(once){once=false;i.next().then(x=>print(x.value))}}});i.next().then(x=>print(x.value))", "1\n2\n"),
        ("let i=(async function*(){})();let n=0;Object.defineProperty(Object.prototype,'then',{get(){if(++n===1){i.next();print(n)}}});i.next()", "2\n"),
        ("let i=(async function*(){})();let p=Promise.resolve(1);Object.defineProperty(p,'constructor',{get(){i.next().then(x=>print(x.done));throw {x:7}}});i.return(p).catch(e=>print(e.x));i.return(8).then(x=>print(x.value))", "true\n7\n8\n"),
        ("let i=(async function*(){await 1})();i.next();let a=[];for(let k=0;k<24;k++)a.push(i.next({k}));Promise.all(a).then(xs=>print(xs.length,xs.every(x=>x.done)))", "24 true\n"),
    ]);
}

#[test]
fn await_and_abrupt_completion() {
    cases(&[
        ("async function* g(a=(()=>{throw 7})()){} try{g()}catch(e){print(e)}", "7\n"),
        ("async function* g(){try{yield Promise.reject(1)}catch(e){yield e}try{return Promise.reject(2)}catch(e){return e}}let i=g();i.next().then(r=>print(r.value));i.next().then(r=>print(r.value))", "1\n2\n"),
        ("let i=(async function*(){try{yield 1}catch(e){yield e}finally{print('closed')}})();i.next();i.return(Promise.reject('caught')).then(r=>print(r.value,r.done)).then(()=>i.next())", "caught false\nclosed\n"),
        ("async function* g(){try{yield 1;yield 2}finally{await 0;print('closed')}} (async()=>{for await (const v of g()){print(v);break} print('end')})()", "1\nclosed\nend\n"),
        ("class A{f(){return 4}}class B extends A{#x=5;async *m(z){await 1;yield super.f()+this.#x+arguments[0];return eval('z')}}let i=new B().m(6);i.next().then(r=>print(r.value));i.next().then(r=>print(r.value))", "15\n6\n"),
    ]);
}

#[test]
fn delegation() {
    cases(&[
        ("let it={[Symbol.asyncIterator](){return this},next(){return {}},throw(){return {done:true,value:class {}}}};let p=Promise.resolve();Object.defineProperty(p,'constructor',{get(){throw 1}});let i=(async function*(){let o=Object.freeze({x:1});class C extends (yield* it){[(o.x=2,'m')](){}}})();i.next();i.return(p).then(()=>print('bad'),e=>print(e.name))", "TypeError\n"),
        ("async function* g(){yield* [Promise.resolve(1),2];yield* (async function*(){yield 3})()} (async()=>{for await(let x of g())print(x)})()", "1\n2\n3\n"),
        ("let x={[Symbol.asyncIterator](){return this},next(){return {value:1}},async throw(v){print(v);return {done:true,value:2}}};let i=(async function*(){return 3+(yield* x)})();i.next();i.throw(42).then(r=>print(r.value,r.done))", "42\n5 true\n"),
        ("let x={[Symbol.asyncIterator](){return this},next(){return {value:1}},async return(){await 0;print('close');return {}}};let i=(async function*(){yield* x})();i.next();i.throw(42).catch(e=>print(e.name))", "close\nTypeError\n"),
        ("let x={[Symbol.asyncIterator](){return this},next(){return {}},return(v){return {done:true,value:v+1}}};let i=(async function*(){yield* x;print('bad')})();i.next();i.return(Promise.resolve(7)).then(r=>print(r.value,r.done))", "8 true\n"),
    ]);
}

#[test]
fn intrinsic_objects() {
    cases(&[
        ("async function* g(){} let C=g.constructor;let i=g(); print(C.name,C.length,Object.getPrototypeOf(C)===Function,g instanceof C,i instanceof g,i[Symbol.asyncIterator]()===i,Object.prototype.toString.call(i));try{new g}catch(e){print(e.name)}", "AsyncGeneratorFunction 1 true true true true [object AsyncGenerator]\nTypeError\n"),
        ("let C=(async function*(){}).constructor;let f=new C('x','yield await x');print(f.toString()); f(42).next().then(r=>print(r.value))", "async function* anonymous(x\n) {\nyield await x\n}\n42\n"),
        ("let a=(async function*(){})();for(let f of [a.next,a.throw,a.return])f.call({}).catch(e=>print(e.name));print(1)", "1\nTypeError\nTypeError\nTypeError\n"),
    ]);
}

#[test]
fn requests_across_scripts() {
    let (_, mut e) = engine(Opts {
        stress: true,
        verify: true,
        ..Opts::default()
    });
    let mut host = TestHost::default();
    let start = b"let resolve,p=new Promise(r=>resolve=r);let i=(async function*(){await p; let x=yield 1;return x.y})(); i.next().then(x=>print(x.value)); i.next({y:2}).then(x=>print(x.value))";
    for script in [
        start.as_slice(),
        b"i.next().then(x=>print(x.done));resolve()",
    ] {
        assert_eq!(
            e.run_script(&mut host, script, u64::MAX),
            Ok(Outcome::Normal)
        );
    }
    assert_eq!(host.out, "1\n2\ntrue\n");
}

fn after_cancel(src: &str, after: &str, want: &str, stress: bool) {
    let (_, mut e) = engine(Opts {
        stress,
        verify: stress,
        ..Opts::default()
    });
    let mut host = TestHost {
        cancel_after_lines: Some(1),
        ..TestHost::default()
    };
    assert_eq!(
        e.run_script(&mut host, src.as_bytes(), u64::MAX),
        Err(Termination::Cancelled),
        "{src}"
    );
    let mut host = TestHost::default();
    assert_eq!(
        e.run_script(&mut host, after.as_bytes(), u64::MAX),
        Ok(Outcome::Normal),
        "{src}"
    );
    assert_eq!(host.out, want, "{src}");
}

#[test]
fn cancelled_requests() {
    for body in [
        "i.next();stop()",
        "i.return(1);stop()",
        "i.return({get then(){stop()}})",
        "i.return(1);i.return({get then(){stop()}})",
        "i.return({then(r){r(1)}});stop()",
        "run([1]);stop()",
        "run([Array.fromAsync([1])]);stop()",
        "run([Array.fromAsync({0:1,length:1},stop)])",
        "run([Array.fromAsync({[Symbol.asyncIterator](){return this},next(){return {value:1}},return(){Promise.resolve().then(stop);return {}}},()=>{throw 42})])",
        "run([Promise.resolve().then(()=>1)]);stop()",
        "run([Promise.resolve().then(stop)])",
        "let q=Promise.resolve().then(()=>1).then(stop);run([(async()=>q)()])",
        "let q=Promise.resolve().then(()=>1).then(()=>2).then(stop);run([Promise.resolve().then(()=>q)])",
        "let q=Promise.resolve().then(()=>1).then(()=>2).then(stop);run([Promise.resolve(1).finally(()=>q)])",
        "let q=new Promise(()=>{});Object.defineProperty(q,'constructor',{get:stop});run([(async()=>q)()])",
        "run((async function*(){yield 1})());stop()",
        "run((async function*(){await 1;stop()})())",
        "run([(async()=>{await 1;return 1})()]);stop()",
        "run([(async()=>{await 1;stop()})()])",
        "let p=Promise.resolve();for(let j=0;j<2000;j++)p=p.then();run([p]);stop()",
    ] {
        let src = format!(
            "function stop(){{print(1);while(true){{}}}}
             let i=(async function*(){{await 1;yield 2}})();
             function run(x){{i=(async function*(){{yield* x}})();i.next()}}
             {body}"
        );
        after_cancel(
            &src,
            "i.return(3).then(r=>print(r.value,r.done))",
            "3 true\n",
            false,
        );
    }
}

#[test]
fn cancellation_preserves_external_producers() {
    for body in [
        "let p=new Promise(r=>resolve=r);run(p);Promise.resolve().then(()=>1);stop()",
        "run({then(r){resolve=r;stop()}})",
        "let p=new Promise(r=>resolve=r);run(p);Promise.resolve().then(resolve);stop()",
        "let p=new Promise(r=>resolve=r);run(Promise.race([Promise.resolve(1),p]));stop()",
        "let p=new Promise(r=>resolve=r);run(p);let q=Promise.resolve();q.constructor={[Symbol.species]:function(f){f(resolve,print)}};q.then();stop()",
    ] {
        let src = format!(
            "function stop(){{print(1);while(true){{}}}}
             let resolve,i;
             function run(x){{i=(async function*(){{yield await x}})();i.next().then(r=>print(r.value))}}
             {body}"
        );
        after_cancel(&src, "i.next().then(r=>print(r.done));resolve(4)", "4\ntrue\n", true);
    }
}

#[test]
fn cancelled_generator() {
    after_cancel(
        "let i=(async function*(){await 1;print(1);while(true){}})();i.next()",
        "i.next().then(r=>print(r.done))",
        "true\n",
        false,
    );
}
