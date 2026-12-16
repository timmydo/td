//! ArrayBuffer and DataView (§25).
use super::run::{cases, engine, Opts, TestHost};
use crate::{Outcome, Termination};

#[test]
fn buffer_lifetime() {
    cases(&[
        ("let b=new ArrayBuffer(5,{maxByteLength:16}),d=new DataView(b,1),f=new DataView(b,1,4);d.setUint16(0,258);b.resize(2);print(d.byteLength,d.getUint8(0),b.resizable,b.maxByteLength);print(f.byteLength,f.byteOffset);try{f.getUint8(0)}catch(e){print(e.name)}b.resize(9);print(f.byteLength,d.byteLength,d.getUint16(0));let a=b.transfer();print(a.byteLength,a.maxByteLength,b.byteLength,b.detached,d.buffer===b);print(d.byteOffset,d.byteLength);try{d.getInt8(0)}catch(e){print(e.name)}","1 1 true 16\n0 0\nTypeError\n4 8 256\n9 16 0 true true\n0 0\nTypeError\n"),
        ("class B extends ArrayBuffer{static get [Symbol.species](){return ArrayBuffer}} let b=new B(3),d=new DataView(b);d.setInt8(1,-1);let c=b.slice(-2),v=new DataView(c);print(c instanceof B,v.getUint8(0),ArrayBuffer.isView(d),ArrayBuffer.isView(b));let f=c.transferToFixedLength(4);print(c.detached,f.resizable,new DataView(f).getUint16(2))","false 255 true false\ntrue false 0\n"),
        ("let b=new ArrayBuffer(1),v=new DataView(b);try{v.setUint8(42,{valueOf(){print('value');b.transfer();return 2}})}catch(e){print(e.name)}","value\nTypeError\n"),
        ("let b=new ArrayBuffer(2).transferToImmutable(),v=new DataView(b);print(b.immutable,v.getUint16(0));try{v.setUint8(0,1)}catch(e){print(e.name)}","true 0\nTypeError\n"),
    ]);
}

#[test]
fn binary_elements() {
    cases(&[
        ("let d=new DataView(new ArrayBuffer(12));d.setUint32(1,0x89abcdef);print(d.getInt8(1),d.getUint16(1,true),d.getUint32(1),d.getInt32(1));d.setFloat64(3,-0,true);print(1/d.getFloat64(3,true),d.getUint8(10))","-119 43913 2309737967 -1985229329\n-Infinity 128\n"),
        ("let d=new DataView(new ArrayBuffer(8));d.setFloat32(0,1.25);print(d.getUint32(0),d.getFloat32(0));for(let x of [65504,65520,1+2**-11,1+2**-11+2**-40,2**-24,2**-25,-0,NaN]){d.setFloat16(1,x);let y=d.getFloat16(1);print(y,Object.is(y,Math.f16round(x)))}","1067450368 1.25\n65504 true\nInfinity true\n1 true\n1.0009765625 true\n5.960464477539063e-8 true\n0 true\n0 true\nNaN true\n"),
        ("for(let f of [()=>ArrayBuffer(),()=>DataView(),()=>new ArrayBuffer(-1),()=>new ArrayBuffer(67108865),()=>new DataView({},0),()=>new DataView(new ArrayBuffer(2),1,2)])try{f()}catch(e){print(e.name)}","TypeError\nTypeError\nRangeError\nRangeError\nTypeError\nRangeError\n"),
    ]);
}

#[test]
fn buffer_budget_and_deadline() {
    let (_, mut e) = engine(Opts {
        budget: 2 << 20,
        verify: true,
        ..Opts::default()
    });
    let mut host = TestHost::default();
    assert_eq!(
        e.run_script(
            &mut host,
            b"let b=new ArrayBuffer(100,{maxByteLength:4000000})",
            u64::MAX
        ),
        Ok(Outcome::Normal)
    );
    assert_eq!(
        e.run_script(&mut host, b"print(b.byteLength)", u64::MAX),
        Ok(Outcome::Normal)
    );
    assert_eq!(host.out, "100\n");
    host.deadline = Some(host.clock + 4);
    assert_eq!(
        e.run_script(&mut host, b"b.resize(500000)", u64::MAX),
        Err(Termination::Deadline)
    );
    host.deadline = None;
    assert_eq!(
        e.run_script(&mut host, b"print(b.byteLength)", u64::MAX),
        Ok(Outcome::Normal)
    );
    assert_eq!(host.out, "100\n100\n");
    assert_eq!(
        e.run_script(&mut host, b"b.resize(3000000)", u64::MAX),
        Err(Termination::OutOfMemory)
    );
    e.heap.verify().unwrap();
}

#[test]
fn buffer_coercion_order() {
    cases(&[
        ("let b=new ArrayBuffer(2,{maxByteLength:2});b.transfer();for(let x of [-1,Infinity,2**53,3])try{b.resize(x)}catch(e){print(e.name)}","RangeError\nRangeError\nRangeError\nTypeError\n"),
        ("let b=new ArrayBuffer(4,{maxByteLength:4});new DataView(b).setInt8(1,36);let s=b.sliceToImmutable(1,2),v=new DataView(s);print(s.immutable,v.getUint8(0));let x={valueOf(){print('coerced');return -1}};try{v.setUint8(x,x)}catch(e){print(e.name)}try{b.sliceToImmutable(4,{valueOf(){b.resize(1);return 2}})}catch(e){print(e.name)}b.transfer();try{b.sliceToImmutable()}catch(e){print(e.name)}","true 36\nTypeError\nRangeError\nTypeError\n"),
    ]);
}

#[test]
fn buffer_transfer_storage() {
    let (budget, mut e) = engine(Opts {
        budget: 4 << 20,
        verify: true,
        ..Opts::default()
    });
    let mut h = TestHost::default();
    assert_eq!(
        e.run_script(
            &mut h,
            b"let b=new ArrayBuffer(1<<20);new DataView(b).setInt8(0,42)",
            u64::MAX
        ),
        Ok(Outcome::Normal)
    );
    e.heap.collect().unwrap();
    let peak = budget.used();
    assert_eq!(
        e.run_script(&mut h, b"let f=b.transferToFixedLength(1)", u64::MAX),
        Ok(Outcome::Normal)
    );
    e.heap.collect().unwrap();
    let before = budget.used();
    assert!(before + 900000 < peak);
    h.deadline = Some(h.clock + 4);
    assert_eq!(
        e.run_script(&mut h, b"f.transferToImmutable(1000000)", u64::MAX),
        Err(Termination::Deadline)
    );
    h.deadline = None;
    e.heap.collect().unwrap();
    assert!(budget.used() < before + 65536);
    assert_eq!(
        e.run_script(
            &mut h,
            b"print(f.byteLength,new DataView(f).getInt8(0))",
            u64::MAX
        ),
        Ok(Outcome::Normal)
    );
    assert_eq!(h.out, "1 42\n");
    e.heap.set_gc_threshold(usize::MAX);
    assert_eq!(
        e.run_script(&mut h, b"void new ArrayBuffer(2<<20)", u64::MAX),
        Ok(Outcome::Normal)
    );
    e.heap.set_gc_threshold(usize::MAX);
    let before = e.heap.stats().refusals;
    assert_eq!(
        e.run_script(&mut h, b"void new ArrayBuffer(2<<20)", u64::MAX),
        Ok(Outcome::Normal)
    );
    assert!(e.heap.stats().refusals > before);
}
