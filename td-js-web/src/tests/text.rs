use super::*;

fn check(body: &str) {
    let mut p = page("", false);
    run(&mut p, body);
}

#[test]
fn text_encoder_writes_whole_scalars_and_counts_utf16_units() {
    check(
        r#"
    const e=new TextEncoder(), bytes=new Uint8Array(11).fill(90);
    if(e.encoding!=="utf-8" || e.encode().length || e.encode(undefined).length ||
       e.encode("aé😀\ud801").join()!=="97,195,169,240,159,152,128,239,191,189") throw 1;
    let p=e.encodeInto("é😀a",bytes.subarray(1,6));
    if(p.read!==1 || p.written!==2 || bytes.join()!=="90,195,169,90,90,90,90,90,90,90,90") throw 2;
    p=e.encodeInto("😀\ud801ab",bytes.subarray(2,9));
    if(p.read!==3 || p.written!==7 || bytes.join()!=="90,195,240,159,152,128,239,191,189,90,90")throw 3;
    p=e.encodeInto("x",new Uint8Array(0));
    if(p.read || p.written) throw 4;
    for (const op of [()=>e.encode(Symbol()),()=>e.encodeInto("a",new Uint8ClampedArray(8)),
        ()=>e.encodeInto("a",new Int8Array(8)),()=>e.encodeInto("a",bytes.buffer),()=>e.encode.call({})]){
        try{op();throw 5}catch(x){if(!(x instanceof TypeError))throw x}
    }
    "#,
    );
}

#[test]
fn text_codecs_check_arity_and_convert_constructor_options_in_order() {
    check(
        r#"
    let log="";
    const label={toString(){log+="s";return "latin1"}};
    try{new TextEncoder().encodeInto(label);throw 1}
    catch(e){if(!(e instanceof TypeError))throw e}
    if(log!=="")throw Error("stringified before checking arity");
    try{new TextDecoder(label,{get fatal(){log+="f"},get ignoreBOM(){log+="i"}});throw 2}
    catch(e){if(!(e instanceof RangeError))throw e}
    if(log!=="sfi")throw Error("invalid label masked options");
    "#,
    );
}

#[test]
fn text_codec_descriptors_and_fixed_views() {
    check(
        r#"
    for(const ctor of [TextEncoder,TextDecoder]){
        const proto=ctor.prototype;
        if(Object.prototype.toString.call(proto)!=="[object "+ctor.name+"]")throw 1;
        for(const key of Object.getOwnPropertyNames(proto)){
            if(Object.getOwnPropertyDescriptor(proto,key).enumerable!==(key!=="constructor"))throw 2;
        }
    }
    const e=new TextEncoder(), d=new TextDecoder(), x=e.encode("abOKcd");
    if(d.decode(new Uint16Array(x.buffer,2,1))!=="OK")throw 3;
    const immutable=new Uint8Array(x.buffer.transferToImmutable());
    if(d.decode(immutable)!=="abOKcd")throw 4;
    const detached=e.encodeInto("test",x);
    if(detached.read!==0 || detached.written!==0)throw 5;
    const resizable=new Uint8Array(new ArrayBuffer(3,{maxByteLength:5}));
    const transferred=new Uint8Array(new ArrayBuffer(3,{maxByteLength:5}));
    transferred.buffer.transfer();
    for(const target of [immutable,resizable,transferred]){
        try{e.encodeInto("test",target);throw 6}
        catch(e){if(!(e instanceof TypeError))throw e}
    }
    "#,
    );
}

#[test]
fn text_codec_input_output_limits_include_pending_bytes() {
    check(
        r#"
    const d=new TextDecoder(), n=4<<20;
    d.decode(new Uint8Array([226]),{stream:true});
    try{d.decode(new Uint8Array(n));throw 1}catch(e){if(!(e instanceof RangeError))throw e}
    if(d.decode(new Uint8Array([130,172]))!=="€")throw 2;
    try{d.decode(new Uint8Array(n+1));throw 3}catch(e){if(!(e instanceof RangeError))throw e}
    "#,
    );
    check(
        r#"
    const e=new TextEncoder(), n=4<<20;
    try{e.encode("x".repeat(n+1));throw 1}catch(e){if(!(e instanceof RangeError))throw e}
    const source="π".repeat((n>>1)+1);
    try{e.encode(source);throw 2}catch(e){if(!(e instanceof RangeError))throw e}
    const dst=new Uint8Array(n+2);
    const result=e.encodeInto(source,dst);
    if(result.read!==n/2 || result.written!==n || dst[n-1]!==128 || dst[n]!==0)throw 3;
    "#,
    );
}

