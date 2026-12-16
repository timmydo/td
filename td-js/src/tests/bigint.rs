//! BigInt primitive, operators and conversions (§6.1.6.2, §7, §21.2).
use super::run::{cases, engine, Opts, TestHost};
use crate::{Outcome, Termination};

#[test]
fn big_literals_and_keys() {
    cases(&[
        ("let a=0x1_0000_0000_0000_0011n;print(typeof a,a,0b1_01n+0o11n,BigInt('  +0017 '),!!0n,!!-1n,BigInt(true));print(BigInt('0x10000000000000011')===a,Object.is(0n,-0n),new Map([[a,3]]).get(2n**64n+17n))","bigint 18446744073709551633 14 17 false true 1\ntrue true 3\n"),
        ("let a={0x10n(){return 8},get 4n(){return 9}};let {16n:f,4n:v}=a;class C{0b11n=6;0o11n(){return 10}}print(f.name,f(),v,Object.getOwnPropertyDescriptor(a,'4').get.name,new C()[3],new C()[9n]());print(eval('0xffn+1n'),Function('return 4n')())","16 8 9 get 4 6 10\n256 4\n"),
        ("let b=Object(12345678901234567890n);print(typeof b,b instanceof BigInt,b.valueOf()===12345678901234567890n,Object.prototype.toString.call(b),b.toString(16),b.toLocaleString());try{JSON.stringify(b)}catch(e){print(e.name)}BigInt.prototype.toJSON=function(){return String(this)};print(JSON.stringify([3n,b]))","object true true [object BigInt] ab54a98ceb1f0ad2 12,345,678,901,234,567,890\nTypeError\n[\"3\",\"12345678901234567890\"]\n"),
    ]);
}

#[test]
fn big_operators() {
    cases(&[
        ("let a=2n**80n+1n;print(a*a,(a*a-1n)/a,(a*a-1n)%a);print(-7n/3n,-7n%3n,7n%-3n,(-2n)**11n);let b=-1n;print(b++,++b,b--,--b,~b)","1461501637330902918203687250567922248914281955329 1208925819614629174706176 1208925819614629174706176\n-2 -1 1 -2048\n-1 1 1 -1 0\n"),
        ("print(-7n>>1n,-7n<<-2n,-1n>>9999999999999999999999n,3n>>-40n);print(-3n&7n,-5n|2n,0xffffn^-1n,BigInt.asIntN(16,65535n),BigInt.asUintN(36,-1n),BigInt.asUintN(0,3n))","-4 -2 -1 3298534883328\n5 -5 -65536 -1 68719476735 0\n"),
        ("print(0n==false,1n===1,1n==1,16n=='0x10',1n<'1.5',1n>='a',2n<2.1,-3n<-2.9,1n<Infinity,0n<=NaN);print(9007199254740993n>9007199254740992,Number(9007199254740993n),Number(9007199254740995n));print(1n+'x',''+Object(9n))","true false true true false false true true true false\ntrue 9007199254740992 9007199254740996\n1x 9\n"),
        ("for(let f of [()=>new BigInt(1),()=>BigInt('1n'),()=>BigInt('1.1'),()=>BigInt(1.1),()=>BigInt(null),()=>+1n,()=>1n+2,()=>1n>>>2n,()=>1n/0n,()=>2n**-1n,()=>1n<<1048576n,()=>BigInt.asUintN(8,1)])try{f()}catch(e){print(e.name)}","TypeError\nSyntaxError\nSyntaxError\nRangeError\nTypeError\nTypeError\nTypeError\nTypeError\nRangeError\nRangeError\nRangeError\nTypeError\n"),
    ]);
}

