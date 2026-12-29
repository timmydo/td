use super::*;

#[test]
fn binary_strings_use_latin1_and_forgiving_base64() {
    let mut p = page("", false);
    run(
        &mut p,
        r#"
        if(atob("")!==""||btoa("")!==""||atob(" \tQ\rQ=\n=\f")!=="A")throw 1;
        if(atob("YQ")!=="a" || atob("YR==")!=="a" || atob("Zm9")!=="fo")throw 2;
        if(btoa("\x00\xff\xfe")!=="AP/+" || atob("AP/+")!=="\x00\xff\xfe")throw 3;
        for(const bad of ["Y","Y=","YQ=","YQ===","=","AA=A","AA-_","AA\v","AA\u00a0","ABCD="]){
            let ok=false;
            try { atob(bad); } catch(e) { ok=e.name==="InvalidCharacterError" && !(e instanceof TypeError); }
            if(!ok)throw bad;
        }
        for(const bad of ["\u0100","\ud800"]){
            let ok=false;
            try { btoa(bad); } catch(e) {ok=e.name==="InvalidCharacterError" && !(e instanceof TypeError);}
            if(!ok)throw 4;
        }
        if(atob(" ").length || atob("Zm8=")!=="fo" || btoa(0)!=="MA==")throw 7;
        for(const f of [atob,btoa]) {
            for(const args of [[], [Symbol()]]) {
                let ok=false;
                try{f(...args);}catch(e){ok=e instanceof TypeError;}
                if(!ok)throw 8;
            }
        }
        const binary="abc".repeat(256)+"\xff";
        if(atob(btoa(binary))!==binary)throw 5;
        const bytes=text=>Uint8Array.from(atob(text),c=>c.charCodeAt(0));
        const encode=data=>btoa(String.fromCharCode(...new Uint8Array(data)));
        if(encode(bytes("AP/+").buffer)!=="AP/+")throw 6;
    "#,
    );
}

fn reads(js: &str, stress: bool) {
    let mut p = page("", stress);
    run(
        &mut p,
        &format!("let done=false; (async()=>{{{js}\n;done=true}})()"),
    );
    run(&mut p, "if(!done) throw 'blob read failed'");
}

#[test]
fn parts_take_byte_snapshots_and_each_read_is_fresh() {
    reads(
        r#"
      const bytes=new Uint8Array([0,65,66,67,68,0]);
      const b=new Blob([new Uint16Array(bytes.buffer,2,1),
        new DataView(bytes.buffer,1,2),bytes.subarray(3,5),new Blob(['!'])],
        {type:'TexT/PLAIN;Charset=UTF-8'});
      bytes.fill(90);
      if(b.size!==7 || b.type!=='text/plain;charset=utf-8' || await b.text()!=='BCABCD!') throw 1;
      const copy=await b.arrayBuffer(), a=new Uint8Array(copy);
      if(!(copy instanceof ArrayBuffer) || a.join()!=='66,67,65,66,67,68,33') throw 2;
      a.fill(0);
      const more=await b.bytes();
      if(!(more instanceof Uint8Array) || more[0]!==66 || copy===await b.arrayBuffer()) throw 3;
      if(await new Blob([more.buffer]).text()!=='BCABCD!') throw 4;
      if(await b.slice(-4,-1,'X/Y').text()!=='BCD' || b.slice(2,1).size ||
         b.slice().type || b.slice(1,3,'X/Y').type!=='x/y' ||
         b.slice(0.5,1.5).size!==2 || b.slice(-Infinity,Infinity).size!==b.size) throw 5;
    "#,
        false,
    );
}

