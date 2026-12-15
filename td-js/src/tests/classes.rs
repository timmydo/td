//! ClassDefinitionEvaluation, DefineField, SuperCall and PrivateGet
//! (§15.7, §7.3, §13.3 and §6.2). Exercise each path with the heap
//! checked at every collection and with one fuel unit per slice.
use super::run::{engine, Opts, TestHost};
use crate::Outcome;

#[track_caller]
pub(super) fn cases(list: &[(&str, &str)]) {
    for &(src, want) in list {
        for stress in [false, true] {
            let (_, mut e) = engine(Opts {
                stress,
                verify: stress,
                ..Opts::default()
            });
            let mut host = TestHost::default();
            let fuel = if stress { 1 } else { u64::MAX / 4 };
            let mut out = e.run_script(&mut host, src.as_bytes(), fuel).unwrap();
            while out == Outcome::Suspended {
                out = e.resume(&mut host, fuel).unwrap()
            }
            assert_eq!(
                (out, host.out.as_str()),
                (Outcome::Normal, want),
                "{src}: {}",
                super::run::display(&e, e.result().unwrap())
            );
        }
    }
}

#[test]
fn classes_with_patterns_and_iterators() {
    cases(&[
        ("class A { #x=41; constructor(a=this.#x,...r){print(a,r)} } class B extends A { constructor(...xs){super(...xs)} } new B(...[undefined,2,3]);class C extends B {} new C(1,2)", "41 2,3\n1 2\n"),
        ("class A { set x(v){this.y=v} get z(){return 42} } class B extends A { #p; f({a=super.z}={}){[this.#p]=[a];({b:super.x}={b:this.#p+1});print(this.#p,this.y)} } new B().f()", "42 43\n"),
        ("class A{constructor({v}){this.v=v}} class B extends A{ y=this.v+1;constructor(x=super({v:2})){print(x===this,this.y)} }new B()", "true 3\n"),
        ("class Θ { #δ=0; add(...args){for(const [i,v] of args.entries())this.#δ+=i*v;return this.#δ} }print(new Θ().add(...[9,3,4]))", "11\n"),
        ("class A { m(){return 7} } class B extends A { f(g=()=>super.m(),x=this){var g;print(g(),x===this)} } new B().f()", "7 true\n"),
    ]);
}

#[test]
fn methods_and_fields() {
    cases(&[
        ("class C {} print(C.name,C.length,new C instanceof C,C.prototype.constructor === C)", "C 0 true true\n"),
        ("class C { x=2; y; constructor(a){this.a=a+this.x} get b(){return this.a} set b(v){this.a=v} };let c=new C(4);print(c.b,c.y,Object.keys(c));c.b=10;print(c.a)", "6 undefined x,y,a\n10\n"),
        ("class F { static a=3; static {this.b=this.a+1;} static c=this.b*2; static get z(){return this.c} };print(F.z,Object.keys(F))","8 a,b,c\n"),
        ("class A { m(){return this} };let a=new A;let m=a.m; print(m(),Object.keys(A.prototype),Object.getOwnPropertyDescriptor(A,'prototype').writable)", "undefined  false\n"),
        ("let S=Symbol('x');let C=class { [S](){return 42} };print(C.name,C.prototype[S].name,new C()[S]())", "C [x] 42\n"),
        ("let s=Symbol('x');let o={ [s]:class{static observed=this.name}, ['m'](){},get ['x'](){} };print(o[s].observed,o.m.name,Object.getOwnPropertyDescriptor(o,'x').get.name)", "[x] m get x\n"),
        ("let C=class D{ static f(){return D} };let old=C; C=null;print(old.name,old.f()===old, typeof D)", "D true undefined\n"),
        ("class C{ static f(){ return C } };let old=C;C=1;print(old.f()===old,C)", "true 1\n"),
        ("let log='';function f(k){log+=k;return k} class C { [f(1)]=f(4);static {f(3)} static [f(2)](){} };print(log);new C;new C;print(log)","123\n12344\n"),
        ("class C { constructor() {} };print(C.toString())","class C { constructor() {} }\n"),
        ("class C { static(){} get; set=1; static static=2; };print(new C().set,C.static,typeof C.prototype.static)","1 2 function\n"),
    ]);
}

