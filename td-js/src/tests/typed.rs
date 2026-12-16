//! Integer-indexed exotic objects (§10.4.5) and typed arrays (§23.2).
use super::run::cases;

#[test]
fn typed_construction() {
    cases(&[
        ("let x=new Uint8ClampedArray([-1,0.5,1.5,2.5,256,NaN]);print(x,x.BYTES_PER_ELEMENT,x.byteLength,ArrayBuffer.isView(x));let a=new Float16Array([1.5,65520]);print(a[0],a[1],a.byteLength,new Uint16Array(a.buffer)[0])","0,0,2,2,255,0 1 6 true\n1.5 Infinity 4 15872\n"),
        ("class I extends Int16Array{}let a=I.from(new Set([1,2]),(v,i)=>v+2*i), b=I.of(-1,65535);print(a instanceof I,Object.prototype.toString.call(a),a,b,new Uint8Array(b));print(Int8Array.prototype.values===Float64Array.prototype[Symbol.iterator])","true [object Int16Array] 1,4 -1,-1 255,255\ntrue\n"),
        ("let a=new Uint8Array({0:255,1:256,length:2});a[0]=1;let b=new Uint8Array(a);b[0]=8;print(a,b,a.buffer!==b.buffer);for(let f of [()=>Int8Array(1),()=>new Uint32Array(new ArrayBuffer(3)),()=>new Int16Array(a.buffer,1),()=>new Float64Array(1<<24)])try{f()}catch(e){print(e.name)}","1,0 8,0 true\nTypeError\nRangeError\nRangeError\nRangeError\n"),
    ]);
}

#[test]
fn typed_properties() {
    cases(&[
        ("let x=new Int8Array([4]),p={};Object.setPrototypeOf(x,p);for(let k of ['-0','-1','1.5','NaN','Infinity','1e+21','1']){p[k]=42;x[k]=8;if(k in x||x[k]!==undefined)throw k}x['01']=3;x['1.0']=5;print(Reflect.ownKeys(x),Object.values(x),delete x[0],Reflect.defineProperty(x,'0',{writable:false}))","0,01,1.0 4,3,5 false false\n"),
        ("let b=new ArrayBuffer(4,{maxByteLength:16}),a=new Uint16Array(b,2),f=new Uint16Array(b,2,1);a[0]={valueOf(){b.resize(1);return 7}};print(a.length,f.byteLength,a.byteOffset,a[0]);b.resize(7);print(a.length,f.length,a[0]);let d=Object.getOwnPropertyDescriptor(a,0);print(d.writable,d.configurable,d.enumerable);b.transfer();print(a.length,f.length,a.byteOffset)","0 0 0 undefined\n2 1 0\ntrue true true\n0 0 0\n"),
        ("let a=new Int16Array([3]),r={};print(Reflect.set(a,'0',4,r),r[0],a[0],Reflect.set(a,'2',4,r),r[2]);let b=new Uint8Array(a.buffer.transferToImmutable());print(Reflect.set(b,0,9),Reflect.defineProperty(b,0,{value:3}),Object.isFrozen(Object.freeze(b)))","true 4 3 true undefined\nfalse true true\n"),
        ("let b=new ArrayBuffer(2,{maxByteLength:4}),x=new Uint8Array(b);x[0]=2;x[1]=1;Object.defineProperty(x,'length',{value:4});try{Array.prototype.sort.call(x,(a,c)=>{b.resize(4);return a-c})}catch(e){print(e.name)}print([...x])","TypeError\n1,2,0,0\n"),
    ]);
}