#[test]
fn utf8_endings_and_file_metadata() {
    reads(
        r#"
      const f=new File(['π\r\nx\ry',new Blob(['\r']),'\ud800'], 'p/\ud801',
                       {type:'A\nB',lastModified:12.7,endings:'native'});
      if(!(f instanceof Blob) || !(f instanceof File) || f.name!=='p/�' ||
         f.lastModified!==12 || f.size!==10 || f.type!=='' || f.slice() instanceof File) throw 1;
      if(await f.text()!=='π\nx\ny\r�' || await f.slice(1,3).text()!=='�\n') throw 2;
      if(await new Blob(['\ufeff\ufeffx']).text()!=='\ufeffx') throw 3;
      if(await new Blob([new Uint8Array([0xe2,0x82,65,0xff])]).text()!=='�A�') throw 4;
      if(new File([], 'name').lastModified!==0 || new File([], 'f',{lastModified:-3}).lastModified!==-3 ||
         Object.prototype.toString.call(f)!=='[object File]' ||
         Object.prototype.toString.call(new Blob())!=='[object Blob]') throw 5;
      if(await new Blob(['\r\n',3,null,undefined]).text()!=='\r\n3nullundefined') throw 6;
      for(const value of [NaN,Infinity,-Infinity,-0,2**64]){
        if(!Object.is(new File([],'f',{lastModified:value}).lastModified,0)) throw 7;
      }
      if(new File([],'f',{lastModified:2**63}).lastModified!==-(2**63)) throw 8;
    "#,
        false,
    );
}

#[test]
fn conversion_order_receiver_checks_and_bounds() {
    reads(
        r#"
      const source=new Uint8Array([65]), order=[];
      function *parts(){
        yield source;
        yield {toString(){order.push('part');return 'b'}};
      }
      const f=new File(parts(), {toString(){order.push('name');return 'file'}},{
        get endings(){order.push('endings');return 'transparent'},
        get type(){order.push('type');source[0]=67;return 'X'},
        get lastModified(){order.push('time');return 4}
      });
      if(order.join()!=='part,name,endings,type,time' || await f.text()!=='Cb') throw 1;
      const detached=new Uint8Array([1]);
      detached.buffer.transfer();
      if(new Blob([detached,detached.buffer]).size) throw 2;
      let count=0;
      for(const fail of [()=>new Blob(null),()=>new Blob('abc'),()=>new Blob([Symbol()]),
           ()=>new Blob([],{endings:'bad'}),()=>new File([]),()=>new File(undefined,'name'),
           ()=>new Blob([new ArrayBuffer(4,{maxByteLength:8})]),
           ()=>Blob.prototype.slice.call({}),()=>File.prototype.name]) {
        try{fail()}catch(e){if(e instanceof TypeError)count++}
      }
      if(count!==9) throw 3;
      let failure=Blob.prototype.text.call({});
      if(!(failure instanceof Promise)) throw 4;
      try{await failure;throw 5}catch(e){if(!(e instanceof TypeError))throw e}
      const large=new ArrayBuffer(4*1024*1024);
      try{new Blob([large,'x']);throw 6}catch(e){if(!(e instanceof RangeError))throw e}
    "#,
        false,
    );
}

#[test]
fn snapshots_ignore_shadowed_view_fields_and_changed_prototypes() {
    reads(
        r#"
      const u=new Uint8Array([0,65,0]).subarray(1,2);
      const trap=()=>{throw 1};
      for(const key of ['byteLength','byteOffset','buffer','length'])
        Object.defineProperty(u,key,{get:trap});
      ArrayBuffer.prototype.slice=Uint8Array.prototype.set=WeakMap.prototype.get=trap;
      Reflect.apply=String.prototype.toLowerCase=Date.now=trap;
      const b=new Blob([u,'b'],{type:'TEXT'});
      if(b.type!=='text' || await b.text()!=='Ab' || await b.slice(1).text()!=='b') throw 2;
      Array.prototype[Symbol.iterator]=trap;
      if(new Blob().size || new Blob(undefined).size) throw 3;
    "#,
        true,
    );
}

#[test]
fn decode_across_parts_and_polling_windows() {
    reads(
        r#"
        const prefix='a'.repeat(4095), lead=new Uint8Array([240,159]);
        const b=new Blob([prefix,lead,new Uint8Array([154,128])]);
        if(await b.text()!==prefix+'🚀' || b.size!==4099) throw 1;
        const bad=new Uint8Array(8192).fill(128);
        if(await new Blob([bad]).text()!=='�'.repeat(8192)) throw 2;
        if(await new Blob([prefix,lead,'a']).text()!==prefix+'�a') throw 3;
        "#,
        false,
    );
}

#[test]
fn text_limits_and_expansion() {
    reads(
        r#"
        for(const value of ['x'.repeat((4<<20)+1),'π'.repeat((2<<20)+1)]) {
            try{new Blob([value]);throw 1}catch(e){if(!(e instanceof RangeError)) throw e}
        }
        "#,
        false,
    );
    reads(
        r#"
        function blob(){return new Blob([new Uint8Array(4<<20).fill(128)])}
        const b=blob();
        function discard(){new ArrayBuffer(11<<20)}
        discard();
        const text=await b.text();
        if(text.length!==(4<<20) || text[0]!=='�' || text.at(-1)!=='�') throw 1;
        "#,
        false,
    );
}

