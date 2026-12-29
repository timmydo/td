use super::*;

#[derive(Default)]
struct Provider {
    draws: Vec<usize>,
    fail: bool,
}

impl Host for Provider {
    fn allow_compile_strings(&self) -> bool {
        false
    }
    fn random_u64(&mut self) -> u64 {
        42
    }
    fn print(&mut self, _: StrView<'_>) {}
    fn wall_time_ms(&mut self) -> i64 {
        0
    }
    fn now(&mut self) -> u64 {
        0
    }
    fn deadline(&self) -> Option<u64> {
        None
    }
    fn cancelled(&self) -> bool {
        false
    }
}

impl PageHost for Provider {
    fn user_agent(&self) -> &'static str {
        "browser/1.2"
    }
    fn fill_random(&mut self, bytes: &mut [u8]) -> bool {
        self.draws.push(bytes.len());
        for (i, byte) in bytes.iter_mut().enumerate() {
            *byte = 0xf0 | (i as u8 & 15);
            if self.fail {
                return false;
            }
        }
        true
    }
}

const ORIGIN: &str = "https://a.example";
const KEY: u64 = 0x4e4156;

fn check(host: &mut Provider, body: &str, worker: Option<&str>, site: bool, https: bool) {
    let origin = if https { ORIGIN } else { "http://a.example" };
    let b = Budget::new(48 << 20).unwrap();
    let mut prepared = Session::prepare_scripts(body, &b, host, false, &format!("{origin}/"))
        .unwrap()
        .unwrap();
    if site {
        prepared.isolate(crate::isolate::Link {
            key: KEY,
            call: super::isolate::relay,
        });
    }
    if let Some(source) = worker {
        assert!(prepared
            .enable_workers(&[WorkerScript {
                url: "https://a.example/w",
                source,
            }])
            .unwrap());
    }
    let options = EngineOptions {
        hash_key: [14, 15],
        stress: false,
        verify: false,
        print: false,
    };
    let mut storage = Storage::new(&Budget::new(16 << 20).unwrap()).unwrap();
    let mut session = storage
        .start(origin, 1, prepared, options, host)
        .unwrap()
        .unwrap();
    for _ in 0..100 {
        if !session.worker_pending() {
            break;
        }
        session.run_worker_slice(&mut storage, host).unwrap();
    }
    assert!(!session.worker_pending());
    let doc = session.snapshot(&Budget::new(2 << 20).unwrap()).unwrap();
    let errors = session.errors();
    drop(session);
    if site {
        super::isolate::release(KEY);
    }
    assert_eq!(first(&doc, by_id(&doc, "out")), "ok", "errors {errors}");
    assert_eq!(errors, 0);
}

const COMMON: &str = r#"
    if(navigator.userAgent!=="browser/1.2" || navigator.language!=="en-US" ||
       navigator.onLine!==true || navigator.languages.join()!=="en-US" ||
       !Object.isFrozen(navigator.languages) || navigator.languages!==navigator.languages ||
       Reflect.set(navigator,"userAgent","fake") || Reflect.set(navigator,"onLine",false))throw 1;
    const b=new Uint8Array(10).fill(1), x=new Uint16Array(b.buffer,2,3);
    if(crypto.getRandomValues(x)!==x || b.join()!=="1,1,240,241,242,243,244,245,1,1")throw 2;
    if(crypto.randomUUID()!=="f0f1f2f3-f4f5-46f7-b8f9-fafbfcfdfeff")throw 3;
"#;

fn page_identity(site: bool) {
    let mut host = Provider::default();
    check(
        &mut host,
        &format!(
            r#"<base href="http://a.example/"><p id=out>waiting</p><script>
            {COMMON}
            if(typeof navigator.credentials.get!=="function")throw 4;
            document.getElementById("out").textContent="ok";
        </script>"#
        ),
        None,
        site,
        true,
    );
    assert_eq!(host.draws, [6, 16]);
}

fn worker_identity(site: bool) {
    let mut host = Provider::default();
    check(
        &mut host,
        r#"<p id=out>waiting</p><script>
            const w=new Worker("/w");
            w.onmessage=e=>document.getElementById("out").textContent=e.data;
        </script>"#,
        Some(&format!(
            r#"
            {COMMON}
            if("credentials" in navigator || "document" in self)throw 4;
            postMessage("ok");
        "#
        )),
        site,
        true,
    );
    assert_eq!(host.draws, [6, 16]);
}

#[test]
fn local_page_gets_identity_and_random_bytes() {
    page_identity(false);
}

#[test]
fn isolated_page_gets_identity_and_random_bytes() {
    page_identity(true);
}

#[test]
fn local_worker_gets_identity_and_random_bytes() {
    worker_identity(false);
}

#[test]
fn isolated_worker_gets_identity_and_random_bytes() {
    worker_identity(true);
}

#[test]
fn https_base_cannot_grant_http_page_uuid() {
    check(
        &mut Provider::default(),
        r#"
        <base href="https://a.example/"><p id=out>waiting</p><script>
        if("randomUUID" in crypto || crypto.getRandomValues(new Uint8Array(1))[0]!==240)throw 1;
        document.getElementById("out").textContent="ok";
        </script>"#,
        None,
        false,
        false,
    );
}