#[test]
fn heritage() {
    cases(&[
        ("class A {constructor(x){this.x=x;this.target=new.target} f(){return this.x}} class B extends A {z=super.f();f(){return super.f()+2}};let b=new B(8);print(b.target===B,b.z,b.f(),b instanceof B,b instanceof A)","true 8 10 true true\n"),
        ("class A{constructor(x){this.x=x}}class B extends A{constructor(a){super(a+1);this.z=this.x+1}}print(new B(1).z)","3\n"),
        ("class A{get x(){return this.i}set x(n){this.i=n}}class B extends A{i=1; f(){super.x++;super['x']*=3;return super.x}}print(new B().f())","6\n"),
        ("class A {static f(){return this.x}}class B extends A{static x=1;static f(){return ()=>super.f()}}print(B.f()())","1\n"),
        ("class A{constructor(){return {x:4}}}class B extends A{y=this.x+1;constructor(){let f=()=>super();f()}}print(new B().y)","5\n"),
        ("class A{constructor(x){this.x=x}}class B extends A{constructor(){return ()=>super(8)}y=this.x+1};let f=new B;print(f().y)", "9\n"),
        ("class A extends Array{};let a=new A(1,2);print(a.length,a[1],a instanceof A,a instanceof Array,Array.isArray(a))","2 2 true true true\n"),
        ("class A extends null{constructor(){return {}}};print(Object.getPrototypeOf(A.prototype),new A instanceof A)", "null false\n"),
        ("let p={f(){return this.a}};let q={__proto__:p,a:3,g(){return super.f()}};print(q.g())","3\n"),
        ("class A { f(){return 2} } class B extends A { f(){ return super.f()+1 } }let b=new B;Object.setPrototypeOf(B.prototype,{f(){return 40}});print(b.f())", "41\n"),
    ]);
}

#[test]
fn private_members() {
    cases(&[
        ("class C{ #x=1;#m(){return this.#x} inc(){return ++this.#x}read(){return this.#m()}has(o){return #x in o}}let c=new C;Object.freeze(c);print(c.inc(),c.read(),c.has(c),c.has(Object.create(c)),Object.getOwnPropertySymbols(c).length)","2 2 true false 0\n"),
        ("class A { #x=1; get #y(){return this.#x} set #y(v){this.#x=v} f(){this.#y+=2;return this.#y} };print(new A().f())","3\n"),
        ("class A {static #x=2;static #m(){return this.#x}static {this.y=this.#m()}}print(A.y)", "2\n"),
        ("class A{ #x=1; a(){return this.#x} } class B extends A{ #x=2; b(){return this.#x} }; let b=new B; print(b.a(),b.b())","1 2\n"),
        ("class A { a(){return this.#m()} #m(){return 3} x=this.a(); } print(new A().x)", "3\n"),
        ("class A { #k=42; read(){return class { static x(a){return a.#k} }} } let a=new A;print(a.read().x(a))","42\n"),
        ("function F(){return class C{#x;static has(o){return #x in o}}}let A=F(),B=F();print(A.has(new B),A.has(new A))","false true\n"),
        ("class C{#x; test(o){return o?.#x}} print(new C().test(null))","undefined\n"),
    ]);
}

#[test]
fn dynamic_context() {
    cases(&[
        ("try{class C{ [undeclared = 1](){} }}catch(e){print(e.name)};ordinary=2;print(ordinary)", "ReferenceError\n2\n"),
        ("let o=Object.freeze({x:1});try{class C extends (o.x=2,Object) {}}catch(e){print(e.name)};o.x=3;print(o.x)", "TypeError\n1\n"),
        ("class C{ #x=2; f(){return eval('this.#x')} } print(new C().f())","2\n"),
        ("class C{#x=1; f(){return eval('class D{ #x=2; g(){ return this.#x } }; this.#x+new D().g()')}}print(new C().f())","3\n"),
        ("class C{ #x; f(){try{eval('false && this.#y')}catch(e){print(e.name)}}};new C().f()", "SyntaxError\n"),
        ("class A{m(){return this.x}} class B extends A{x=1;constructor(){eval('super();print(this.x)')}f(){return eval('super.m()')}}print(new B().f())", "1\n1\n"),
        ("class C{ static {try{eval('arguments')}catch(e){print(e.name)}}}", "SyntaxError\n"),
        ("let s=Symbol('s');class C{ static [s]=class{static x=this.name};f=function(){};#x=()=>2;read(){return this.#x.name}}let c=new C; print(C[s].x,c.f.name,c.read())","[s] f #x\n"),
        ("class C{static {class D { x=function(await){return await}; m(await){return await} } let d=new D;print(d.x(3),d.m(4))}}", "3 4\n"),
        ("class C{ static { print((function await(await){return await})(42)) }}", "42\n"),
        ("class C{ static {arguments: {break arguments} print(1)}}", "1\n"),
        ("class D extends Object {constructor(){try{return 1}catch{print(1)}}};try{new D}catch(e){print(e.name)}","TypeError\n"),
    ]);
}