#[test]
fn retained_buffers_share_the_page_budget() {
    let mut p = page("", false);
    let src = br#"
      const input = new Uint8Array(1<<20), held=[];
      for(let i=0;i<40;i++) held.push(new Blob([input]));
    "#;
    assert_eq!(
        p.run_script(&mut Clock::default(), src, u64::MAX),
        Err(Termination::OutOfMemory)
    );
}

fn reader(script: &str, tasks: usize, expected: &str) {
    let mut host = Clock::default();
    let mut s = load(
        &format!(
            r#"<body><p id=o></p><script>
        const out=document.getElementById("o"),r=new FileReader();
        {script}
    </script>"#
        ),
        &mut host,
    )
    .unwrap()
    .unwrap();
    assert_eq!(s.errors(), 0);
    for _ in 0..tasks {
        assert!(s.run_due_timer(&mut host).unwrap());
        assert_eq!(s.errors(), 0);
    }
    assert!(!s.run_due_timer(&mut host).unwrap());
    let snapshot = s.snapshot(&Budget::new(4 << 20).unwrap()).unwrap();
    assert_eq!(first(&snapshot, by_id(&snapshot, "o")), expected);
}

#[test]
fn file_reader_queues_events_and_validates_receivers() {
    reader(
        r#"
        if(!(r instanceof EventTarget) || r.EMPTY!==0 || FileReader.LOADING!==1 ||
            FileReader.DONE!==2 || r.readyState || r.result!==null || r.error!==null)throw 1;
        for(const fn of [()=>r.readAsText({}),()=>r.readAsDataURL(),()=>r.abort.call({})]){
            try{fn();throw 2}catch(e){if(!(e instanceof TypeError))throw e}
        }
        r.onloadstart=e=>{
            if(r.readyState!==1 || e.loaded!==0 || e.total!==5 || !e.lengthComputable) throw 3;
            out.textContent+="s";
            queueMicrotask(()=>out.textContent+="m");
        };
        r.addEventListener("progress",e=>{
            if(!e.isTrusted || e.target!==r || e.loaded!==5 || e.total!==5 ||
               !(e instanceof ProgressEvent) || r.result!==null)throw 4;
            out.textContent+="p";
        });
        r.onload=e=>{if(r.readyState!==2 || r.error || e.loaded!==5)throw 5;out.textContent+=r.result};
        r.onloadend=()=>out.textContent+="!";
        r.readAsText(new File(["\ufeffπ"],"f"),"UTF-8");
        if(r.result!==null || r.readyState!==1)throw 6;
        try{r.readAsArrayBuffer(new Blob());throw 7}catch(e){if(e.name!=="InvalidStateError")throw e}
        out.textContent="i";
    "#,
        2,
        "ismpπ!",
    );
}

#[test]
fn file_reader_copies_sources_and_ignores_replaced_methods() {
    reader(
        r#"
        const b=new Blob([new Uint8Array([0,127,128,255])],{type:"IMAGE/PNG"});
        let n=0;
        r.onload=()=>{
            if(n===0){
                const data=new Uint8Array(r.result);
                if(data.join()!=="0,127,128,255")throw 1;
                data[1]=0;r.readAsBinaryString(b);
            }else if(n===1){
                if(r.result!=="\x00\x7f\x80\xff")throw 2;
                r.readAsDataURL(b);
            }else if(n===2){
                out.textContent=r.result;r.readAsDataURL(new Blob());
            }else out.textContent+="|"+r.result;
            n++;
        };
        r.onloadend=()=>out.textContent+="!";
        r.readAsArrayBuffer(b);
        Blob.prototype.arrayBuffer=Blob.prototype.text=()=>{throw 3};
        WeakMap.prototype.get=()=>{throw 4};
    "#,
        8,
        "data:image/png;base64,AH+A/w==|data:application/octet-stream;base64,!",
    );
}

