//! Iterator wrappers, helpers and consumers (ECMA-262 2025 §27.1).
use super::run::cases;

#[test]
fn iterator_from() {
    cases(&[
        ("for(let f of [()=>Iterator(),()=>new Iterator(),()=>{Iterator.prototype.constructor=1}])try{f()}catch(e){print(e.name)} class C extends Iterator { next(){return {done:true}} } let x=new C;x.constructor=3;x[Symbol.toStringTag]='C';print(x.constructor,Object.prototype.toString.call(x),Iterator.from(x)===x)",
         "TypeError\nTypeError\nTypeError\n3 [object C] true\n"),
        ("let src={get next(){print('get');return function(){print(this===src,arguments.length);return 42}}};let w=Iterator.from(src);print(w.next(8),w.return(9).done);src.return=function(){print(this===src,arguments.length);return 7};print(w.return(5));print(Iterator.from('a😀').toArray().join('-'))",
         "get\ntrue 0\n42 true\ntrue 0\n7\na-😀\n"),
        ("let w=Iterator.from({}),h=w.map(x=>x);for(let [x,y] of [[w,h],[h,w]])for(let f of [x.next,x.return])try{f.call(y)}catch(e){print(e.name)} print(Object.prototype.toString.call(w),Object.prototype.toString.call(h))",
         "TypeError\nTypeError\nTypeError\nTypeError\n[object Iterator] [object Iterator Helper]\n"),
    ]);
}

#[test]
fn iterator_transforms() {
    cases(&[
        ("let src={i:0,get next(){print('get');return function(){return this.i++===0?{get value(){throw 1}}:{value:this.i}}},return(){print('close');return {}}};let h=Iterator.prototype.drop.call(src,1.9).take(1);print('lazy');print(h.next().value);print(h.next().done,h.next().done)",
         "get\nlazy\n2\nclose\ntrue true\n"),
        ("let h=[1,2,3].values().filter((x,i)=>i!==1).map((x,i)=>x+i).flatMap((x,i)=>({get next(){let j=0;return ()=>({value:[x,i,j],done:j++===2})}}));print(h.next().value);print(JSON.stringify(h.toArray()))",
         "1,0,0\n[[1,0,1],[4,1,0],[4,1,1]]\n"),
        ("let h=[1].values().map(x=>{try{h.return()}catch(e){print(e.name)}return x});print(h.next().value,h.return(8).value,h.next().done);let p=Iterator.from({return(){print(p.next().done);return {}}}).take(3);print(p.return().done)",
         "TypeError\n1 undefined true\ntrue\ntrue\n"),
        ("function *g(){try{yield 1}finally{print('close')}}let h=g().flatMap(x=>'str');try{h.next()}catch(e){print(e.name,h.next().done)}print([1,2].values().take(-0.1).next().done,[1,2].values().drop(Infinity).next().done)",
         "close\nTypeError true\ntrue true\n"),
        ("function src(n){return {next(){return {value:n}},return(){print(n);throw n}}}let h=Iterator.from(src(1)).flatMap(()=>src(2));print(h.next().value);try{h.return()}catch(e){print('error',e,h.next().done)}",
         "2\n2\n1\nerror 2 true\n"),
        ("let h=Iterator.from({next(){return {}},return(){print('outer');throw 9}}).flatMap(()=>({next(){throw 8},return(){print('inner')}}));try{h.next()}catch(e){print(e,h.next().done)}",
         "outer\n8 true\n"),
    ]);
}

#[test]
fn iterator_consumers() {
    cases(&[
        ("function *src(){try{yield {v:1};yield {v:2}}finally{print('close')}}print(src().find(v=>true).v,src().some(v=>true),src().every(v=>false));print(src().reduce((a,b,i)=>({v:a.v+b.v+i})).v)",
         "close\nclose\nclose\n1 true false\nclose\n4\n"),
        ("let v=[3,4];print(v.values().forEach(function(x,i){'use strict';print(this,i,x)}));print([].values().reduce(()=>1,undefined));try{[].values().reduce(()=>1)}catch(e){print(e.name)}",
         "undefined 0 3\nundefined 1 4\nundefined\nundefined\nTypeError\n"),
        ("let o={get next(){throw 5},return(){print('close');throw 9}};for(let [f,arg] of [['take',NaN],['take',2**53],['drop',{valueOf(){throw 6}}],['map',0],['some',null],['every',()=>true]])try{Iterator.prototype[f].call(o,arg)}catch(e){print(e.name||e)}",
         "close\nRangeError\nclose\nRangeError\nclose\n6\nclose\nTypeError\nclose\nTypeError\n5\n"),
        ("let o={next(){return {value:7}},return(){throw 5}};for(let f of [x=>{throw x},x=>true])try{Iterator.prototype.some.call(o,f)}catch(e){print(e)}",
         "7\n5\n"),
    ]);
}