#[test]
fn computed_super_keys() {
    cases(&[
        ("let log='';let k={toString(){log+='k';return 'x'}};class A{set x(v){log+=v}}class B extends A{f(){[super[k]]={ [Symbol.iterator](){return this}, next(){log+='n';return {value:7}} }}}new B().f();print(log)", "nk7\n"),
        ("let log='';let k={toString(){log+='k';return 'x'}};class A{get x(){return 1}set x(n){log+=n}}class B extends A{f(){super[k]++;super[k]=(log+='r',3)}}new B().f();print(log)", "k2rk3\n"),
        ("let k={toString(){Object.setPrototypeOf(B.prototype,{x:2});return 'x'}};class A{get x(){return 1}}class B extends A{f(){return super[k]}}print(new B().f())", "1\n"),
        ("class C{f(){delete super[{toString(){throw 42}}]}}try{new C().f()}catch(e){print(e.name)}","ReferenceError\n"),
        ("print(Object.hasOwn(class {},'name'),Object.getOwnPropertyNames(class C{}),Object.getOwnPropertyNames(class D{constructor(){}}))", "true length,name,prototype length,name,prototype\n"),
    ]);
}

#[test]
fn invalid_class_elements() {
    for s in [
        "get *m(){}",
        "set *m(x){}",
        "*constructor(){}",
        "async constructor(){}",
        "async *'constructor'(){}",
        "static *prototype(){}",
    ] {
        let src = format!("class C{{{s}}}");
        assert_eq!(super::err(&src), crate::ParseErrorKind::Unexpected, "{src}");
    }
    for s in ["*m(){}", "static *constructor(){}", "get\n*m(){}"] {
        super::ok(&format!("class C{{{s}}}"));
    }
    for s in ["async m(){}", "static async m(){}"] {
        let src = format!("class C{{{s}}}");
        assert!(
            matches!(super::err(&src), crate::ParseErrorKind::NotSupported(_)),
            "{src}"
        );
    }
}

#[test]
fn class_errors() {
    for src in [
        "class C{ #x; #x; }",
        "class A{constructor(){}constructor(){}}",
        "class C{constructor;}",
        "class C{get constructor(){}}",
        "class C{#constructor(){}}",
        "class A{static prototype(){}}",
        "class A{ get #x(){} static set #x(v){} }",
        "class A { m(){ return this.#x } }",
        "class C{x=arguments}",
        "class C{x=()=>arguments}",
        "class C{static {return}}",
        "class C{static {await}}",
        "class C{static {class D { x=await }}}",
        "class C{static {class D { static x=await }}}",
        "class C{static {function await(){}}}",
        "class C{static {super()}}",
        "class C{m(){super()}}",
        "class C{constructor(){super()}}",
        "class C{m(){function f(){return super.x}}}",
        "class C{m(){delete this.#x} #x}",
        "class C{m(){return super.#x} #x}",
        "class C{m(){return !#x in this} #x}",
        "class C{m(){return this.#x} } class D{#x}",
        "class C{m(a,a){}}",
        "class C{m(){with({}){}}}",
        "let C;class C{}",
    ] {
        assert!(super::parse(src).is_err(), "{src}");
    }
    cases(&[
        ("class A{};try{A()}catch(e){print(e.name)}", "TypeError\n"),
        ("try{class A extends A {}}catch(e){print(e.name)}","ReferenceError\n"),
        ("class A extends null{};try{new A}catch(e){print(e.name)}","TypeError\n"),
        ("class A{};class B extends A{constructor(){this.n=1}}try{new B}catch(e){print(e.name)}","ReferenceError\n"),
        ("class A{};class B extends A{constructor(){super();super()}}try{new B}catch(e){print(e.name)}","ReferenceError\n"),
        ("class A{};class B extends A{constructor(){return 1}}try{new B}catch(e){print(e.name)}","TypeError\n"),
        ("class A{#x=1;static read(o){return o.#x}}try{A.read({})}catch(e){print(e.name)}","TypeError\n"),
        ("class C { #m(){} f(){this.#m=1} }try{new C().f()}catch(e){print(e.name)}","TypeError\n"),
        ("let o={};class A {constructor(){return o}}class B extends A{#x};new B;try{new B}catch(e){print(e.name)}","TypeError\n"),
    ]);
}
