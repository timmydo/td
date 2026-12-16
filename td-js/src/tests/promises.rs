//! Promise jobs (§27.2), also under collection at every safepoint.
use super::run::{display, engine, Opts, TestHost};
use crate::{Outcome, Termination};

#[track_caller]
fn check(src: &str, out: &str, result: &str, expected: Outcome) {
    for stress in [false, true] {
        let (_, mut e) = engine(Opts {
            stress,
            verify: true,
            ..Opts::default()
        });
        let mut host = TestHost::default();
        let fuel = if stress { 1 } else { u64::MAX };
        let mut status = e.run_script(&mut host, src.as_bytes(), fuel).unwrap();
        for _ in 0..300 {
            if status != Outcome::Suspended {
                break;
            }
            status = e.resume(&mut host, fuel).unwrap();
        }
        assert_eq!(
            (
                host.out.as_str(),
                display(&e, e.result().unwrap()).as_str(),
                status
            ),
            (out, result, expected),
            "{src}"
        );
    }
}

/// §27.2.1.3, §27.2.2: the then getter runs now, the call later.
#[test]
fn settlement_and_reactions_are_fifo() {
    check(
        r#"
        let d=Promise.withResolvers();
        d.promise.then(v=>print('a',v)).then(()=>print('end'));
        d.promise.then(v=>print('b',v));
        d.resolve({get then(){
            print('get'); d.reject('late');
            return function(yes,no){ print('adopt'); yes(7); no(8); throw 42 }
        }});
        d.reject(9);
        Promise.resolve().then(()=>print('first'));
        print('sync');
        throw 'script';
    "#,
        "get\nsync\nadopt\nfirst\na 7\nb 7\nend\n",
        "script",
        Outcome::Threw,
    );
}

/// §27.2.5: species construction, chains, finally and cycle rejection.
#[test]
fn promise_chaining() {
    check(
        r#"
        class P extends Promise { static get [Symbol.species](){return Promise} }
        let p=P.resolve(1), q=p.then(()=>q);
        print(P.resolve(p)===p, q instanceof P, q instanceof Promise);
        q.catch(e=>print(e instanceof TypeError));
        new Promise(()=>{throw 3}).then().catch(x=>{throw x+2})
            .finally(()=>Promise.resolve().then(()=>print('cleanup'))).catch(print);
        Promise.resolve({get then(){throw 'getter'}}).catch(print);
        Promise.resolve(2).finally(()=>{throw 'override'}).catch(print);
        19;
    "#,
        "true false true\ngetter\ntrue\noverride\ncleanup\n5\n",
        "19",
        Outcome::Normal,
    );
}

/// §27.2.4, §20.5.7: ordered records, aggregate errors and iterator close.
#[test]
fn groups_and_aggregate_error() {
    check(
        r#"
        let e=AggregateError('ab','msg',{cause:1});
        print(e instanceof Error, e.name, e.message, e.cause, e.errors);
        Promise.all([1, Promise.resolve(2)]).then(print);
        Promise.any([Promise.reject(3),Promise.reject(4)]).catch(e=>print(e instanceof AggregateError,e.errors));
        Promise.allSettled([1,Promise.reject(2)]).then(([a,b])=>print(a.status,a.value,b.status,b.reason));
        Promise.race([5,6]).then(print);
        class C extends Promise {static resolve(){throw 42}}
        C.all({[Symbol.iterator](){return this},next(){return {value:0}},return(){ print('close'); throw 1 }}).catch(print);
        7;
    "#,
        "true AggregateError msg 1 a,b\nclose\n42\n1,2\ntrue 3,4\nfulfilled 1 rejected 2\n5\n",
        "7",
        Outcome::Normal,
    );
}

/// §27.2.4.2: a synchronous thenable must not finish the group early.
#[test]
fn duplicate_element_callbacks() {
    check(
        r#"
        let again;
        function C(executor){executor(a=>{print(a.length,a[0].value,a[1].value);a.length=0},print)}
        C.resolve=x=>({then(y,n){again=y;y(x);n(9);y(8)}});
        Promise.allSettled.call(C,[1,2]);again(3);
        10;
    "#,
        "2 1 2\n",
        "10",
        Outcome::Normal,
    );
}

