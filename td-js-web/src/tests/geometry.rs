use super::*;

#[test]
fn svg_label_boxes_use_local_units_and_fresh_text_without_html_layout() {
    let mut h = Layout::default();
    let s=start(&mut h,r##"<svg width="120" height="40">
        <text id="label" x="60" y="20" font-size="16" text-anchor="middle" transform="scale(3)"> Dec   7 </text>
        <rect id="bar" x="4.5" y="8" width="11" height="25" rx="1"/>
        </svg><script>
        const label=document.getElementById("label"), bar=document.getElementById("bar");
        const box=label.getBBox();
        if(!(box instanceof DOMRect) || box.x!==40 || box.y!==7 || box.width!==40 || box.height!==16)throw 1;
        box.width=11;
        if(label.getBBox().width!==40 || label.getComputedTextLength()!==40)throw 2;
        label.textContent="123";
        label.setAttribute("text-anchor","end");
        label.setAttribute("style","font-size:12px");
        if(label.getBBox().x!==42 || label.getBBox().width!==18 || label.getBBox().height!==12)throw 3;
        const rect=bar.getBBox();
        if(rect.x!==4.5 || rect.y!==8 || rect.width!==11 || rect.height!==25)throw 4;
        let bad=false;
        try{label.getBBox.call(document.body)}catch(e){bad=e instanceof TypeError}
        if(!bad || "getBBox" in document.body || "getComputedTextLength" in bar)throw 5;
        const item=document.createElementNS("http://www.w3.org/2000/svg","text");
        item.textContent="abc";
        if(item.getBBox().width!==24)throw 6;
        </script>"##).unwrap();
    assert_eq!(s.errors(), 0);
    assert!(h.versions.is_empty());
}

#[test]
fn svg_text_counts_scalars_and_collapses_across_spans() {
    let mut h = Layout::default();
    let s = start(&mut h, r#"<svg>
        <text id="t" x="45" dx="-1" y="13" dy="2" style="font-size:50%!important; font-size:30px; text-anchor:end"> É <tspan> 🕛<tspan>  3 </tspan></tspan><title>hidden</title> </text>
        <ellipse id="e" cx="7" cy="4" rx="3"/>
        <line id="l" x1="5" y1="7" x2="-2" y2="7"/>
        <circle id="c" cy="3" r="7"/>
        <g id="g"/>
        </svg><script>
        const get=id=>document.getElementById(id);
        function box(id,x,y,w,h) {
            let b=get(id).getBBox();
            if(b.x!==x || b.y!==y || b.width!==w || b.height!==h)throw id;
        }
        if(!(get("t") instanceof SVGTextContentElement)||!(get("c") instanceof SVGGeometryElement))throw 1;
        box("t",24,8.5,20,8);
        box("e",4,1,6,6);
        box("l",-2,7,7,0);
        box("c",-7,-4,14,14);
        get("t").textContent=" ";
        box("t",0,0,0,0);
        let bad=0;
        try{get("t").getComputedTextLength.call(get("e"))}catch(e){if(e instanceof TypeError)bad++}
        try{get("t").getBBox.call(get("g"))}catch(e){if(e instanceof TypeError)bad++}
        if(bad!==2)throw 2;
        </script>"#).unwrap();
    assert_eq!(s.errors(), 0);
    assert!(h.versions.is_empty());
}

#[test]
fn svg_measurement_limits_can_be_caught_without_laying_out_the_page() {
    let mut h = Layout::default();
    let page = format!(
        r#"<svg><text id="long">{}</text>
         <text id="deep" style="font-size:{}1px{}">ok</text></svg>"#,
        "a".repeat(td_svg::MAX_BOUNDS_WORK as usize),
        "calc(".repeat(td_css::MAX_NESTING + 1),
        ")".repeat(td_css::MAX_NESTING + 1)
    );
    let s = start(
        &mut h,
        &(page
            + r#"<script>
        for (const id of ["long","deep"]) {
            const t=document.getElementById(id);
            let caught=0;
            try{t.getBBox()}catch(e){if(e instanceof RangeError)caught++}
            try{t.getComputedTextLength()}catch(e){if(e instanceof RangeError)caught++}
            if(caught!==2)throw id;
            t.removeAttribute("style");
            t.textContent="ok";
            if(t.getComputedTextLength()!==16)throw 3;
        }
        </script>"#),
    )
    .unwrap();
    assert_eq!(s.errors(), 0);
    assert!(h.versions.is_empty());
}

#[test]
fn svg_measurements_require_host_geometry() {
    let mut h = Layout {
        disable_geometry: true,
        ..Layout::default()
    };
    let s = start(
        &mut h,
        r#"<svg><text id="t">x</text></svg><script>
        const label=document.getElementById("t");
        if("getBBox" in label || "getComputedTextLength" in label)throw 1;
        </script>"#,
    )
    .unwrap();
    assert_eq!(s.errors(), 0);
}

#[test]
fn variable_sizes_measure_and_follow_the_outer_svg() {
    let mut h = Layout::default();
    let s = start(
        &mut h,
        r#"<svg id="chart" style="--tick:.75rem"><g>
        <text id="label" font-size="var(--fallback,10)">1234</text></g></svg>
        <svg id="next" style="--tick:10px"></svg><script>
        const label=document.getElementById("label"), chart=document.getElementById("chart");
        const style=getComputedStyle(label);
        function check(n){
            const b=label.getBBox();
            if(style.fontSize!==n+"px" || b.width!==n*2 || b.height!==n ||
               label.getComputedTextLength()!==b.width) throw n;
        }
        check(10);
        label.style.fontSize="var(--tick, 6px)";
        check(12);
        chart.style.setProperty("--tick","14px");
        check(14);
        document.getElementById("next").appendChild(label);
        check(10);
        label.remove();
        if(label.getBBox().height!==6 || label.getComputedTextLength()!==12 ||
           style.fontSize!=="")throw 1;
        </script>"#,
    )
    .unwrap();
    assert_eq!(s.errors(), 0);
}

#[test]
fn literal_label_sizes_need_no_page_style() {
    let mut h = Layout {
        fail: true,
        ..Layout::default()
    };
    let s = start(
        &mut h,
        r#"<svg><text id="lit" style="font-size:12px">a</text></svg>
    <script>if(document.getElementById("lit").getBBox().height!==12)throw 1;</script>"#,
    )
    .unwrap();
    assert_eq!(s.errors(), 0);
}

#[test]
fn svg_font_size_is_live_on_attached_text_without_a_retained_style() {
    let mut h = Layout::default();
    let s=start(&mut h,r#"<svg id="chart"><text id="label" font-size="12">tick</text></svg><script>
    const label=document.getElementById("label"), chart=document.getElementById("chart");
    const style=getComputedStyle(label);
    if(style.fontSize!=="12px" || style.getPropertyValue("FONT-SIZE")!=="12px")throw 1;
    if(style.length!==1 || style.item(0)!=="font-size" || style[0]!=="font-size" || style.item(1)!=="" || style.width!=="")throw 2;
    label.style.fontSize="0.7em";
    if(style.fontSize!=="11.2px")throw 3;
    label.textContent="";
    if(style.fontSize!=="11.2px")throw 4;
    label.remove();
    if(style.length!==0 || style.fontSize!=="")throw 5;
    label.removeAttribute("font-size");
    label.removeAttribute("style");
    chart.appendChild(label);
    if(style.fontSize!=="16px")throw 6;
    </script>"#).unwrap();
    assert_eq!(s.errors(), 0);
}

#[derive(Default)]
struct Layout {
    viewport: Option<td_css::conditions::Environment>,
    fractional: Option<f64>,
    style: Option<td_css::ComputedStyle>,
    versions: Vec<LayoutVersion>,
    fail: bool,
    disable_geometry: bool,
}
impl Host for Layout {
    fn allow_compile_strings(&self) -> bool {
        false
    }
    fn random_u64(&mut self) -> u64 {
        5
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
impl PageHost for Layout {
    fn has_computed_style(&self) -> bool {
        true
    }
    fn computed_style(
        &mut self,
        view: LayoutSource<'_>,
        node: NodeId,
        call: &mut td_js::Binding<'_>,
    ) -> Result<Option<ResolvedStyle<'_>>, Termination> {
        if self.fail {
            return Err(Termination::Deadline);
        }
        call.charge(10);
        let doc = view
            .snapshot_over(&Budget::new(2 << 20).unwrap(), None)
            .unwrap();
        let tree = td_dom::HtmlTree::new(&doc).unwrap();
        let Some(element) = tree.element(node) else {
            return Ok(None);
        };
        let set = td_css::StyleSet::new(&[(
            td_css::Origin::Author,
            "#x { color: red; --Key: 5px; gap: 7px 9px; } .big {font-size:20px}",
        )])
        .unwrap();
        let inline = doc
            .node(node)
            .unwrap()
            .element()
            .unwrap()
            .attribute("style")
            .unwrap_or("");
        let computed = set.compute(&element, None, 16.0, inline).unwrap();
        if matches!(
            computed.get(td_css::Property::Display),
            Some(td_css::ComputedValue::Keyword("none"))
        ) {
            // Like td-web, a suppressed box retains no style.
            return Ok(None);
        }
        Ok(Some(ResolvedStyle {
            style: self.style.insert(computed),
            size: Some((12.5, 7.5)),
            padding: Some([0., 1., 2., 3.]),
            margin: Some([-1., 0., 4., 7.]),
        }))
    }

    fn has_geometry(&self) -> bool {
        !self.disable_geometry
    }
    fn viewport(&self) -> Option<td_css::conditions::Environment> {
        self.viewport
    }
    fn geometry(
        &mut self,
        view: LayoutSource<'_>,
        node: NodeId,
        call: &mut td_js::Binding<'_>,
    ) -> Result<Geometry, Termination> {
        call.charge(5);
        if self.fail {
            return Err(Termination::Deadline);
        }
        self.versions.push(view.version().unwrap());
        if let Some(x) = self.fractional {
            return Ok(Geometry {
                x,
                width: 30.1,
                height: 10.,
                viewport_width: 200.,
                viewport_height: 100.,
                visible: Some([x, 0., x + 30.1, 10.]),
                ..Geometry::default()
            });
        }
        let doc = view
            .snapshot_over(&Budget::new(2 << 20).unwrap(), None)
            .unwrap();
        let e = doc.node(node).unwrap().element().unwrap();
        let width = if e.attribute("class") == Some("large") {
            41.75
        } else {
            11.25
        };
        let height = match view.control(node) {
            Some(Control::Text("edited")) => 33.0,
            _ => 9.0,
        };
        Ok(Geometry {
            x: -2.0,
            y: 3.5,
            width,
            height,
            client_width: width - 1.0,
            client_height: height - 1.0,
            content_x: 1.0,
            content_y: 1.0,
            content_width: width - 3.0,
            content_height: height - 3.0,
            viewport_width: 15.0,
            viewport_height: 50.0,
            visible: Some([-2., 3.5, width - 2., height + 3.5]),
            ..Geometry::default()
        })
    }
}
fn start(layout: &mut Layout, script: &str) -> Result<StoredSession, Termination> {
    Ok(with_storage(layout, script)?.1)
}

fn with_storage(
    layout: &mut Layout,
    script: &str,
) -> Result<(Storage, StoredSession), Termination> {
    let b = Budget::new(32 << 20).unwrap();
    let mut s = Storage::new(&b).unwrap();
    let session = s
        .load(
            "https://example.test",
            3,
            script,
            &b,
            EngineOptions {
                hash_key: [7, 9],
                stress: false,
                print: false,
                verify: true,
            },
            layout,
        )?
        .unwrap();
    Ok((s, session))
}

#[test]
fn observer_delivery_batches_samples_before_callbacks_and_tracks_crossings() {
    let mut h = Layout::default();
    let (mut storage, mut session) = with_storage(
        &mut h,
        r#"<input id=x><script>
        const x=document.getElementById('x');
        let count=0;
        const ro=new ResizeObserver(function(entries,o){
            if(this!==ro||o!==ro||entries.length!==1)throw 1;
            const e=entries[0];
            if(e.target!==x || !(e instanceof ResizeObserverEntry) ||
                !(e.contentRect instanceof DOMRectReadOnly) ||
                !(e.borderBoxSize[0] instanceof ResizeObserverSize)) throw 2;
            if(!count++){
                if(e.contentBoxSize[0].inlineSize!==8.25||e.borderBoxSize[0].blockSize!==9)throw 3;
                x.className='large';
            }else{
                if(e.contentRect.width!==38.75)throw 4;
                o.unobserve(x);
            }
        });
        ro.observe(x);ro.observe(x);
        const io=new IntersectionObserver(function([e],o){
            if(this!==io || o!==io || !(e instanceof IntersectionObserverEntry) ||
               !e.isIntersecting || e.target!==x || o.takeRecords().length) throw 5;
            if(count===1){
                if(e.boundingClientRect.width!==11.25 || e.intersectionRect.width!==9.25 ||
                    !(e.intersectionRatio>.5))throw 6;
            }else{
                if(count!==2 || e.intersectionRect.width!==15 || !(e.intersectionRatio<.5))throw 7;
                o.disconnect();
            }
        },{threshold:[1,.5,0]});
        io.observe(x);
        if(io.thresholds[1]!==.5 || io.rootMargin!=="0px 0px 0px 0px") throw 8;
        Map.prototype.forEach=Object.freeze=()=>{throw 9};
        </script>"#,
    )
    .unwrap();
    assert_eq!(session.errors(), 0);
    assert_eq!(session.observations(), Some(true));
    assert!(h.versions.is_empty());
    session.run_observers(&mut storage, &mut h).unwrap();
    assert_eq!(session.errors(), 0);
    assert_eq!(session.observations(), Some(false));
    assert_eq!(h.versions.len(), 2);
    assert_eq!(h.versions.first(), h.versions.last());
    session.run_observers(&mut storage, &mut h).unwrap();
    assert_eq!(session.errors(), 0);
    assert_eq!(session.observations(), None);
    assert_eq!(session.next_timer_ms(), None);
}

#[test]
fn stable_samples_are_quiet_and_failed_geometry_stops_delivery() {
    let mut h = Layout::default();
    let (mut storage, mut session) = with_storage(
        &mut h,
        r#"<input id=x><script>
        const x=document.getElementById('x');
        let count=0;
        const cb=()=>{if(++count>2)throw 1};
        for(const test of [
            ()=>new IntersectionObserver(cb,{threshold:-1}),
            ()=>new IntersectionObserver(cb,{rootMargin:"5em"}),
            ()=>new IntersectionObserver(cb,{root:x}),
            ()=>new ResizeObserver(cb).observe(x,{box:"bogus"}),
            ()=>new ResizeObserver(cb).observe(document)
        ]) {
            let bad=false;try{test()}catch(e){bad=true}
            if(!bad)throw 2;
        }
        new ResizeObserver(cb).observe(x,{box:"border-box"});
        const io=new IntersectionObserver(cb,{rootMargin:"2px 5% -1px"});
        if(io.rootMargin!=="2px 5% -1px 5%")throw 3;
        io.observe(x);
        </script>"#,
    )
    .unwrap();
    for _ in 0..2 {
        session.run_observers(&mut storage, &mut h).unwrap();
        assert_eq!(session.errors(), 0);
        assert_eq!(session.observations(), Some(false));
    }
    assert_eq!(h.versions.len(), 4);
    h.fail = true;
    assert!(matches!(
        session.run_observers(&mut storage, &mut h),
        Err(Termination::Deadline)
    ));
}

#[test]
fn a_fully_visible_fractional_target_stays_at_threshold_one() {
    let mut h = Layout::default();
    let (mut storage,mut session)=with_storage(&mut h,r#"<input id=x><script>
        let deliveries=0;
        new IntersectionObserver(([e])=>{
            if(++deliveries!==1 || e.intersectionRatio!==1 || e.intersectionRect.width!==30.1)throw 1;
        },{rootMargin:"300000px",threshold:1}).observe(document.getElementById('x'));
        </script>"#).unwrap();
    for x in [0., 100., 262144.] {
        h.fractional = Some(x);
        session.run_observers(&mut storage, &mut h).unwrap();
        assert_eq!(session.errors(), 0);
    }
    assert_eq!(h.versions.len(), 3);
}

#[test]
fn element_scroll_rechecks_geometry_and_refuses_private_targets() {
    let mut host = Layout::default();
    let (mut store, mut session) = with_storage(
        &mut host,
        r#"<div id=q></div><textarea id=m></textarea><select id=s></select><input type=password id=p>
        <script>
        const q=document.getElementById('q');
        document.addEventListener('scroll',e=>{
            if(e.target!==q) throw 1;
            for(const method of ['scrollTo','scrollBy']){
                let refused=false;
                try{q[method](0,50)}catch(e){refused=e instanceof TypeError}
                if(!refused)throw 2;
            }
            q.textContent='checked';
        },true);
        </script>"#,
    ).unwrap();
    let memory = Budget::new(4 << 20).unwrap();
    let doc = session.snapshot(&memory).unwrap();
    host.disable_geometry = true;
    for name in ["p", "s", "m", "q"] {
        session
            .ui_event(
                &mut store,
                &mut host,
                by_id(&doc, name),
                UiKind::Scroll,
                UiEvent::default(),
            )
            .unwrap();
    }
    assert!(session.take_window_requests().scroll.is_none());
    assert_eq!(session.errors(), 0);
    assert_eq!(
        first(&session.snapshot(&memory).unwrap(), by_id(&doc, "q")),
        "checked"
    );
}

#[test]
fn element_scroll_uses_the_host_and_checks_its_receiver() {
    let mut host = Layout::default();
    let s = start(
        &mut host,
        r#"<div id=q></div><script>
        const q=document.getElementById('q');
        if(q.scrollWidth!==10||q.scrollHeight!==8||q.scrollTop!==0||q.scrollLeft!==0) throw 1;
        if(q.scroll!==q.scrollTo||q.scrollTo({top:4})!==undefined)throw 2;
        if(q.scrollTop!==0) throw 3;
        for(const action of [()=>q.scrollTo.call({},1,2),()=>q.scrollBy(3),
            ()=>q.scrollTo({behavior:'bad'}),
            ()=>Object.getOwnPropertyDescriptor(Element.prototype,'scrollLeft').set.call({},3)]){
            let bad=false;
            try{action()}catch(e){bad=e instanceof TypeError}
            if(!bad)throw 4;
        }
    </script>"#,
    )
    .unwrap();
    assert_eq!(s.errors(), 0);
}

#[test]
fn synchronous_measurements_observe_edits_without_publishing() {
    let mut h = Layout::default();
    let mut session=start(&mut h,r#"<input id=x><script>
        const n=document.getElementById('x');
        const rect=n.getBoundingClientRect();
        if(!(rect instanceof DOMRect) || rect.left!==-2 || rect.right!==9.25 ||
            rect.top!==3.5 || rect.bottom!==12.5 || n.offsetWidth!==11) throw 1;
        n.setAttribute("class","large");
        if(n.offsetWidth!==42 || n.clientWidth!==41 || rect.width!==11.25) throw 2;
        n.value="edited";
        if(n.offsetHeight!==33 || n.clientHeight!==32) throw 3;
        try {n.getBoundingClientRect.call({}); throw 4} catch(e) {if(!(e instanceof TypeError)) throw e}
        const r=new DOMRect(5,4,-3,-2);
        if(r.toJSON().left!==2 || r.top!==2 || r.bottom!==4 || r.right!==5) throw 5;
        r.width=10;
        if(r.right!==15) throw 6;
        Math.round=()=>-1;
        if(n.offsetWidth!==42) throw 7;
    </script>"#).unwrap();
    assert_eq!(session.errors(), 0);
    assert!(session.dirty());
    let [a, b, c, d, e, f, g]: &[LayoutVersion; 7] = h.versions.as_slice().try_into().unwrap();
    assert_eq!(a, b);
    assert_ne!(b, c);
    assert_eq!(c, d);
    assert_ne!(d, e);
    assert_eq!(e, f);
    assert_eq!(f, g);
    assert_eq!(session.layout_version().as_ref(), Some(g));
    session.snapshot(&Budget::new(2 << 20).unwrap()).unwrap();
    assert_ne!(session.layout_version().as_ref(), Some(g));
    assert!(!session.dirty());
}

#[test]
fn measurement_requires_host_opt_in_and_propagates_stop() {
    let mut p = page("<p></p>", false);
    run(
        &mut p,
        "if('getComputedStyle' in globalThis || 'getBoundingClientRect' in document.body || 'DOMRect' in globalThis ||
        'scrollTo' in document.body || 'scrollBy' in document.body || 'scrollTop' in document.body) throw 1",
    );
    let mut h = Layout {
        fail: true,
        ..Layout::default()
    };
    assert!(matches!(
        start(
            &mut h,
            "<body><script>try{getComputedStyle(document.body).color}catch(e){}</script>"
        ),
        Err(Termination::Deadline)
    ));
    assert!(matches!(
        start(
            &mut h,
            "<body><script>try{document.body.offsetWidth}catch(e){}</script>"
        ),
        Err(Termination::Deadline)
    ));
}

#[test]
fn computed_styles_are_live_read_only_and_use_resolved_lengths() {
    let mut h = Layout::default();
    let s=start(&mut h,r#"<html><body><p id=x>text</p><script>
        if(document.documentElement!==document.body.parentNode ||
            !Object.prototype.propertyIsEnumerable.call(window,"getComputedStyle")) throw 1;
        const x=document.getElementById("x"), c=getComputedStyle(x);
        if(c===getComputedStyle(x) || !(c instanceof CSSStyleDeclaration) ||
            c.color!=="rgb(255, 0, 0)" || c.width!=="12.5px" || c.paddingLeft!=="3px" ||
            c.getPropertyValue("--Key")!=="5px" || c.getPropertyValue("--key")!=="") throw 2;
        if(c.gridRowGap!=="7px" || c.getPropertyValue("GRID-COLUMN-GAP")!=="9px" ||
           c.gridColumnGap!==c.columnGap || c.marginTop!=="-1px" || c.marginLeft!=="7px" ||
           c.getPropertyValue("margin")!=="" || c.getPropertyValue("unknown")!=="" ||
           c[999]!==undefined || c.item(999)!=="") throw 9;
        if(getComputedStyle(x,"").width!==c.width || getComputedStyle(x,null).color!==c.color)throw 10;
        if(c.cssText!=="" || c.length<20 || c[1]!==c.item(1) ||
            !Object.keys(c).includes("0") || c.getPropertyPriority("color")!=="") throw 3;
        x.setAttribute("class","big");
        x.style.color="blue";
        if(c.fontSize!=="20px" || c.getPropertyValue("COLOR")!=="rgb(0, 0, 255)") throw 4;
        for(const f of [()=>c.color="red",()=>c.setProperty("display","none"),
             ()=>Reflect.set(x.style,"color","red",c),
            ()=>CSSStyleDeclaration.prototype.setProperty.call(c,"color","red"),
            ()=>c.removeProperty("color"),()=>c.cssText=""]){
            try{f();throw 5}catch(e){if(!(e instanceof DOMException && e.name==="NoModificationAllowedError"))throw e}
        }
        for(const f of [()=>getComputedStyle(x,"::before"),()=>Object.defineProperty(c,"width",{value:"1px"})]){
            try{f();throw 5}catch(e){if(!(e instanceof TypeError))throw e}
        }
        if(x.style.color!=="blue") throw 6;
        try{getComputedStyle({});throw 7}catch(e){if(!(e instanceof TypeError))throw e}
        x.remove();
        if(c.length!==0 || c.color!=="") throw 8;
    </script>"#).unwrap();
    assert_eq!(s.errors(), 0);
}

#[test]
fn computed_overflow_finds_the_clipping_parent_of_a_floating_menu() {
    let mut host = Layout::default();
    let page = start(
        &mut host,
        r#"<body>
        <div id=clip style="overflow:auto"><div style="position:relative">
        <ul id=menu></ul></div></div>
        <script>
        const menu=document.getElementById("menu"), clip=document.getElementById("clip");
        let parent=menu.parentElement;
        while(parent && getComputedStyle(parent).overflow==="visible")
            parent=parent.parentElement;
        if(parent!==clip) throw 1;
        const s=getComputedStyle(clip);
        if(s.overflow!=="auto" || s.getPropertyValue("OVERFLOW")!=="auto" ||
           s.getPropertyPriority("overflow")!=="" || Array.from(s).includes("overflow")) throw 2;
        clip.style.overflow="visible hidden";
        if(s.overflow!=="auto hidden" || s.overflowX!=="auto" ||
           s.overflowY!=="hidden") throw 3;
        clip.style.overflow="clip visible";
        if(s.getPropertyValue("overflow")!=="clip visible") throw 4;
        clip.style.display="none";
        if(s.overflow!=="") throw 5;
        </script>"#,
    )
    .unwrap();
    assert_eq!(page.errors(), 0);
}

#[test]
fn computed_view_keeps_just_its_detached_element_alive() {
    let budget = Budget::new(32 << 20).unwrap();
    let limits = ParseLimits::default();
    let (doc, _) = parse_with_options(
        "<main></main>",
        limits,
        &budget,
        ParseOptions { scripting: true },
    );
    let mut h = Layout::default();
    let mut page = Page::new(
        doc.unwrap(),
        limits,
        EngineOptions {
            hash_key: [1, 3],
            stress: false,
            verify: true,
            print: false,
        },
        &mut h,
    )
    .unwrap();
    let initial = page.dom.tree.live_nodes();
    for (script, count) in [
        (
            r#"
        let held;
        function turn(){
            for(let i=0;i<96;i++){
                let x=document.createElement('p');
                document.body.append(x);
                if(!held) held=getComputedStyle(x);
                x.remove();
            }
        }
        turn();
    "#,
            1,
        ),
        ("if(held.color!=='')throw 1;turn();held=null;", 0),
    ] {
        let mut out = page.run_script(&mut h, script.as_bytes(), 50000).unwrap();
        while out == Outcome::Suspended {
            out = page.resume(&mut h, 50000).unwrap();
        }
        assert_eq!(out, Outcome::Normal);
        assert_eq!(page.dom.tree.live_nodes(), initial + count);
    }
}

#[test]
fn rectangle_construction_does_not_consult_page_prototypes() {
    let mut h = Layout::default();
    let s = start(
        &mut h,
        r#"<body><script>
        const ro=new DOMRectReadOnly(1,2,3,4);
        for(const fail of [
          ()=>Object.getOwnPropertyDescriptor(DOMRect.prototype,"x").set.call(ro,8),
          ()=>Object.getOwnPropertyDescriptor(DOMRect.prototype,"x").get.call(ro),
          ()=>DOMRect.fromRect(1),()=>DOMRectReadOnly.fromRect("")
        ]){try{fail();throw 1}catch(e){if(!(e instanceof TypeError))throw e}}
        Object.setPrototypeOf(DOMRect,function(){throw 3});
        Object.prototype.x=999;
        const b=document.body.getBoundingClientRect();
        if(b.x!==-2 || !(b instanceof DOMRectReadOnly) || ro.x!==1 ||
            DOMRect.fromRect().x!==0 || DOMRectReadOnly.fromRect(null).x!==0 ||
            DOMRect.fromRect({width:7}).width!==7 || new DOMRect(4).x!==4) throw 2;
    </script>"#,
    )
    .unwrap();
    assert_eq!(s.errors(), 0);
}

#[test]
fn layout_versions_refuse_reuse_after_record_overflow() {
    use td_html::document::mutable::{Fuel, MAX_RECORDS};
    let mut p = page("<p id=x>A</p>", false);
    let node = p
        .document()
        .node(by_id(p.document(), "x"))
        .unwrap()
        .first_child()
        .unwrap();
    let mut fuel = Fuel::new(usize::MAX);
    let initial = p.layout_version().unwrap();
    for i in 0..=MAX_RECORDS {
        p.dom
            .tree
            .set_data(node, if i % 2 == 0 { "B" } else { "A" }, &mut fuel)
            .unwrap();
    }
    assert!(p.dom.tree.dropped_records() > 0);
    assert_eq!(p.layout_version(), None);
    p.snapshot(&Budget::new(2 << 20).unwrap()).unwrap();
    assert_ne!(p.layout_version().unwrap(), initial);
}

#[test]
fn stale_or_stopped_measurements_do_not_consume_edits() {
    let mut h = Layout::default();
    let mut session = start(
        &mut h,
        r#"
        <p id=x>old</p><script>
        const x=document.getElementById('x');
        x.textContent='new';
        x.offsetWidth;
        document.createElement('span');
        x.offsetWidth;
        // Reclaim and reuse detached slots without changing the count.
        for(let i=0;i<2;++i) {
            try { x.innerHTML='<img src=blocked>'; } catch(e) {}
            x.offsetWidth;
        }
        </script>"#,
    )
    .unwrap();
    let [first, allocated, reclaimed, last]: &[LayoutVersion; 4] =
        h.versions.as_slice().try_into().unwrap();
    for stale in [first, allocated, reclaimed] {
        assert!(!session.acknowledge_layout(*stale));
    }
    assert!(session.dirty());
    assert!(session.acknowledge_layout(*last));
    assert!(!session.dirty());
    assert!(!session.acknowledge_layout(*last));
    let current = session.layout_version().unwrap();
    let mut other = Storage::new(&Budget::new(2 << 20).unwrap()).unwrap();
    assert_eq!(
        session.run_due_timer(&mut other, &mut h),
        Err(Termination::Cancelled)
    );
    assert!(!session.acknowledge_layout(current));
}

#[test]
fn viewport_values_are_replaceable_without_changing_css() {
    let mut h = Layout {
        viewport: Some(td_css::conditions::Environment::default()),
        ..Layout::default()
    };
    let (_storage, session) = with_storage(
        &mut h,
        r#"<script>
        "use strict";
        const desc=Object.getOwnPropertyDescriptor(window,"innerWidth");
        if(desc.get.call(undefined)!==1280) throw 3;
        try{desc.set.call({},5);throw 4}catch(e){if(!(e instanceof TypeError))throw e}
        try{desc.get.call({});throw 5}catch(e){if(!(e instanceof TypeError))throw e}
        desc.set.call(null,5);
        Object.getOwnPropertyDescriptor(window,"innerHeight").set.call(undefined,10);
        window.devicePixelRatio=7;
        if(innerWidth!==5 || innerHeight!==10 || devicePixelRatio!==7) throw 1;
        if(!matchMedia('(min-width: 1200px)').matches) throw 2;
    </script>"#,
    )
    .unwrap();
    assert_eq!(session.errors(), 0);
}

#[test]
fn live_media_queries_are_bounded_and_release_the_last_observation() {
    let mut h = Layout {
        viewport: Some(td_css::conditions::Environment::default()),
        ..Layout::default()
    };
    let (mut storage,mut session) = with_storage(&mut h, r#"<p id=out>.</p><script>
        if(innerWidth!==1280 || innerHeight!==720 || devicePixelRatio!==1) throw 1;
        if(!matchMedia('screen and (orientation: landscape)').matches || matchMedia('print').matches)throw 2;
        let reads=0;
        const manual=new MediaQueryListEvent("change",{get media(){reads++;return "screen"}});
        if(manual.media!=="screen"||reads!==1||manual.matches||manual.isTrusted) throw 9;
        const out=document.getElementById('out'), q=matchMedia('(max-width: 700px)');
        if(q.matches || !(q instanceof MediaQueryList) || !(q instanceof EventTarget)) throw 3;
        const log=[];
        function update(e){
            if(!q.matches || e.media!==q.media || !e.matches || !(e instanceof MediaQueryListEvent))throw 4;
            log.push('change');
            q.removeListener(update);
            out.textContent=log.join();
        }
        q.addListener(update);
        q.addEventListener('change',update);
        q.onchange=()=>{throw 5};q.onchange=null;
        const lists=[];
        function dummy(){}
        for(let i=0;i<63;i++){
            const list=matchMedia('screen');
            list.addListener(dummy);
            lists.push(list);
        }
        try{matchMedia('print').addListener(dummy);throw 6}catch(e){if(!(e instanceof RangeError))throw e}
        for(const list of lists) list.removeEventListener('change',dummy);
        try{matchMedia('x'.repeat(4097));throw 7}catch(e){if(!(e instanceof RangeError))throw e}
        const later=matchMedia('(max-width: 650px)');
        q.removeListener(update);
        later.addEventListener('change',()=>{
            log.push('later');
            out.textContent=log.join();
        },{once:true});
        q.addListener(update);
        onresize=()=>{log.push('resize');onresize=null};
        const r=new ResizeObserver(()=>{throw 8});
        r.observe(out);
        r.disconnect();
    </script>"#).unwrap();
    assert_eq!(session.errors(), 0);
    assert_eq!(session.observations(), Some(true));
    session.run_observers(&mut storage, &mut h).unwrap();
    assert_eq!(session.observations(), Some(false));
    h.viewport.as_mut().unwrap().width = 600.;
    session.run_observers(&mut storage, &mut h).unwrap();
    assert_eq!(session.errors(), 0);
    assert_eq!(session.observations(), None);
    assert!(session.dirty());
    assert!(h.versions.is_empty());
    let doc = session.snapshot(&Budget::new(2 << 20).unwrap()).unwrap();
    assert_eq!(first(&doc, by_id(&doc, "out")), "resize,change,later");
}

#[test]
fn live_members_inner_text_uses_display_and_visibility() {
    let mut h = Layout::default();
    let mut s = start(
        &mut h,
        r#"<main>shown<span style="display:none">removed</span><span
        style="visibility:hidden">invisible</span><span style="display:block">block</span></main>
        <p id=x>start</p><script>
        const m=document.querySelector("main"), result=document.getElementById("x");
        result.textContent=m.innerText;
        if(m.firstElementChild.innerText!=="removed")throw 1;
        m.firstElementChild.style.display="block";
        result.textContent+="|"+m.innerText;
        </script>"#,
    )
    .unwrap();
    let doc = s.snapshot(&Budget::new(2 << 20).unwrap()).unwrap();
    assert_eq!(
        first(&doc, by_id(&doc, "x")),
        "shown\nblock|shown\nremoved\nblock"
    );
    assert_eq!(s.errors(), 0);
}

#[test]
fn live_review_inner_text_treats_flex_grid_and_table_as_blocks() {
    let mut h = Layout::default();
    let mut s = start(
        &mut h,
        r#"<main>before<span style="display:flex">flex</span><span
    style="display:grid">grid</span><span style="display:table">table</span>after</main>
    <p id=x>start</p><script>
        document.getElementById("x").textContent=document.querySelector("main").innerText;
    </script>"#,
    )
    .unwrap();
    let doc = s.snapshot(&Budget::new(2 << 20).unwrap()).unwrap();
    assert_eq!(
        first(&doc, by_id(&doc, "x")),
        "before\nflex\ngrid\ntable\nafter"
    );
}