#[test]
fn file_reader_abort_is_synchronous_and_reentrant() {
    reader(
        r#"
        let n=0;
        const b=new Blob(["yes"]);
        r.abort();
        r.onabort=()=>{
            if(r.result!==null || r.readyState!==r.DONE || r.error!==null)throw 1;
            out.textContent+="a";
            if(n++===0)r.readAsText(b);
        };
        r.onloadstart=()=>{out.textContent+="s";if(n===1)r.abort()};
        r.onloadend=()=>{out.textContent+="!";if(n===2){n++;r.readAsText(b)}};
        r.onload=()=>{out.textContent+=r.result;r.abort();if(r.result!==null)throw 2};
        r.readAsText(b);r.abort();
        if(out.textContent!=="a" || r.readyState!==1)throw 3;
    "#,
        3,
        "asa!syes!",
    );
}

#[test]
fn file_reader_polling_windows_preserve_base64_groups() {
    reader(
        r#"
        const bytes=new Uint8Array(4097);bytes.fill(255);
        const blob=new Blob([bytes]);
        let n=0;
        r.onprogress=e=>{if(n===0)r.abort()};
        r.onabort=e=>{
            if(e.lengthComputable || e.loaded || e.total)throw 2;
            n++;r.readAsDataURL(blob);
        };
        r.onload=()=>{
            if(n===1){
                if(r.result!=="data:application/octet-stream;base64,"+"/".repeat(5462)+"8=")throw 1;
                n++;r.readAsBinaryString(blob);
            }else if(n===2 && r.result==="\xff".repeat(4097))out.textContent="ok";
        };
        r.readAsText(blob);
    "#,
        6,
        "ok",
    );
}

#[test]
fn file_reader_progress_constructor_and_conversion_order() {
    reader(
        r#"
        const b=new Blob();
        const source=new ProgressEvent("load",{loaded:3,total:4,lengthComputable:true});
        if(!(source instanceof Event) || source.isTrusted || source.loaded!==3 || source.total!==4)throw 1;
        for(const fn of [()=>new ProgressEvent(),()=>new ProgressEvent("x",1),
            ()=>new ProgressEvent("x",{loaded:Infinity}),()=>new ProgressEvent("x",{total:1n}),
            ()=>r.readAsText(b,Symbol()),()=>FileReader.prototype.readyState,()=>FileReader.prototype.onload]){
            try{fn();throw 2}catch(e){if(!(e instanceof TypeError))throw e}
        }
        let reads=0;
        const ctor=new Proxy(function(){},{get(a,k){if(k==="prototype"){reads++;return null}return a[k]}});
        const event=Reflect.construct(ProgressEvent,["load"],ctor);
        if(reads!==1 || !(event instanceof ProgressEvent) || event.total || event.loaded ||
           event.lengthComputable)throw 3;
        r.onload=e=>{if(e.lengthComputable || e.loaded || e.total)throw 4;out.textContent="ok"};
        try{r.readAsText(b,{toString(){r.readAsArrayBuffer(b);return "utf8"}});throw 5}
        catch(e){if(e.name!=="InvalidStateError")throw e}
    "#,
        2,
        "ok",
    );
}

#[test]
fn file_reader_shares_blob_brand_with_fetch() {
    let mut host = Clock::default();
    let mut s = Session::load_with_fetch(
        r#"<p id=o></p><script>
        fetch("/test").then(r=>r.blob()).then(b=>{
            const reader=new FileReader();
            reader.onload=()=>document.getElementById("o").textContent=reader.result;
            reader.readAsText(b);
        });
    </script>"#,
        &Budget::new(48 << 20).unwrap(),
        EngineOptions {
            hash_key: [8, 9],
            stress: false,
            verify: false,
            print: false,
        },
        &mut host,
        &Budget::new(8 << 20).unwrap(),
    )
    .unwrap()
    .unwrap();
    let req = s.take_fetch().unwrap();
    assert!(s
        .deliver_reply(
            &mut host,
            &req.ticket,
            FetchReply::Response {
                headers: "",
                status: 200,
                url: "https://t.example/test",
                redirected: false,
                body: b"shared",
            }
        )
        .unwrap());
    for _ in 0..2 {
        assert!(s.run_due_timer(&mut host).unwrap());
    }
    assert_eq!(s.errors(), 0);
    let doc = s.snapshot(&Budget::new(4 << 20).unwrap()).unwrap();
    assert_eq!(first(&doc, by_id(&doc, "o")), "shared");
}
