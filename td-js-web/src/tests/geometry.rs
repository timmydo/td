use super::*;

#[derive(Default)]
struct Layout {
    versions: Vec<LayoutVersion>,
    fail: bool,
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
    fn has_geometry(&self) -> bool {
        true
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
        })
    }
}
fn start(layout: &mut Layout, script: &str) -> Result<StoredSession, Termination> {
    let b = Budget::new(32 << 20).unwrap();
    let mut s = Storage::new(&b).unwrap();
    Ok(s.load(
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
    .unwrap())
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
        "if('getBoundingClientRect' in document.body || 'DOMRect' in globalThis) throw 1",
    );
    let mut h = Layout {
        fail: true,
        ..Layout::default()
    };
    assert!(matches!(
        start(
            &mut h,
            "<body><script>try{document.body.offsetWidth}catch(e){}</script>"
        ),
        Err(Termination::Deadline)
    ));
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