#[test]
fn big_bounded_work() {
    let (_, mut e) = engine(Opts {
        verify: true,
        ..Opts::default()
    });
    let mut host = TestHost::default();
    assert_eq!(
        e.run_script(
            &mut host,
            b"let a=(1n<<400000n)-1n,b=a-1n;print(a>0n)",
            u64::MAX
        ),
        Ok(Outcome::Normal)
    );
    host.deadline = Some(host.clock + 3);
    assert_eq!(
        e.run_script(&mut host, b"a*a", u64::MAX),
        Err(Termination::Deadline)
    );
    host.deadline = Some(host.clock + 3);
    assert_eq!(
        e.run_script(&mut host, b"a>b", u64::MAX),
        Err(Termination::Deadline)
    );
    host.deadline = None;
    assert_eq!(
        e.run_script(&mut host, b"print(a>>399999n)", u64::MAX),
        Ok(Outcome::Normal)
    );
    assert_eq!(host.out, "true\n1\n");
}

#[test]
fn big_arithmetic_against_i128() {
    use std::fmt::Write;
    let mut state = 91u64;
    let mut next = || {
        state = state.wrapping_mul(6364136223846793005).wrapping_add(1);
        i128::from(state as i64)
    };
    let mut code = String::new();
    let mut want = String::new();
    for i in 0..64 {
        let x = next();
        let y = next() | 1;
        writeln!(code,"{{let x={x}n,y={y}n;print(x+y,x-y,x*y,(x*y+1n)/y,(x*y+1n)%y,x^y,x&y,x|y,x<<{i}n,x>>{i}n)}}").unwrap();
        writeln!(
            want,
            "{} {} {} {} {} {} {} {} {} {}",
            x + y,
            x - y,
            x * y,
            (x * y + 1) / y,
            (x * y + 1) % y,
            x ^ y,
            x & y,
            x | y,
            x << i,
            x >> i
        )
        .unwrap();
    }
    let result = super::run::run(&code);
    assert_eq!(result.outcome, Outcome::Normal);
    assert_eq!(result.out, want);
}

#[test]
fn big_limits() {
    let r = super::run::run(
        r#"
        let x=1n<<1048575n;
        print(BigInt.asIntN(1048577,-x)===-x,BigInt.asUintN(1048577,x)===x);
        print(~(-x)===x-1n,~x===-x-1n,2n**1048575n===x,x>>1048575n);
        let s='0x8'+'0'.repeat(262143);
        print(BigInt(s)===x);
        for(let f of [()=>x+x,()=>-x-x,()=>x**65536n,()=>x<<1n,()=>BigInt(s+'0'),()=>BigInt.asUintN(1048577,-1n)])try{f()}catch(e){print(e.name)}
    "#,
    );
    assert_eq!(r.outcome, Outcome::Normal);
    assert_eq!(r.out,"true true\ntrue true true 1\ntrue\nRangeError\nRangeError\nRangeError\nRangeError\nRangeError\nRangeError\n");
}

#[test]
fn big_boundaries() {
    cases(&[
        ("let m=BigInt(Number.MAX_VALUE);print(Number(m)===Number.MAX_VALUE,Number(m+(1n<<970n)),Number(m+(1n<<970n)-1n)===Number.MAX_VALUE,BigInt(2**100)===1n<<100n);print(.5>0n,-.25<0n,1n<1.5,BigInt('  '),BigInt('0B001'),BigInt('0x1A'))","true Infinity true true\ntrue true true 0 1 26\n"),
        ("let n=(1n<<98n)+109n;print(BigInt('0o'+n.toString(8))===n,BigInt('0x'+n.toString(16))===n, BigInt(n.toString())===n);let f=()=>({valueOf(){return BigInt('12345678901234567890')}});print(f()-f(),f()*0n,f()==12345678901234567890n,f()>=f())","true true true\n0 0 true true\n"),
        ("let x=String.fromCharCode(1,256);let o={[x]:true};let m=new Map([[1n,7],[x,8]]);print(o[x],typeof x,x===1n,m.size,m.get(1n),m.get(x));print(Reflect.construct(Object,[],BigInt) instanceof BigInt)","true string false 2 7 8\ntrue\n"),
    ]);
}

