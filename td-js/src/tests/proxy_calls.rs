//! Proxy [[Call]] and [[Construct]] (§10.5.12–13) and the fixed
//! capabilities established by ProxyCreate (§10.5.15).
use super::run::{cases, run};
use crate::Outcome;

#[test]
fn apply_and_forwarding() {
    cases(&[
        (
            r#"
            function f(x,y){'use strict';return this+x+y}
            let saved;
            let h={apply(t,s,a){
                print(this===h,t===f,s,Array.isArray(a),a!==saved);
                saved=a;
                a[0]+=1;
                return Reflect.apply(t,s,a)
            }};
            let p=new Proxy(f,h);
            let args=[3,4];
            print(Reflect.apply(p,2,args),args[0]);
            print(p.bind(5,6)(7));
        "#,
            "true true 2 true true\n10 3\ntrue true 5 true true\n19\n",
        ),
        (
            r#"
            let p=new Proxy(function(){'use strict';return this},{apply:null});
            print(p.call(3),p.apply('a',[]),p()===undefined);
            let f=new Proxy(class {},{apply(t,s,a){return a.length}});
            print(f(),f(1,2),[3,4].map(f));
        "#,
            "3 a true\n0 2 3,3\n",
        ),
        (
            r#"
            let h={get apply(){r.revoke(); return (t,s,a)=>t(...a)}};
            let r=Proxy.revocable(x=>x.v,h);
            print(r.proxy({v:8}));
            let q=Proxy.revocable(x=>x.v,{get apply(){q.revoke()}});
            print(q.proxy({v:9}));
        "#,
            "8\n9\n",
        ),
    ]);
}

#[test]
fn construct_and_new_target() {
    cases(&[
        (r#"
            function F(){throw 1}
            let h={construct(t,a,n){
                print(this===h,t===F,Array.isArray(a),a,n===p,n===D);
                return {x:a[0]}
            }};
            let p=new Proxy(F,h);
            class D extends p {}
            print(new p(4,5).x,new D(6).x,Reflect.construct(p,[7],D).x);
        "#,"true true true 4,5 true false\ntrue true true 6 false true\ntrue true true 7 false true\n4 6 7\n"),
        (r#"
            function F(x){this.n=new.target;this.x=x}
            let p=new Proxy(F,{});
            let x=new p(1),y=new (p.bind(null,2))();
            print(x.n===p,x instanceof F,y.n===p,y.x);
            let z=new (new Proxy(F.bind(null,3),{}))();
            print(z.n!==F,z.x);
        "#,"true true true 2\ntrue 3\n"),
        (r#"
            let obj=new (new Proxy(new Proxy(function(){this.n=new.target},{}),{}))();
            print(typeof obj.n,Object.getPrototypeOf(obj)===obj.n.prototype);
            let a=[1,2];
            let p=new Proxy(Array,{construct(t,args,n){
                print(n===p,args.length,args[0]);return new t(...args)
            }});
            a.constructor={[Symbol.species]:p};
            print(a.map(x=>x*3));
        "#,"function true\ntrue 1 2\n3,6\n"),
        (r#"
            let r=Proxy.revocable(function(){},{get construct(){
                r.revoke();return (t,a,n)=>({ok:n===r.proxy})
            }});
            print(new r.proxy().ok);
        "#,"true\n"),
    ]);
}

#[test]
fn callability_and_revocation() {
    cases(&[
        (r#"
            let h={get apply(){throw 1},get construct(){throw 2}};
            let p=new Proxy({},h),a=new Proxy(()=>3,h);
            let r=Proxy.revocable(function(){},h);
            r.revoke(); r.revoke();
            print(typeof p,typeof a,typeof r.proxy);
            print(Function.prototype.toString.call(r.proxy));
            for (let fn of [()=>p(),()=>new a(),()=>r.proxy(),()=>new r.proxy(),
                ()=>Function.prototype.toString.call(p)]) {
                try{fn()}catch(e){print(e.name)}
            }
        "#,"object function function\nfunction () { [native code] }\nTypeError\nTypeError\nTypeError\nTypeError\nTypeError\n"),
        (r#"
            let p=new Proxy(function(){},{construct(){return 3},apply:0});
            for(let f of [()=>new p(),()=>p()])try{f()}catch(e){print(e.name)}
            let q=new Proxy(function(){},{get apply(){throw 4}});
            try{q()}catch(e){print(e)}
        "#,"TypeError\nTypeError\n4\n"),
    ]);
}

#[test]
fn bounded_call_chains() {
    let r = run("let p=()=>3,h={};for(let i=0;i<1000;i++)p=new Proxy(p,h);p()");
    assert_eq!((r.outcome, r.result.as_str()), (Outcome::Normal, "3"));
    let r = run("let h={},p=new Proxy(()=>3,h);h.apply=p;try{p()}catch(e){e.name}");
    assert_eq!(
        (r.outcome, r.result.as_str()),
        (Outcome::Normal, "RangeError")
    );
}
