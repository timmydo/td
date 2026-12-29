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
        try{q.getImageData(0,0,0,1);throw 8}catch(e){if(!(e instanceof DOMException&&e.name==="IndexSizeError"))throw e}
        for(const f of [()=>new ImageData(1),()=>q.createImageData(),()=>q.getImageData(0,0,1)]){
            try{f();throw 9}catch(e){if(!(e instanceof TypeError))throw e}
        }
        for(const f of [()=>q.getImageData(0,0,4096,4096),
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
        try{p.putImageData(data,44,46);throw 5}catch(e){if(!(e instanceof DOMException&&e.name==="InvalidStateError"))throw e}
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

fn draw(script: &str) {
    let mut h = Clock {
        canvas: true,
        ..Clock::default()
    };
    let s = load(
        &format!(
            r#"<canvas width=32 height=32></canvas><script>
        const c=document.querySelector("canvas"), p=c.getContext("2d");
        function rgba(x,y) {{return p.getImageData(x,y,1,1).data.join(",")}}
        {script}
    </script>"#
        ),
        &mut h,
    )
    .unwrap()
    .unwrap();
    assert_eq!(s.errors(), 0);
}

#[test]
fn canvas_paths_keep_their_coordinates_through_restore() {
    draw(
        r##"
        p.save();p.translate(3,4);p.scale(2,3);
        p.beginPath();p.rect(0,0,10,8);p.rect(1,1,4,4);p.restore();
        p.fillStyle="red";p.fill("evenodd");
        if(rgba(3,4)!=="255,0,0,255" || rgba(5,7)!=="0,0,0,0" ||
           rgba(22,27)!=="255,0,0,255" || rgba(23,28)!=="0,0,0,0") throw 1;
        p.fillStyle="blue";p.globalAlpha=0.5;p.fill();
        if(rgba(5,7)!=="0,0,255,128" || rgba(3,4)!=="127,0,128,255") throw 2;
        p.beginPath();p.moveTo(2,2);p.lineTo(20,2);p.lineTo(20,20);p.closePath();
        p.globalAlpha=1;p.translate(10,10);p.rotate(Math.PI/2);
        p.fillRect(0,0,3,4);p.clearRect(0,0,2,2);p.fill();
        if(rgba(16,3)!=="0,0,255,255" || rgba(8,10)!=="0,0,0,0" || rgba(6,10)!=="0,0,255,255")throw 3;
        p.resetTransform();p.transform(1,1,0,1,3,4);p.translate(2,3);
        const m=p.getTransform();m.e=0;
        if(p.getTransform().e!==5 || m.f!==9 || m.b!==1)throw 4;
        p.setTransform(m);
        if(p.getTransform().e!==0 || p.getTransform().f!==9)throw 7;
        p.setTransform(1,0,0,1,20,10);p.fillRect(1,1,1,1);
        if(rgba(21,11)!=="0,0,255,255") throw 5;
        c.width=32;p.fill();
        if(rgba(16,3)!=="0,0,0,0" || p.getTransform().e!==0)throw 6;
    "##,
    );
}

#[test]
fn canvas_strokes_use_current_pen_on_existing_path() {
    draw(
        r##"
        p.strokeStyle="red";p.lineWidth=2;p.lineCap="square";p.lineJoin="bevel";p.miterLimit=3;
        p.save();p.strokeStyle="green";p.lineWidth=5;p.lineCap="round";p.miterLimit=9;p.restore();
        p.lineWidth=-1;p.strokeStyle="bad";p.lineJoin="bad";p.lineCap="bad";
        if(p.strokeStyle!=="#ff0000" || p.lineWidth!==2 || p.lineJoin!=="bevel" ||
            p.lineCap!=="square" || p.miterLimit!==3)throw 1;
        p.moveTo(5,8);p.lineTo(12,8);p.scale(2,3);p.stroke();
        if(rgba(3,5)!=="255,0,0,255" || rgba(13,10)!=="255,0,0,255" ||
           rgba(7,11)!=="0,0,0,0")throw 2;
        p.resetTransform();p.strokeRect(19,4,8,8);
        if(rgba(18,4)!=="255,0,0,255" || rgba(20,8)!=="0,0,0,0")throw 3;
        p.beginPath();p.lineTo(2,20);p.lineTo(26,20);
        p.setLineDash([4]);p.lineCap="butt";p.getLineDash()[0]=2;
        p.save();p.setLineDash([]);p.lineDashOffset=8;p.restore();
        if(p.getLineDash().join(",")!=="4,4" || p.lineDashOffset!==0)throw 4;
        p.stroke();
        if(rgba(4,20)!=="255,0,0,255" || rgba(7,20)!=="0,0,0,0")throw 5;
        c.height=32;
        if(p.lineWidth!==1 || p.lineCap!=="butt" || p.getLineDash().length)throw 6;
    "##,
    );
}

#[test]
fn canvas_circular_and_bezier_segments_are_bounded() {
    draw(
        r##"
        p.arc(8,8,5,0,2*Math.PI);p.fill();
        p.beginPath();p.ellipse(22,6,5,2,Math.PI/2,2*Math.PI,0,true);p.fill();
        if(rgba(8,8)!=="0,0,0,255" || rgba(2,8)!=="0,0,0,0" ||
           rgba(22,2)!=="0,0,0,255" || rgba(25,6)!=="0,0,0,0")throw 1;
        p.beginPath();p.moveTo(4,20);p.quadraticCurveTo(16,12,28,20);
        p.bezierCurveTo(28,32,4,32,4,20);p.closePath();p.fill();
        if(rgba(16,17)!=="0,0,0,255" || rgba(16,26)!=="0,0,0,255" ||
           rgba(16,30)!=="0,0,0,0")throw 2;
        p.beginPath();p.moveTo(NaN,4);p.lineTo(25,20);
        try{p.arc(1,1,-1,0,1);throw 3}catch(e){if(!(e instanceof DOMException&&e.name==="IndexSizeError"))throw e}
        for(const fn of [()=>p.fill("bad"),()=>p.lineTo(1),
                ()=>{for(let i=0;i<6000;i++)p.lineTo(i,8)}]) {
            try{fn();throw 3}catch(e){if(!(e instanceof TypeError || e instanceof RangeError))throw e}
        }
        p.beginPath();p.setTransform(0,0,0,0,0,0);p.rect(0,0,20,20);p.stroke();
        if(rgba(0,0)!=="0,0,0,0")throw 4;
    "##,
    );
}

#[test]
fn canvas_path_refusal_leaves_a_clean_snapshot() {
    let mut h = Clock {
        canvas: true,
        ..Clock::default()
    };
    let mut s = load(
        r#"<canvas id=c width=32 height=32></canvas><script>
        const c=document.querySelector("canvas"),p=c.getContext("2d");
        c.onclick=()=>{
            p.beginPath();p.setLineDash([0.125,0.125]);
            for(let i=0;i<160;i++){p.moveTo(0,1+i%30);p.lineTo(32,1+i%30)}
            try{p.stroke();throw 1}catch(e){if(!(e instanceof RangeError))throw e}
            p.beginPath();p.lineTo(1,1);p.lineTo(1e25,32);
            try{p.fill();throw 2}catch(e){if(!(e instanceof RangeError))throw e}
            c.onclick=()=>{p.beginPath();p.rect(2,3,8,4);p.fill()};
        };
        </script>"#,
        &mut h,
    )
    .unwrap()
    .unwrap();
    let doc = s.snapshot(&Budget::new(3 << 20).unwrap()).unwrap();
    let id = by_id(&doc, "c");
    s.click(&mut h, id).unwrap();
    assert_eq!(s.errors(), 0);
    assert!(!s.dirty());
    let first = s.canvas(id).unwrap();
    assert_eq!(first.revision, 0);
    assert!(first.rgba.iter().all(|&n| n == 0));
    s.click(&mut h, id).unwrap();
    assert_eq!(s.errors(), 0);
    assert!(s.dirty());
    assert!(s.canvas(id).unwrap().revision > 0);
}

#[test]
fn canvas_path_and_dashes_stay_private() {
    draw(
        r##"
        p.setLineDash([3,3]);
        Float64Array=()=>{throw 1};Math.cos=()=>{throw 2};Math.tan=()=>{throw 3};
        Array.prototype[Symbol.iterator]=()=>{throw 4};
        p.save();p.arc(8,8,5,0,2*Math.PI);p.fill();p.stroke();p.restore();
        if(rgba(8,8)!=="0,0,0,255" || p.getLineDash()[1]!==3)throw 5;
    "##,
    );
}

#[test]
fn canvas_opposite_whole_turns_and_empty_stroke_rect_do_not_paint() {
    draw(
        r#"
        p.arc(8,8,5,0,2*Math.PI,true);p.fill();
        p.beginPath();p.ellipse(8,8,5,5,0,2*Math.PI,0);p.fill();
        p.lineWidth=6;p.lineCap="round";p.strokeRect(8,8,0,0);
        if(rgba(8,8)!=="0,0,0,0")throw 1;
    "#,
    );
}

#[test]
fn canvas_receiver_checks_precede_conversion_but_observe_resize() {
    draw(
        r#"
        let side=0;
        const getter={get a(){side++},get [Symbol.iterator](){side++},valueOf(){side++},toString(){side++}};
        for(const f of [()=>p.rotate(),()=>p.translate(0),()=>p.scale(1),
            ()=>p.moveTo.call({},NaN,0),()=>p.arc.call({},1,1,1,0,NaN),
            ()=>p.setTransform.call({},getter),()=>p.fill.call({},getter),
            ()=>p.strokeRect.call({},getter,0,1,1),()=>p.setLineDash.call({},getter)]){
            try{f();throw 1}catch(e){if(!(e instanceof TypeError))throw e}
        }
        if(side)throw 2;
        p.fillStyle="red";p.translate(4,4);
        p.rect({valueOf(){c.width=32;return 0}},0,2,2);p.fill();
        if(rgba(0,0)!=="0,0,0,255")throw 3;
    "#,
    );
}

#[test]
fn draw_image_transforms_clips_and_composites_a_canvas() {
    let mut host = Clock {
        canvas: true,
        ..Clock::default()
    };
    let mut s = load(
        r#"<canvas id=a width=2 height=1></canvas><canvas id=b width=4 height=3></canvas><script>
        const a=document.getElementById("a"), b=document.getElementById("b");
        const src=a.getContext("2d"), dst=b.getContext("2d");
        src.fillStyle="red";src.fillRect(0,0,1,1);
        src.fillStyle="blue";src.fillRect(1,0,1,1);
        dst.drawImage(a,0,0,4,1);
        dst.save();
        dst.setTransform(0,1,-1,0,1,1);
        dst.drawImage(a,0,0);
        dst.restore();
        dst.drawImage(a,-1,0,3,1,1,1,3,1);
        dst.globalAlpha=0.5;
        dst.drawImage(a,1,0,1,1,0,0,1,1);
        dst.drawImage(a,4,3,-2,-1);
    </script>"#,
        &mut host,
    )
    .unwrap()
    .unwrap();
    assert_eq!(s.errors(), 0);
    let doc = s.snapshot(&Budget::new(3 << 20).unwrap()).unwrap();
    let out = s.canvas(by_id(&doc, "b")).unwrap();
    assert_eq!(
        out.rgba,
        &[
            127, 0, 128, 255, 255, 0, 0, 255, 0, 0, 255, 255, 0, 0, 255, 255, 255, 0, 0, 255, 0, 0,
            0, 0, 255, 0, 0, 255, 0, 0, 255, 255, 0, 0, 255, 255, 0, 0, 0, 0, 255, 0, 0, 128, 0, 0,
            255, 128,
        ]
    );
}

#[test]
fn draw_image_self_copy_uses_original_pixels_and_rechecks_after_coercion() {
    let mut host = Clock {
        canvas: true,
        ..Clock::default()
    };
    let mut s=load(r#"<canvas id=c width=4 height=1></canvas><canvas id=a width=1 height=1></canvas><script>
      const c=document.getElementById("c"),a=document.getElementById("a");
      const ctx=c.getContext("2d");
      ctx.fillStyle="red";ctx.fillRect(0,0,1,1);
      ctx.fillStyle="blue";ctx.fillRect(1,0,1,1);
      ctx.drawImage(c,1,0);
      a.getContext("2d").fillRect(0,0,1,1);
      ctx.drawImage(a,{valueOf(){a.width=1;return 0;}},0);
      ctx.drawImage(c,Infinity,0);
      ctx.save();ctx.scale(0,1);ctx.drawImage(c,2,0);ctx.restore();
      for(const draw of [()=>ctx.drawImage({},0,0),()=>ctx.drawImage(c,0),()=>ctx.drawImage(c,1e15,0)]) {
        let failed=false;try{draw()}catch(e){failed=e instanceof RangeError || e instanceof TypeError;}
        if(!failed)throw 1;
      }
      c.onclick=()=>ctx.drawImage(c,1,0,1,1,3,0,1,1);
    </script>"#,&mut host).unwrap().unwrap();
    assert_eq!(s.errors(), 0);
    let doc = s.snapshot(&Budget::new(3 << 20).unwrap()).unwrap();
    let id = by_id(&doc, "c");
    let out = s.canvas(id).unwrap();
    assert_eq!(
        out.rgba,
        &[255, 0, 0, 255, 255, 0, 0, 255, 0, 0, 255, 255, 0, 0, 0, 0]
    );
    let version = s.layout_version().unwrap();
    s.click(&mut host, id).unwrap();
    assert_eq!(s.errors(), 0);
    assert!(s.dirty());
    assert_ne!(s.layout_version(), Some(version));
    assert!(s.canvas(id).unwrap().rgba.ends_with(&[255, 0, 0, 255]));
}

#[test]
fn only_a_self_draw_needs_another_budgeted_bitmap() {
    let mut host = Clock {
        canvas: true,
        ..Clock::default()
    };
    let budget = Budget::new(48 << 20).unwrap();
    let mut s = Session::load(
        r#"<canvas id=a width=1024 height=1024></canvas>
      <canvas id=b width=1024 height=1024></canvas><script>
        const a=document.getElementById("a"), b=document.getElementById("b");
        const from=a.getContext("2d"), to=b.getContext("2d");
        from.fillRect(0,0,1,1);
        b.onclick=()=>{
             from.drawImage(a,-2048,0);
             from.drawImage(a,2048,0,1,1,0,0,1,1);
             from.drawImage(a,1023,0,2,1,-1,0,2,1);
             from.drawImage(a,1,1,2,2,0,0,2,2);
             to.drawImage(a,0,0,1,1,0,0,1,1);
        };
        a.onclick=()=>from.drawImage(a,1,0);
      </script>"#,
        &budget,
        EngineOptions {
            hash_key: [21, 22],
            stress: false,
            verify: false,
            print: false,
        },
        &mut host,
    )
    .unwrap()
    .unwrap();
    let doc = s.snapshot(&Budget::new(3 << 20).unwrap()).unwrap();
    let a = by_id(&doc, "a");
    let b = by_id(&doc, "b");
    let _hold = budget
        .charge(budget.limit() - budget.used() - (1 << 20))
        .unwrap();
    s.click(&mut host, b).unwrap();
    assert_eq!(s.errors(), 0);
    assert!(s.canvas(b).unwrap().rgba.starts_with(&[0, 0, 0, 255]));
    assert!(s
        .canvas(a)
        .unwrap()
        .rgba
        .starts_with(&[0, 0, 0, 255, 0, 0, 0, 0]));
    assert_eq!(s.click(&mut host, a), Err(Termination::OutOfMemory));
    assert!(
        s.canvas(a).is_none(),
        "a terminated page cannot publish a bitmap"
    );
}

#[test]
fn draw_image_reads_a_detached_source_and_skips_transparent_updates() {
    let mut host = Clock {
        canvas: true,
        ..Clock::default()
    };
    let mut s = load(
        r#"<canvas id=c width=2 height=1></canvas><script>
        const c=document.getElementById("c"), dest=c.getContext("2d");
        const src=document.createElement("canvas");
        src.width=2;src.height=1;
        const pen=src.getContext("2d");
        pen.fillStyle="blue";pen.fillRect(0,0,1,1);
        dest.drawImage(src,2,1,-2,-1,0,0,2,1);
        for(const size of [0,5000]) {
            src.width=size;
            let caught=false;
            try{dest.drawImage(src,0,0);}catch(e){caught=e instanceof RangeError;}
            if(!caught)throw 1;
        }
        src.width=2;
        c.onclick=()=>{
            dest.drawImage(src,0,0);
            dest.drawImage(c,0,0,0,1);
            dest.drawImage(c,-9,0);
        };
    </script>"#,
        &mut host,
    )
    .unwrap()
    .unwrap();
    assert_eq!(s.errors(), 0);
    let doc = s.snapshot(&Budget::new(3 << 20).unwrap()).unwrap();
    let id = by_id(&doc, "c");
    let revision = s.canvas(id).unwrap().revision;
    s.click(&mut host, id).unwrap();
    assert_eq!(s.errors(), 0);
    assert!(!s.dirty());
    let out = s.canvas(id).unwrap();
    assert_eq!(out.revision, revision);
    assert_eq!(out.rgba, &[0, 0, 255, 255, 0, 0, 0, 0]);
}

#[test]
fn draw_image_downsamples_stripes_consistently_at_exact_boundaries() {
    let mut host = Clock {
        canvas: true,
        ..Clock::default()
    };
    let mut s = load(
        r#"<canvas id=c width=11 height=2></canvas><script>
        const src=document.createElement("canvas");src.width=22;src.height=1;
        const pen=src.getContext("2d");
        pen.fillStyle="red";pen.fillRect(0,0,22,1);
        pen.fillStyle="blue";
        for(let i=1;i<22;i+=2)pen.fillRect(i,0,1,1);
        const dst=document.getElementById("c").getContext("2d");
        dst.drawImage(src,0,0,11,1);
        dst.drawImage(src,-15,0,22,1,0,1,11,1);
    </script>"#,
        &mut host,
    )
    .unwrap()
    .unwrap();
    assert_eq!(s.errors(), 0);
    let doc = s.snapshot(&Budget::new(3 << 20).unwrap()).unwrap();
    let pixels = s.canvas(by_id(&doc, "c")).unwrap().rgba;
    for (index, pixel) in pixels.as_chunks::<4>().0.iter().enumerate() {
        let expected = match index {
            0..11 => [0, 0, 255, 255],
            11..18 => [0; 4],
            _ => [255, 0, 0, 255],
        };
        assert_eq!(*pixel, expected, "pixel {index}");
    }
}

#[test]
fn draw_image_maps_a_transformed_source_boundary_to_the_first_pixel() {
    let mut host = Clock {
        canvas: true,
        ..Clock::default()
    };
    let mut s = load(
        r#"<canvas id=c width=27 height=2></canvas><script>
        const src=document.createElement("canvas");src.width=54;src.height=1;
        src.getContext("2d").fillRect(0,0,1,1);
        const dst=document.getElementById("c").getContext("2d");
        dst.scale(3,1);
        dst.drawImage(src,-13,0,54,1,0,0,9,1);
        dst.setTransform(-3,0,0,1,27,1);
        dst.drawImage(src,-13,0,54,1,0,0,9,1);
    </script>"#,
        &mut host,
    )
    .unwrap()
    .unwrap();
    assert_eq!(s.errors(), 0);
    let doc = s.snapshot(&Budget::new(3 << 20).unwrap()).unwrap();
    let pixels = s.canvas(by_id(&doc, "c")).unwrap().rgba;
    for (index, pixel) in pixels.as_chunks::<4>().0.iter().enumerate() {
        let alpha = if index == 6 || index == 47 { 255 } else { 0 };
        assert_eq!(*pixel, [0, 0, 0, alpha], "pixel {index}");
    }
}

#[test]
fn draw_image_fractional_scale_keeps_ties_and_clipped_samples() {
    let mut host = Clock {
        canvas: true,
        ..Clock::default()
    };
    let mut s = load(
        r#"<canvas id=c width=3 height=3></canvas><script>
        const src=document.createElement("canvas");src.width=6;src.height=1;
        const pen=src.getContext("2d");
        pen.fillRect(0,0,1,1);pen.fillRect(5,0,1,1);
        const dst=document.getElementById("c").getContext("2d");
        dst.scale(1,0.8);
        dst.drawImage(src,0,0,3,1);
        dst.setTransform(1,0,0,0.8,0,1);
        dst.drawImage(src,-5,0,6,1,0,0,3,1);
        dst.setTransform(1,0,0,0.8,0,2);
        dst.drawImage(src,-5.000001,0,6,1,0,0,3,1);
    </script>"#,
        &mut host,
    )
    .unwrap()
    .unwrap();
    assert_eq!(s.errors(), 0);
    let doc = s.snapshot(&Budget::new(3 << 20).unwrap()).unwrap();
    let pixels = s.canvas(by_id(&doc, "c")).unwrap().rgba;
    for (index, pixel) in pixels.as_chunks::<4>().0.iter().enumerate() {
        let alpha = if index == 2 || index == 5 { 255 } else { 0 };
        assert_eq!(*pixel, [0, 0, 0, alpha], "pixel {index}");
    }
}

#[test]
fn draw_image_fractional_crop_never_paints_the_adjacent_pixel() {
    let mut host = Clock {
        canvas: true,
        ..Clock::default()
    };
    let mut s = load(
        r#"<canvas id=c width=3 height=2></canvas><script>
        const src=document.createElement("canvas");src.width=2;src.height=1;
        const pen=src.getContext("2d");
        pen.fillStyle="red";pen.fillRect(0,0,1,1);
        pen.fillStyle="blue";pen.fillRect(1,0,1,1);
        const dst=document.getElementById("c").getContext("2d");
        dst.scale(0.5,0.8);
        dst.drawImage(src,0,0,1,1,3,0,2,1);
        dst.setTransform(1,0,0,1,0,1);
        dst.drawImage(src,1,0,4,1,0.5000000001,0,1,1);
    </script>"#,
        &mut host,
    )
    .unwrap()
    .unwrap();
    assert_eq!(s.errors(), 0);
    let doc = s.snapshot(&Budget::new(3 << 20).unwrap()).unwrap();
    assert_eq!(
        s.canvas(by_id(&doc, "c")).unwrap().rgba,
        &[0, 0, 0, 0, 255, 0, 0, 255, 0, 0, 0, 0, 0, 0, 255, 255, 0, 0, 0, 0, 0, 0, 0, 0]
    );
}

#[test]
fn draw_image_translated_boundary_includes_the_first_sample() {
    let mut host = Clock {
        canvas: true,
        ..Clock::default()
    };
    let mut s = load(
        r#"<canvas id=c width=42 height=1></canvas><script>
        const src=document.createElement("canvas");src.width=1;src.height=1;
        src.getContext("2d").fillRect(0,0,1,1);
        const dst=document.getElementById("c").getContext("2d");
        dst.scale(0.75,0.8);
        dst.drawImage(src,54,0);
    </script>"#,
        &mut host,
    )
    .unwrap()
    .unwrap();
    assert_eq!(s.errors(), 0);
    let doc = s.snapshot(&Budget::new(3 << 20).unwrap()).unwrap();
    assert!(s
        .canvas(by_id(&doc, "c"))
        .unwrap()
        .rgba
        .ends_with(&[0, 0, 0, 0, 0, 0, 0, 255, 0, 0, 0, 0]));
}

#[test]
fn draw_image_wide_crop_clamps_the_inclusive_edge_before_scaling() {
    let mut host = Clock {
        canvas: true,
        ..Clock::default()
    };
    let mut s = load(
        r#"<canvas id=c width=710 height=1></canvas><script>
        const src=document.createElement("canvas");src.width=2;src.height=1;
        const pen=src.getContext("2d");
        pen.fillStyle="red";pen.fillRect(0,0,1,1);
        pen.fillStyle="blue";pen.fillRect(1,0,1,1);
        const dst=document.getElementById("c").getContext("2d");
        dst.scale(0.55,1);
        dst.drawImage(src,1,0,2048,1,1290,0,1,1);
    </script>"#,
        &mut host,
    )
    .unwrap()
    .unwrap();
    assert_eq!(s.errors(), 0);
    let doc = s.snapshot(&Budget::new(3 << 20).unwrap()).unwrap();
    assert!(s
        .canvas(by_id(&doc, "c"))
        .unwrap()
        .rgba
        .ends_with(&[0, 0, 255, 255]));
}