#[test]
fn big_binary_views() {
    cases(&[
        ("let b=new ArrayBuffer(24),d=new DataView(b),a=new BigInt64Array(b),u=new BigUint64Array(b);d.setBigInt64(0,-2n,true);d.setBigUint64(9,'0x0102030405060708');print(a[0],u[0],d.getBigInt64(0,true),d.getBigUint64(9,true).toString(16),d.getUint8(9));u[1]=-1n;u[2]=(1n<<80n)+9n;print(a[1],a[2],a.BYTES_PER_ELEMENT)","-2 18446744073709551614 -2 807060504030201 1\n-1 9 8\n"),
        ("let b=new ArrayBuffer(8,{maxByteLength:24});let a=new BigInt64Array(b),u=new BigUint64Array(b);a[0]=true;a[1]={valueOf(){b.resize(16);return -1n}};print(u.length,u[1],a.join());b.resize(7);print(a.length,u[0]);b.resize(24);print(a.join());for(let f of [()=>a[7]=2,()=>a.fill(1),()=>new DataView(b).setBigInt64(24,2),()=>a.set(new Uint8Array(0)),()=>new Uint8Array(a),()=>new BigInt64Array([undefined])])try{f()}catch(e){print(e.name)}","2 18446744073709551615 1,-1\n0 undefined\n1,0,0\nTypeError\nTypeError\nTypeError\nTypeError\nTypeError\nTypeError\n"),
    ]);
}

#[test]
fn big_typed_operations() {
    cases(&[
        ("let b=new ArrayBuffer(16,{maxByteLength:16}),a=new BigInt64Array(b);try{a.with(0,{valueOf(){b.resize(8);return 1n}})}catch(e){print(e.name)}print(0 in a,1 in a,Reflect.defineProperty(a,'0',{value:3n}),a[0])","TypeError\ntrue false true 3\n"),
        ("class A extends BigInt64Array{static get [Symbol.species](){return BigUint64Array}}let s=A.of(-1n,3n).slice(); print(s instanceof BigUint64Array,s)","true 18446744073709551615,3\n"),
        ("let a=BigInt64Array.of(-(1n<<63n),123456789n);let b=a.filter((x,i)=>{a[i]=0n;return true});print(a,b,BigUint64Array.of(-1n)[0]);let c=new BigInt64Array(b.buffer.transferToImmutable());print(Reflect.defineProperty(c, '0', {value:-(1n<<63n)}),Reflect.set(c,0,1n),c.at(-1))","0,0 -9223372036854775808,123456789 18446744073709551615\ntrue false 123456789\n"),
        ("let a=BigInt64Array.of(9007199254740993n,-8n,-10n,9007199254740992n);print(a.toSorted(),a.map(x=>x*2n).filter(x=>x<0n),a.with(0,'7').at(0));print(a.reduce((x,y)=>x+y),Object.getOwnPropertyDescriptor(a,'0').value,[...a.entries()][2],a.includes(-8n),a.includes(-8));print(new BigUint64Array(a).slice(1,3));a.set(new BigUint64Array(a.buffer,0,3),1);print(a)","-10,-8,9007199254740992,9007199254740993 -16,-20 7\n18014398509481967 9007199254740993 2,-10 true false\n18446744073709551608,18446744073709551606\n9007199254740993,9007199254740993,-8,-10\n"),
        ("class A extends BigInt64Array {static get [Symbol.species](){return Uint8Array}}let a=new A(0);for(let f of [()=>a.map(x=>x),()=>a.filter(x=>true),()=>a.slice(),()=>a.subarray()])try{f()}catch(e){print(e.name)}print(a.toReversed().constructor.name,BigUint64Array.from([1,2],BigInt))","TypeError\nTypeError\nTypeError\nTypeError\nBigInt64Array 1,2\n"),
    ]);
}
