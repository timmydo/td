use super::*;

#[test]
fn canvas_bitmap_edits_publish_independently_of_attributes() {
    let mut host = Clock {
        canvas: true,
        ..Clock::default()
    };
    let mut s = load(
        r##"<canvas id=c width=3 height=2></canvas><script>
        const c=document.getElementById("c"), p=c.getContext("2d");
        if(!(c instanceof HTMLCanvasElement) || !(p instanceof CanvasRenderingContext2D) ||
            p.canvas!==c || p!==c.getContext("2d") || c.getContext("webgl") ||
            c.width!==3 || c.height!==2) throw 1;
        p.fillStyle="red";
        if(p.fillStyle!=="#ff0000") throw 2;
        p.fillRect(-1,0,3,2);
        p.save();p.translate(1,0);p.globalAlpha=0.5;
        p.fillStyle="#0000ff";
        p.fillRect(0,0,3,1);
        p.restore();p.clearRect(0,1,1,1);
        const a=p.getImageData(-1,0,3,1);
        if(!(a instanceof ImageData) || !(a.data instanceof Uint8ClampedArray) ||
           a.width!==3 || a.height!==1 || a.data[3]!==0 || a.data[4]!==255 ||
           a.data[8]!==127 || a.data[10]!==128 || a.data[11]!==255)throw 3;
        c.onclick=()=>{
            const data=p.createImageData(1,1);
            data.data.set([1,2,3,4]);p.putImageData(data,0,0);
            data.data[0]=42;
        };
    </script>"##,
        &mut host,
    )
    .unwrap()
    .unwrap();
    assert_eq!(s.errors(), 0);
    let memory = Budget::new(3 << 20).unwrap();
    let doc = s.snapshot(&memory).unwrap();
    let id = by_id(&doc, "c");
    let image = s.canvas(id).unwrap();
    assert_eq!((image.width, image.height), (3, 2));
    assert_eq!(
        image.rgba,
        &[
            255, 0, 0, 255, 127, 0, 128, 255, 0, 0, 255, 128, 0, 0, 0, 0, 255, 0, 0, 255, 0, 0, 0,
            0
        ]
    );
    let revision = image.revision;
    let version = s.layout_version().unwrap();
    assert!(!s.dirty());
    s.click(&mut host, id).unwrap();
    assert_eq!(s.errors(), 0);
    assert!(s.dirty());
    assert_ne!(s.layout_version(), Some(version));
    let after = s.canvas(id).unwrap();
    assert!(after.revision > revision);
    assert!(after.rgba.starts_with(&[1, 2, 3, 4]));
    assert!(s.snapshot(&Budget::new(128).unwrap()).is_err());
    assert!(s.dirty());
    s.snapshot_over(&memory, Some(&doc)).unwrap();
    assert!(!s.dirty());
}

#[test]
fn canvas_is_opt_in_and_resizing_resets_the_same_context() {
    let mut p = page("<canvas></canvas>", false);
    run(&mut p,"if('getContext' in document.querySelector('canvas') || 'HTMLCanvasElement' in window)throw 1;");
    let mut h = Clock {
        canvas: true,
        ..Clock::default()
    };
    let s=load(r##"<canvas></canvas><script>
        const c=document.createElement('canvas'), p=c.getContext("2d");
        if(c.width!==300 || c.height!==150)throw 1;
        p.fillStyle="blue";p.fillRect(0,0,1,1);c.width=300;
        if(p!==c.getContext("2d") || p.fillStyle!=="#000000" ||
           p.getImageData(0,0,1,1).data[3]!==0)throw 2;
        c.setAttribute("HEIGHT","12");
        if(c.height!==12)throw 3;
        c.removeAttribute("height");if(c.height!==150)throw 4;
        c.width=4097;
        if(c.getContext("2d")!==null)throw 5;
        c.width=10;c.height=5;
        const q=c.getContext("2d");
        q.fillStyle="green";q.fillStyle="bad";
        if(q.fillStyle!=="#008000")throw 6;
        q.fillRect(3,3,-2,-2);
        if(q.getImageData(1,1,1,1).data[1]!==128)throw 7;
        for(const f of [()=>q.getImageData(0,0,0,1),()=>q.getImageData(0,0,4096,4096),
            ()=>q.putImageData({},0,0),()=>q.fillRect.call({},0,0,1,1)]){
            try{f();throw 8}catch(e){if(!(e instanceof TypeError || e instanceof RangeError))throw e}
        }
    </script>"##,&mut h).unwrap().unwrap();
    assert_eq!(s.errors(), 0);
}

#[test]
fn canvas_clips_edges_and_validates_pixel_buffers() {
    let mut h = Clock {
        canvas: true,
        ..Clock::default()
    };
    let s = load(
        r##"<canvas width=10 height=2></canvas><script>
        const c=document.querySelector("canvas"), p=c.getContext("2d");
        p.fillRect(-3e9,0,3e9+5,2);
        const a=p.getImageData(0,0,10,1).data;
        if(a[19]!==255 || a[23]!==0)throw 1;
        p.clearRect(-1e10,-1e10,2e10,2e10);
        p.fillRect(3e9,0,-3e9+5,2);
        const b=p.getImageData(0,0,10,1).data;
        if(b[19]!==0 || b[23]!==255)throw 2;
        for(const value of ["(".repeat(100),"\u00a0red","\ufeffred","\vred","x".repeat(257)])
            p.fillStyle=value;
        if(p.fillStyle!=="#000000")throw 3;
        const buf=new ArrayBuffer(4,{maxByteLength:10});
        try{new ImageData(new Uint8ClampedArray(buf),1);throw 4}
        catch(e){if(!(e instanceof TypeError))throw e}
        const src=new Uint8ClampedArray([10,20,30,40]);
        const data=new ImageData(src,1);
        src.buffer.transfer();
        try{p.putImageData(data,44,46);throw 5}catch(e){if(!(e instanceof TypeError))throw e}
        for(let i=0;i<64;i++)p.save();
        try{p.save();throw 6}catch(e){if(!(e instanceof RangeError))throw e}
        c.width=4097;
        if(p.canvas!==c || c.getContext("2d")!==null)throw 7;
    </script>"##,
        &mut h,
    )
    .unwrap()
    .unwrap();
    assert_eq!(s.errors(), 0);
}

#[test]
fn detached_bitmap_bytes_trigger_collection_without_repainting() {
    let mut h = Clock {
        canvas: true,
        ..Clock::default()
    };
    let mut s = load(
        r#"<body><script>
        setTimeout(()=>{
            const c=document.createElement("canvas");
            c.width=c.height=384;
            c.getContext("2d").fillRect(0,0,1,1);
        },0);
    </script>"#,
        &mut h,
    )
    .unwrap()
    .unwrap();
    s.snapshot(&Budget::new(3 << 20).unwrap()).unwrap();
    let count = s
        .snapshot(&Budget::new(3 << 20).unwrap())
        .unwrap()
        .nodes()
        .count();
    assert!(s.run_due_timer(&mut h).unwrap());
    assert_eq!(s.errors(), 0);
    assert!(!s.dirty());
    assert_eq!(
        s.snapshot(&Budget::new(3 << 20).unwrap())
            .unwrap()
            .nodes()
            .count(),
        count
    );
}