#[test]
fn random_values_check_byte_limits_and_genuine_integer_views() {
    for site in [false, true] {
        let mut host = Provider::default();
        check(
            &mut host,
            r#"<p id=out>waiting</p><script>
            function refused(call, name) {
                try {call()} catch(e) {
                    if(e.name===name && (name==="TypeError"?e instanceof TypeError:e instanceof DOMException))return;
                }
                throw name;
            }
            for(const ctor of [Uint8Array,Int8Array,Uint8ClampedArray,Int16Array,Uint16Array,
                               Int32Array,Uint32Array,BigInt64Array,BigUint64Array]){
                const x=new ctor(1);
                if(crypto.getRandomValues(x)!==x||new Uint8Array(x.buffer)[0]!==240)throw 1;
            }
            const empty=new Uint8Array(0);
            if(crypto.getRandomValues(empty)!==empty)throw 2;
            const full=new Uint32Array(16384);
            if(crypto.getRandomValues(full)!==full || new Uint8Array(full.buffer)[65535]!==255)throw 3;
            for(const x of [new Uint8Array(65537),new BigInt64Array(8193)]){
                refused(()=>crypto.getRandomValues(x),"QuotaExceededError");
                if(new Uint8Array(x.buffer)[0])throw 4;
            }
            const fake=new Float32Array(4);
            Object.defineProperty(fake,Symbol.toStringTag,{value:"Uint8Array"});
            for(const x of [fake,new Float64Array(4),new DataView(new ArrayBuffer(4))])
                refused(()=>crypto.getRandomValues(x),"TypeMismatchError");
            const gone=new Uint8Array(4);
            const frozen=new Uint8Array(gone.buffer.transferToImmutable());
            for(const x of [null,{},new ArrayBuffer(2),Object.create(Uint8Array.prototype),
                           new Proxy(empty,{}),gone,frozen,new Uint8Array(new ArrayBuffer(2,{maxByteLength:4}))])
                refused(()=>crypto.getRandomValues(x),"TypeError");
            refused(()=>crypto.getRandomValues.call({},empty),"TypeError");
            refused(()=>crypto.randomUUID.call({}),"TypeError");
            document.getElementById("out").textContent="ok";
        </script>"#,
            None,
            site,
            true,
        );
        assert_eq!(host.draws, [1, 1, 1, 2, 2, 4, 4, 8, 8, 65536]);
    }
}

#[test]
fn random_values_ignore_author_properties_and_overrides() {
    let mut host = Provider::default();
    check(
        &mut host,
        r#"<p id=out>waiting</p><script>
        const b=new Uint8Array(6), x=b.subarray(1,4);
        function fail(){throw 1}
        for (const name of ["byteLength","byteOffset","buffer","constructor","set",Symbol.toStringTag])
            Object.defineProperty(x,name,{get:fail});
        Uint8Array.prototype.set=ArrayBuffer.isView=Uint8Array=Reflect.apply=fail;
        if(crypto.getRandomValues(x)!==x||b.join()!=="0,240,241,242,0,0")throw 2;
        if(crypto.randomUUID()!=="f0f1f2f3-f4f5-46f7-b8f9-fafbfcfdfeff")throw 3;
        document.getElementById("out").textContent="ok";
    </script>"#,
        None,
        true,
        true,
    );
    assert_eq!(host.draws, [3, 16]);
}

#[test]
fn provider_failure_publishes_no_bytes_and_never_falls_back() {
    for site in [false, true] {
        let mut host = Provider {
            fail: true,
            ..Default::default()
        };
        check(
            &mut host,
            r#"<p id=out>waiting</p><script>
            const x=new Uint8Array([1,2,3]);
            for(const run of [()=>crypto.getRandomValues(x),()=>crypto.randomUUID()]){
                try{run();throw 1}catch(e){if(!(e instanceof DOMException)||e.name!=="OperationError")throw e}
            }
            if(x.join()!=="1,2,3")throw 2;
            document.getElementById("out").textContent="ok";
        </script>"#,
            None,
            site,
            true,
        );
        assert_eq!(host.draws, [3, 16]);
    }
}

#[test]
fn embedder_without_random_provider_refuses_nonempty_draws() {
    let mut p = page("", false);
    run(
        &mut p,
        r#"
        if(navigator.userAgent!=="" || "randomUUID" in crypto)throw 1;
        const x=new Uint8Array([4]);
        try{crypto.getRandomValues(x);throw 2}catch(e){
            if(!(e instanceof DOMException)||e.name!=="OperationError"||x[0]!==4)throw e;
        }
    "#,
    );
}

#[test]
fn isolated_site_cannot_forge_the_random_byte_count() {
    let mut host = Provider::default();
    let mut page = Session::prepare_scripts(
        r#"<body><script>document.body.getAttribute("probe")</script>"#,
        &Budget::new(48 << 20).unwrap(),
        &mut host,
        false,
        "https://a.example/",
    )
    .unwrap()
    .unwrap();
    page.isolate(crate::isolate::Link {
        key: KEY,
        call: |key, msg, service| {
            super::isolate::relay(key, msg, &mut |request, out| {
                if request.ends_with(b"\x02\x05\0\0\0probe") {
                    for n in [-1., 0.5, 65537., f64::INFINITY, f64::NAN, 2.] {
                        let mut forged = b"B\x01\x02\x02\x0b\0\0\0randomBytes\x01".to_vec();
                        forged.extend_from_slice(&n.to_le_bytes());
                        service(&forged, out)?;
                        // Version 1 returns an ArrayBuffer or a RangeError.
                        assert_eq!(out.get(6).copied(), Some(if n == 2. { 7 } else { 9 }));
                    }
                }
                service(request, out)
            })
        },
    });
    let session = page
        .start(
            EngineOptions {
                hash_key: [14, 15],
                stress: false,
                verify: false,
                print: false,
            },
            &mut host,
        )
        .unwrap();
    drop(session);
    super::isolate::release(KEY);
    assert_eq!(host.draws, [2]);
}