#[test]
/// Iterator joining proposal, sec-iterator.prototype.join.
fn iterator_join_checks_length_before_copy() {
    use super::run::{run_opts, Opts};
    let r = run_opts(
        "let s='x';for(let i=0;i<26;i++)s+=s;try{['a',s].values().join('')}catch(e){print(e.name)}",
        Opts {
            budget: 8 << 20,
            ..Opts::default()
        },
    );
    assert_eq!(r.outcome, crate::Outcome::Normal);
    assert_eq!(r.out, "RangeError\n");
}

#[test]
/// Iterator proposals, sec-iterator.concat and
/// sec-iterator.prototype.{chunks,windows,join,includes}.
fn iterator_buffering_and_short_circuits() {
    cases(&[
        ("let h=[1,2,3,4,5].values().chunks(2);print(JSON.stringify(h.toArray()));let w=[1,2,3,4].values().windows(2);let first=w.next().value;first[1]=42;print(JSON.stringify(w.toArray()))",
         "[[1,2],[3,4],[5]]\n[[2,3],[3,4]]\n"),
        ("let a='y'.repeat(50),b='x'.repeat(40);print([b+(a+'Ω')].values().includes((b+a)+'Ω'))",
         "true\n"),
        ("let prefix='x'.repeat(40),s=prefix+'y';try{Iterator.prototype.windows.call({return(){print('close');return {}}},2,s)}catch(e){print(e.name)} print([s].values().includes(prefix+'y'),[s].values().includes(prefix+'z'))",
         "close\nTypeError\ntrue false\n"),
        ("let it=Iterator.from([17]);print(it.windows(2,'allow-partial').next().value.join());print([1].values().windows(2,'only-full').next().done);let c=Iterator.prototype.chunks.call({i:0,next(){return {value:this.i++,done:this.i>1}},return(){print('close')}},3);print(c.next().value.length,c.return().done)",
         "17\ntrue\n1 true\n"),
        ("for (let [name,arg] of [['chunks',1.1],['chunks',0],['windows','1'],['windows',4294967296]]){let it={get next(){throw 1},return(){print('closed');throw 2}};try {Iterator.prototype[name].call(it,arg)} catch(e){print(e.name)}}",
         "closed\nTypeError\nclosed\nRangeError\nclosed\nTypeError\nclosed\nRangeError\n"),
        ("function *gen(){try{yield -0;yield NaN;yield 9}finally{print('close')}}print(gen().includes(+0),gen().includes(NaN,1),gen().includes(9,Infinity));print([1,null,undefined,'end'].values().join('-'))",
         "close\nclose\nclose\ntrue true false\n1---end\n"),
        ("let it={get next(){print('get');return ()=>({value:{toString(){throw 7}}})},return(){print('close');throw 8}};try{Iterator.prototype.join.call(it,{toString(){print('sep');return ','}})}catch(e){print(e)}",
         "sep\nget\nclose\n7\n"),
        ("let stream={get [Symbol.iterator](){print('get');return function *(){try{print('run');yield {n:9}}finally{print('done')}}}};let c=Iterator.concat([],stream,stream);print('start');print(c.next().value.n,c.return().done,c.next().done)",
         "get\nget\nstart\nrun\ndone\n9 true true\n"),
    ]);
}

#[test]
/// Joint iteration proposal, sec-iterator.zip and sec-iterator.zipkeyed.
fn zip_closure_and_padding() {
    super::run::cases(&[
        ("let z=Iterator.zip([[1,2],[3],[]],{mode:'longest',padding:[8,9,10]});print(JSON.stringify(z.toArray()));let k=Symbol();let r=Iterator.zipKeyed({a:[1],b:undefined,[k]:[2,3]},{mode:'longest',padding:{a:9}}).toArray();print(Object.getPrototypeOf(r[0])===null,Object.keys(r[0]),r[1].a,r[1][k])",
         "[[1,3,10],[2,9,10]]\ntrue a 9 3\n"),
        ("function it(n){return {next(){return {value:n}},return(){print('close',n);throw n}}}let z=Iterator.zip([it(1),it(2)]);try{z.return()}catch(e){print(e)};print(z.next().done);try{Iterator.zip([it(3),1])}catch(e){print(e.name)}",
         "close 2\nclose 1\n2\ntrue\nclose 3\nTypeError\n"),
        ("function *f(n){try{yield n;yield n+1}finally{print('close',n)}}let z=Iterator.zip([f(1),[4],f(5)],{mode:'strict'});print(z.next().value);try{z.next()}catch(e){print(e.name)}print(z.next().done)",
         "1,4,5\nclose 5\nclose 1\nTypeError\ntrue\n"),
        ("let z=Iterator.zip([[],{next(){return {get value(){throw 4}}},return(){print('close');return {}}}],{mode:'strict'});try{z.next()}catch(e){print(e.name)}",
         "close\nTypeError\n"),
    ]);
}