#[test]
fn typed_algorithms() {
    cases(&[
        ("let a=Uint8Array.of(3,4,1,2);a.set(a.subarray(0,3),1);print(a,a.slice(1),a.subarray(1));print(a.map(x=>x+1).filter(x=>x%2===0).reduce((a,b)=>a+b));print(a.toReversed(),a.with(-1,8),a.toSorted(),a)","3,3,4,1 3,4,1 3,4,1\n10\n1,4,3,3 3,3,4,8 1,3,3,4 3,3,4,1\n"),
        ("let a=new Float32Array([NaN,0,10,2,-0,NaN]);a.sort();print(a,1/a[0],1/a[1],a.includes(NaN),a.indexOf(NaN));print(a.findLastIndex(x=>x===2),a.at(-3))","0,0,2,10,NaN,NaN -Infinity Infinity true -1\n2 10\n"),
        ("class S extends Uint16Array{static get [Symbol.species](){return Uint8Array}}let a=S.of(300,400);let b=a.map(x=>x);print(b instanceof Uint8Array,b,a.filter(x=>x>350),a.toReversed() instanceof S)","true 44,144 144 false\n"),
        ("let a=new Int32Array([1,2,3]);a.forEach((v,i)=>{if(!i)a.buffer.transfer();print(v)});try{a.values()}catch(e){print(e.name)}","1\nundefined\nundefined\nTypeError\n"),
    ]);
}

#[test]
fn typed_from_boxed_source() {
    cases(&[("let receiver;Object.defineProperties(Number.prototype,{length:{get(){'use strict';receiver=this;return 1}},0:{get(){'use strict';print(typeof this,this===receiver);return 5}}});print(Uint8Array.from(2))","object true\n5\n")]);
}

#[test]
fn typed_join_reentry() {
    cases(&[("let a=Uint8Array.of(1,2);Number.prototype.toLocaleString=function(){return a.join('-')};print(a.toLocaleString())","1-2,1-2\n")]);
}

#[test]
fn typed_immutable_precedence() {
    cases(&[("let a=new Uint8Array(new ArrayBuffer(2).transferToImmutable());let receiver=Object.create(a);print(Reflect.set(a,'-0',5,receiver),Reflect.set(a,9,5,receiver));function C(){return a}for(let f of [()=>a.set([],-1),()=>Uint8Array.of.call(C),()=>Uint8Array.from.call(C,[0],()=>print('mapper'))])try{f()}catch(e){print(e.name)}","false false\nTypeError\nTypeError\nTypeError\n")]);
}

#[test]
/// ECMA-262 sec-uint8array.frombase64 and sec-uint8array.fromhex,
/// with the associated setFrom and encoding methods.
fn byte_text_roundtrips_and_prefix_writes() {
    super::run::cases(&[
        ("for(let n of [1,2]){let t=new Uint8Array(n).fill(255);try{t.setFromBase64('A'.repeat(n+1)+'#')}catch(e){print(e.name,t.toHex())}}",
         "SyntaxError ff\nSyntaxError ffff\n"),
        ("let part='a'.repeat(37);print(Uint8Array.fromHex(part+'b').toHex()===part+'b',Uint8Array.fromBase64(part+'aaa').toBase64()===part+'aaa')",
         "true true\n"),
        ("let u=Uint8Array.fromHex('0061aBFF');print(u.toHex(),u.toBase64(),u.toBase64({alphabet:'base64url',omitPadding:true}));print(Uint8Array.fromBase64(' A G G r / w = = ').toHex())",
         "0061abff AGGr/w== AGGr_w\n0061abff\n"),
        ("let b=new Uint8Array(5),u=b.subarray(1,4);print(JSON.stringify(u.setFromBase64('Zm9v#')),b.toHex());try{u.setFromHex('aabbQq')}catch(e){print(e.name,u.toHex())};try{u.setFromHex('a')}catch(e){print(e.name,u.toHex())}",
         "{\"read\":4,\"written\":3} 00666f6f00\nSyntaxError aabb6f\nSyntaxError aabb6f\n"),
        ("let u=new Uint8Array(5);try{u.setFromBase64('Zm9vZh==',{lastChunkHandling:'strict'})}catch(e){print(e.name,u.toHex())};print(JSON.stringify(u.setFromBase64(' Zm9v Zg=',{lastChunkHandling:'stop-before-partial'})));print(Uint8Array.fromBase64('Zh').toHex())",
         "SyntaxError 666f6f0000\n{\"read\":5,\"written\":3}\n66\n"),
        ("let u=new Uint8Array([0]);print(u.toBase64({get alphabet(){u[0]=255;return 'base64'}}));try{u.setFromBase64('Zm9v',{get alphabet(){u.buffer.transfer();return 'base64'}})}catch(e){print(e.name)}",
         "/w==\nTypeError\n"),
    ]);
}