#[test]
fn text_decoder_preserves_boundaries_and_recognizes_one_bom_per_stream() {
    check(
        r#"
    const e=new TextEncoder(), d=new TextDecoder(" \tUTF8\n");
    if(d.encoding!=="utf-8" || d.fatal || d.ignoreBOM || d.decode()!=="") throw 1;
    const bytes=e.encode("\ufeffaπ😀\ufeff終");
    for(let n=0;n<=bytes.length;n++){
        const piece=new DataView(bytes.buffer,0,n);
        const first=d.decode(piece,{stream:true});
        if(d.decode(undefined,{stream:true})!=="") throw 2;
        const rest=d.decode(bytes.subarray(n));
        if(first+rest!=="aπ😀\ufeff終") throw 3;
    }
    const raw=new TextDecoder("unicode-1-1-utf-8",{ignoreBOM:true,fatal:true});
    if(!raw.fatal || !raw.ignoreBOM || raw.decode(bytes.buffer)!=="\ufeffaπ😀\ufeff終")throw 4;
    const a=new Uint8Array([240,159]), b=new Uint8Array([152,128]);
    if(d.decode(a,{stream:true})!=="") throw 5;
    a.fill(0);
    if(d.decode(b)!=="😀") throw 6;
    if(d.decode(bytes.subarray(0,3),{stream:true})!=="" ||
       d.decode(bytes.subarray(0,3))!=="\ufeff")throw 7;
    "#,
    );
}

#[test]
fn text_decoder_replaces_malformed_sequences_and_resets_on_fatal_errors() {
    check(
        r#"
    const d=new TextDecoder(), f=new TextDecoder(undefined,{fatal:true});
    const raw=xs=>new Uint8Array(xs), opt={stream:true};
    if(d.decode(raw([226,130]),opt)!=="" || d.decode()!=="�")throw 1;
    if(d.decode(raw([192,128,237,160,128]))!=="�����")throw 2;
    if(d.decode(raw([226]),opt)!=="" || d.decode(raw([65,255]))!=="�A�")throw 3;
    for(const xs of [[128],[244,144],[240,143],[237,160],[224,128],[245]]){
        try{f.decode(raw(xs),opt);throw 4}catch(e){if(!(e instanceof TypeError))throw e}
        if(f.decode(raw([239,187,191,65]))!=="A")throw 5;
    }
    f.decode(raw([240,144,144]),opt);
    try{f.decode();throw 6}catch(e){if(!(e instanceof TypeError))throw e}
    try{new TextDecoder("latin1");throw 7}catch(e){if(!(e instanceof RangeError))throw e}
    "#,
    );
}

#[test]
fn text_decoder_rechecks_views_after_option_conversion_and_captures_intrinsics() {
    check(
        r#"
    const d=new TextDecoder(), e=new TextEncoder(), b=e.encode("ok");
    try{d.decode(b,{get stream(){b.buffer.transfer();return false}});throw 1}
    catch(e){if(!(e instanceof TypeError))throw e}
    const r=new ArrayBuffer(2,{maxByteLength:4});
    for(const bad of [r,new Uint8Array(r),new DataView(r),{},null,1,"x"]){
        try{d.decode(bad);throw 2}catch(e){if(!(e instanceof TypeError))throw e}
    }
    const x=e.encode("bytes");
    Object.defineProperty(x,"byteLength",{value:1});
    Object.defineProperty(x,"buffer",{get(){throw 3}});
    Uint8Array.prototype.set=WeakMap.prototype.get=ArrayBuffer.isView=()=>{throw 4};
    if(d.decode(x)!=="bytes" || e.encodeInto("OK",x).written!==2 ||
       d.decode(x)!=="OKtes") throw 5;
    "#,
    );
}