/// §27.2.2 and the host contract: jobs continue in slices and stop on cancel.
#[test]
fn job_suspension_and_cancellation() {
    let (_, mut e) = engine(Opts::default());
    let mut h = TestHost::default();
    let src = b"function f(){print('job');Promise.resolve().then(f)} f()";
    assert_eq!(e.run_script(&mut h, src, 500), Ok(Outcome::Suspended));
    let lines = h.out.lines().count();
    assert!(lines > 1);
    assert_eq!(e.resume(&mut h, 500), Ok(Outcome::Suspended));
    assert!(h.out.lines().count() > lines);
    h.cancel = true;
    assert_eq!(e.resume(&mut h, u64::MAX), Err(Termination::Cancelled));
    h.cancel = false;
    h.out.clear();
    assert_eq!(
        e.run_script(&mut h, b"print('done')", 1000),
        Ok(Outcome::Normal)
    );
    assert_eq!(h.out, "done\n");
}

/// §27.2.1.3.2: self-resolution rejects without throwing into the task.
#[test]
fn self_resolution_leaves_no_exception() {
    let (_, mut e) = engine(Opts::default());
    let mut h = TestHost::default();
    assert_eq!(
        e.run_script(
            &mut h,
            b"let q=Promise.resolve().then(()=>q);q.catch(e=>print(e instanceof TypeError));",
            10000
        ),
        Ok(Outcome::Normal)
    );
    assert_eq!(h.out, "true\n");
    assert_eq!(e.heap().thrown, crate::Value::UNDEFINED);
}

/// A deadline drops the remaining jobs. Exhausting the script budget is fatal.
#[test]
fn job_termination() {
    let (_, mut e) = engine(Opts {
        budget: 2 << 20,
        ..Opts::default()
    });
    let mut h = TestHost {
        deadline: Some(2),
        ..TestHost::default()
    };
    let src = b"function f(){Promise.resolve().then(f)} f()";
    assert_eq!(
        e.run_script(&mut h, src, u64::MAX),
        Err(Termination::Deadline)
    );
    assert!(!e.suspended());
    h.deadline = None;
    assert_eq!(
        e.run_script(&mut h, b"print('next')", 1000),
        Ok(Outcome::Normal)
    );
    let src = b"Promise.resolve().then(()=>{print('job');'a'.repeat(8388608)})";
    assert_eq!(
        e.run_script(&mut h, src, u64::MAX),
        Err(Termination::OutOfMemory)
    );
    assert_eq!(h.out, "next\njob\n");
    assert_eq!(
        e.run_script(&mut h, b"print('later')", 1000),
        Err(Termination::OutOfMemory)
    );
    assert!(!e.suspended());
}

#[test]
/// ECMA-262 sec-promise.try and the await-dictionary proposal,
/// sec-promise.allkeyed and sec-promise.allsettledkeyed.
fn keyed_combinations_and_try() {
    super::run::cases(&[
        ("let k=Symbol();let d=Promise.withResolvers();let src={a:d.promise,get b(){delete this.c;return 2},c:3,[k]:4};Promise.allKeyed(src).then(o=>print(Object.getPrototypeOf(o)===null,Object.keys(o),o.a,o.b,o[k])); d.resolve(1)",
         "true a,b 1 2 4\n"),
        ("let again;function C(exec){exec(o=>print(o.a.value,o.b.reason),print)} C.resolve=x=>({then(y,n){again=y;if(x===1)y(x);n(2);y(8)}});Promise.allSettledKeyed.call(C,{a:1,b:2});again(9)",
         "1 2\n"),
        ("class P extends Promise{} let p=P.resolve(42);print(P.try(()=>p)===p,Promise.try(()=>p)===p)",
         "true false\n"),
        ("Promise.try(function(...args){print(args);throw 42},1,2,3,4,5).catch(print);Promise.try(()=>7).then(print);print('sync')",
         "1,2,3,4,5\nsync\n42\n7\n"),
    ]);
}
