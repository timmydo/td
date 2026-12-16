//! Reflect (§28.1). Each case also runs with verified stress collection
//! and single-unit fuel slices.
use super::run::cases;

#[test]
fn calls_and_construction() {
    cases(&[
        ("print(Object.prototype.toString.call(Reflect),Object.keys(Reflect).length,Reflect.apply.length,Reflect.construct.length)", "[object Reflect] 0 3 2\n"),
        ("let log='';let a={get length(){log+='l';return 2},get 0(){log+='a';return 4},get 1(){log+='b';return 5}};function f(x,y){return this.t+x+y}print(Reflect.apply(f,{t:1},a),log)", "10 lab\n"),
        ("function f(){'use strict';return this} print(Reflect.apply(f,undefined,[]),Reflect.apply(f,3,[]))", "undefined 3\n"),
        ("class A { constructor(x){this.x=x; this.t=new.target} } class B extends A {y=1} function F(){} let b=Reflect.construct(B,[7],F); print(b.x,b.y,b.t===F,b instanceof F,b instanceof B)", "7 1 true true false\n"),
        ("function A(v){this.x=v;this.t=new.target}let B=A.bind(null,4);function C(){}let a=Reflect.construct(B,[]);let c=Reflect.construct(B,[],C);print(a.t===A,a.x,c.t===C,c.x,c instanceof C)", "true 4 true 4 true\n"),
        ("function T(){this.t=new.target;this.n=arguments.length}let a=Reflect.construct(T,[1,2,3,4],class Fresh{});print(a.t.name,a.n,a instanceof a.t)", "Fresh 4 true\n"),
        ("function N(){} let a=Reflect.construct(Array,[1,2],N);print(Array.isArray(a),a.length,a[1],Object.getPrototypeOf(a)===N.prototype)", "true 2 2 true\n"),
        ("function N(){} let a=Reflect.construct(Object,[{k:1}],N);print(a.k,a instanceof N)", "undefined true\n"),
        ("function C(){}let list={get length(){C.prototype={p:3};return 2}, get 0(){return {}}, get 1(){return {x:4}}};function T(a,b){this.x=b.x;this.n=new.target}let t=Reflect.construct(T,list,C);print(t.p,t.x,t.n===C)", "3 4 true\n"),
        ("let a={length:1,0:7,get [Symbol.iterator](){throw 1}}; print(Reflect.apply.call(null,Math.max,null,a),Reflect.apply(Reflect.construct,null,[Array,[1,2]]))", "7 1,2\n"),
        ("function f(n){return n?1+Reflect.apply(f,null,[n-1]):0}print(f(90))", "90\n"),
        ("function T(n){this.n=n?1+Reflect.construct(T,[n-1]).n:0}print(Reflect.construct(T,[90]).n)", "90\n"),
    ]);
}

#[test]
fn receivers_and_keys() {
    cases(&[
        ("let p={get x(){return this.n},set x(v){this.n=v}}; let o=Object.create(p),r={n:3};print(Reflect.get(o,'x',r),Reflect.set(o,'x',4,r),r.n,o.n,Reflect.has(o,'x'))","3 true 4 undefined true\n"),
        ("let p={get x(){'use strict';return this}}; print(Reflect.get(p,'x')===p,Reflect.get(p,'x',undefined),Reflect.get(p,'x',null))","true undefined null\n"),
        ("let p={x:1}, r={set x(v){throw 1}}; print(Reflect.set(p,'x',2,r),Reflect.set(p,'x',2,undefined),p.x)", "false false 1\n"),
        ("let p={x:'a'},r={};print(Reflect.set(p,'x',3,r),p.x,r.x,Object.keys(r))","true a 3 x\n"),
        ("let k={[Symbol.toPrimitive](){return Symbol('fresh')}};let o={};Reflect.defineProperty(o,k,{get value(){return {x:42}}});let s=Reflect.ownKeys(o)[0];print(s.description,Reflect.get(o,s).x)", "fresh 42\n"),
        ("let a=[]; print(Reflect.set({},3,9,a),a.length,a[3],Reflect.set({},'length',1,a),a.length)","true 4 9 true 1\n"),
        ("let s=Symbol(),o={z:1,4:1,[s]:2,1:2};Reflect.defineProperty(o,'x',{value:3});let k=Reflect.ownKeys(o);print(k.length,typeof k[0],k.slice(0,4),k[4]===s,Reflect.get(o,s),Reflect.deleteProperty(o,s),Reflect.has(o,s))","5 string 1,4,z,x true 2 true false\n"),
        ("let o={};print(Reflect.defineProperty(o,'x',{value:1}),Reflect.defineProperty(o,'x',{value:2}),Reflect.deleteProperty(o,'x'),Reflect.deleteProperty(o,'missing'));let d=Reflect.getOwnPropertyDescriptor(o,'x');print(d.value,d.configurable,d.enumerable,d.writable)", "true false false true\n1 false false false\n"),
        ("let p={},o={};print(Reflect.setPrototypeOf(o,p),Reflect.getPrototypeOf(o)===p,Reflect.setPrototypeOf(p,o)); print(Reflect.isExtensible(o),Reflect.preventExtensions(o),Reflect.isExtensible(o),Reflect.setPrototypeOf(o,p),Reflect.setPrototypeOf(o,null),Reflect.set(o,'x',1))", "true true false\ntrue true false true false false\n"),
    ]);
}

#[test]
fn missing_keys_stay_uninterned() {
    use super::run::{engine, Opts, TestHost};
    use crate::{Outcome, StrView};

    let (_, mut e) = engine(Opts::default());
    let mut host = TestHost::default();
    let script = b"let k='noSuch'+'Property'; Reflect.get({},k); Reflect.has({},k);
        Reflect.deleteProperty({},k); Reflect.getOwnPropertyDescriptor({},k)";
    assert_eq!(
        e.run_script(&mut host, script, 100_000),
        Ok(Outcome::Normal)
    );
    assert!(e
        .heap()
        .lookup_atom(StrView::Latin1(b"noSuchProperty"))
        .is_none());
}

#[test]
fn validation_order() {
    cases(&[
        ("let a={get length(){throw 1}};for(let f of [()=>Reflect.apply(1,null,a),()=>Reflect.construct(()=>{},a),()=>Reflect.construct(Array,a,undefined),()=>Reflect.construct(Array,a,()=>{}),()=>Reflect.apply(Array,null,null)]){try{f()}catch(e){print(e.name)}}","TypeError\nTypeError\nTypeError\nTypeError\nTypeError\n"),
        ("let x={toString(){throw 1}};for(let k of Object.getOwnPropertyNames(Reflect)){try{Reflect[k](0,x)}catch(e){if(!(e instanceof TypeError))throw e}}print('ok')", "ok\n"),
        ("let log='';let k={toString(){log+='k';return 'x'}},d={get value(){log+='d';return 2}};let o={};print(Reflect.defineProperty(o,k,d),log,o.x);try{Reflect.defineProperty(o,k,{get:1})}catch(e){print(e.name)}", "true kd 2\nTypeError\n"),
        ("try{Reflect.apply(class{},null,{get length(){throw 12}})}catch(e){print(e)};try{Reflect.construct(Object,{length:2,get 0(){throw 34}})}catch(e){print(e)}","12\n34\n"),
        ("try{Reflect.construct(Object,{length:65537})}catch(e){print(e.name)};try{Reflect.apply(Object,null,{length:65537})}catch(e){print(e.name)}","RangeError\nRangeError\n"),
    ]);
}
