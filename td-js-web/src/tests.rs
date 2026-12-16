#![allow(clippy::unwrap_used)]
use super::*;
use td_html::document::{parse_with_options, ParseOptions};
use td_js::{StrView, Termination};

#[derive(Default)]
struct Clock {
    stop: bool,
    ms: u64,
    strings: bool,
}
impl Host for Clock {
    fn allow_compile_strings(&self) -> bool {
        self.strings
    }
    fn random_u64(&mut self) -> u64 {
        4
    }
    fn print(&mut self, _: StrView<'_>) {}
    fn wall_time_ms(&mut self) -> i64 {
        0
    }
    fn now(&mut self) -> u64 {
        self.ms
    }
    fn deadline(&self) -> Option<u64> {
        None
    }
    fn cancelled(&self) -> bool {
        self.stop
    }
}

fn page(markup: &str, stress: bool) -> Page {
    let budget = Budget::new(32 << 20).unwrap();
    let limits = ParseLimits::default();
    let (doc, _) = parse_with_options(markup, limits, &budget, ParseOptions { scripting: true });
    Page::new(
        doc.unwrap(),
        limits,
        EngineOptions {
            hash_key: [13, 14],
            stress,
            verify: stress,
            print: false,
        },
        &mut Clock::default(),
    )
    .unwrap()
}

fn finish(p: &mut Page, h: &mut Clock, mut out: Outcome) -> Outcome {
    while out == Outcome::Suspended {
        out = p.resume(h, 1).unwrap();
    }
    out
}
fn run(p: &mut Page, src: &str) {
    let mut h = Clock::default();
    let out = p.run_script(&mut h, src.as_bytes(), 1).unwrap();
    assert_eq!(finish(p, &mut h, out), Outcome::Normal, "{src}");
}

fn by_id(doc: &Document, id: &str) -> NodeId {
    doc.nodes()
        .find(|(_, n)| n.element().and_then(|e| e.attribute("id")) == Some(id))
        .unwrap()
        .0
}
fn first(doc: &Document, n: NodeId) -> &str {
    doc.node(doc.node(n).unwrap().first_child().unwrap())
        .unwrap()
        .text()
        .unwrap()
}

#[test]
fn counter() {
    for stress in [false, true] {
        let mut p = page(
            "<button id=inc class='go go'>+</button><p id=n>0</p>",
            stress,
        );
        run(
            &mut p,
            r#"
            let b=document.getElementById('inc'), n=document.getElementById('n');
            if (b!==document.getElementById('inc') || document.getElementById('missing')!==null) throw 1;
            let count=0;
            b.addEventListener('click',function(event){
                if (this!==b || event.target!==b || event.currentTarget!==b) throw 2;
                n.textContent=++count;
                b.classList.toggle('odd',count%2!==0);
                Promise.resolve().then(()=>n.textContent+='!');
            })
        "#,
        );
        let budget = Budget::new(4 << 20).unwrap();
        let before = p.snapshot(&budget).unwrap();
        let b = by_id(&before, "inc");
        let n = by_id(&before, "n");
        let mut h = Clock::default();
        for (expected, class) in [("1!", "go odd"), ("2!", "go")] {
            let out = p.click(&mut h, b, 1).unwrap();
            assert_eq!(finish(&mut p, &mut h, out), Outcome::Normal);
            assert!(!p.default_prevented());
            assert!(p.dirty());
            let after = p.snapshot(&budget).unwrap();
            assert_eq!(first(&after, n), expected);
            assert_eq!(
                after.node(b).unwrap().element().unwrap().attribute("class"),
                Some(class)
            );
            assert_eq!(first(&before, n), "0");
            assert!(!p.dirty());
        }
        assert_eq!(p.listener_errors(), 0);
    }
}

#[test]
fn dispatch_and_listener_changes() {
    let mut p = page("<div id=p><button id=b><i>press</i></button></div>", false);
    run(
        &mut p,
        r#"
        let b=document.getElementById('b'), parent=b.parentElement, log='';
        function later(){log+='L'}
        function removed(){log+='X'}
        function change(e) {
            log+='b';
            b.addEventListener('click',later);
            b.removeEventListener('click',removed);
        }
        window.addEventListener('click',()=>log+='W',true);
        document.addEventListener('click',e=>{log+=e.eventPhase},{capture:true});
        parent.addEventListener('click',()=>log+='P',true);
        b.addEventListener('click',e=>{log+='A';e.preventDefault()},{once:true});
        b.addEventListener('click',change);
        b.addEventListener('click',change);
        b.addEventListener('click',removed);
        b.addEventListener('click',()=>{throw 123});
        parent.addEventListener('click',{handleEvent(e){log+=e.eventPhase;e.preventDefault()}},{passive:true});
        document.addEventListener('click',e=>{log+='D';e.stopPropagation()});
        window.addEventListener('click',()=>log+='X');
    "#,
    );
    let b = by_id(p.document(), "b");
    let mut h = Clock::default();
    for prevented in [true, false] {
        assert_eq!(p.click(&mut h, b, 100000), Ok(Outcome::Normal));
        assert_eq!(p.default_prevented(), prevented);
    }
    assert_eq!(p.listener_errors(), 2);
    run(&mut p, "b.textContent=log");
    assert_eq!(first(p.document(), b), "W1PAb3DW1PbL3D");
}

#[test]
fn node_identity_detachment_and_unicode() {
    let mut p=page("<template><b id=x>hidden</b></template><div id=p><i id=x>ok</i><!-- C --></div><b id=x>2</b>",false);
    run(
        &mut p,
        r#"
        let x=document.getElementById('x'), p=x.parentElement;
        if (p.textContent!=='ok' || p.parentElement!==document.body) throw 1;
        p.textContent='\ud83c\udf40\ud800';
        if (p.textContent!=='\ud83c\udf40\ufffd' || x.parentElement!==null) throw 2;
        x.textContent='detached';
        if (document.getElementById('x').textContent!=='2') throw 3;
        let classes=p.classList;
        p.className='  z  2 z\t1 ';
        classes.add('a','__proto__');
        try{classes.add('no','two words')}catch(e){}
        if (classes!==p.classList || classes.value!=='z 2 1 a __proto__') throw 4;
        if (!classes.contains('2') || classes.toggle('a') || !classes.toggle('a')) throw 5;
        classes.remove('z','1');
        if (p.className!=='2 __proto__ a') throw 6;
    "#,
    );
    assert_eq!(first(p.document(), by_id(p.document(), "p")), "🍀�");
}

#[test]
fn snapshot_refusals_and_task_cancellation() {
    let mut p = page("<p id=a>x</p>", false);
    let mut h = Clock::default();
    let budget = Budget::new(2 << 20).unwrap();
    let src=b"let a=document.getElementById('a');a.textContent='y';for(let i=0;i<10;i++)a.textContent=i";
    let out = p.run_script(&mut h, src, 1).unwrap();
    assert_eq!(out, Outcome::Suspended);
    assert!(matches!(p.snapshot(&budget), Err(MutationError::State)));
    assert_eq!(finish(&mut p, &mut h, out), Outcome::Normal);
    let tiny = Budget::new(128).unwrap();
    assert!(p.snapshot(&tiny).is_err());
    assert!(p.dirty());
    let doc = p.snapshot(&budget).unwrap();
    let a = by_id(&doc, "a");
    assert_eq!(first(&doc, a), "9");
    assert!(!p.dirty());
    h.stop = true;
    assert_eq!(p.click(&mut h, a, 100), Err(Termination::Cancelled));
    h.stop = false;
    assert_eq!(p.click(&mut h, a, 100000), Err(Termination::Cancelled));
    assert!(matches!(p.snapshot(&budget), Err(MutationError::State)));
}

#[test]
fn private_binding_survives_page_changes() {
    let mut p = page("<p id=a>A</p>", false);
    run(
        &mut p,
        r#"
        if(typeof native!=="undefined" || typeof states!=="undefined") throw 1;
        Reflect.apply=()=>{throw 2};
        WeakMap.prototype.get=()=>{throw 3};
        Object.create=()=>{throw 4};
        String.prototype.slice=()=>{throw 5};
        let a=document.getElementById('a');
        a.addEventListener('click',()=>{a.classList.add('ok'); a.textContent=a.className});
    "#,
    );
    let a = by_id(p.document(), "a");
    assert_eq!(
        p.click(&mut Clock::default(), a, 100000),
        Ok(Outcome::Normal)
    );
    assert_eq!(first(p.document(), a), "ok");
}

fn load(markup: &str, h: &mut Clock) -> Result<Option<Session>, Termination> {
    let memory = Budget::new(32 << 20).unwrap();
    Session::load(
        markup,
        &memory,
        EngineOptions {
            hash_key: [21, 22],
            stress: false,
            verify: false,
            print: false,
        },
        h,
    )
}

#[test]
fn inline_tasks_run_in_order_over_one_document() {
    fn send<T: Send>() {}
    send::<Session>();
    let mut h = Clock::default();
    let mut session = load(
        r#"
    <script>
      let output=document.getElementById('n'), b=document.getElementById('b');
      document.addEventListener("DOMContentLoaded",e=>{
        if(e.cancelable || e.target!==document) throw 1;
        output.textContent+='D';
      });
      let x='A';
      Promise.resolve().then(()=>x+='B');
      document.getElementById("later").textContent="x='unexpected'";
    </script>
    <script>throw 'ignored'</script>
    <script>bad(@</script>
    <script type=" TeXt/JavaScript " id=later>x+='C';</script>
    <button id=b>add</button><div id=n></div>
    <script>
      output.textContent=x;
      b.addEventListener('click',e=>{output.textContent+='!';e.preventDefault()});
    </script>
    "#,
        &mut h,
    )
    .unwrap()
    .unwrap();
    let memory = Budget::new(4 << 20).unwrap();
    assert_eq!(session.errors(), 2);
    let before = session.snapshot(&memory).unwrap();
    let n = by_id(&before, "n");
    assert_eq!(first(&before, n), "ABCD");
    assert!(!session.dirty());
    assert!(session.click(&mut h, by_id(&before, "b")).unwrap());
    let after = session.snapshot(&memory).unwrap();
    assert_eq!(first(&after, n), "ABCD!");
    assert_eq!(first(&before, n), "ABCD");
}

#[test]
fn no_inline_task_without_an_eligible_classic() {
    let mut h = Clock::default();
    for markup in [
        "<script src=''>a()</script><script nomodule>1</script>",
        "<script type=module>x</script><script type=application/json>1</script>",
        "<script language=vbscript>x</script>",
        "<template><script>1</script></template><svg><script>x</script></svg>",
        "<noscript><script>1</script></noscript>",
        "<script>1</script><meta http-equiv='Content-Security-Policy' content='script-src none'>",
    ] {
        assert!(load(markup, &mut h).unwrap().is_none(), "{markup}");
    }
    h.stop = true;
    assert!(matches!(
        load("<script>1</script>", &mut h),
        Err(Termination::Cancelled)
    ));
}

#[test]
fn cancelled_mutations_are_never_published() {
    let mut p = page("<p id=a>old</p>", false);
    let mut h = Clock::default();
    let memory = Budget::new(2 << 20).unwrap();
    let source = b"document.body.textContent='partial';while(true){}";
    assert_eq!(p.run_script(&mut h, source, 10000), Ok(Outcome::Suspended));
    assert!(p.dirty());
    h.stop = true;
    assert_eq!(p.resume(&mut h, 1), Err(Termination::Cancelled));
    assert!(matches!(p.snapshot(&memory), Err(MutationError::State)));
    assert_eq!(
        p.run_script(&mut Clock::default(), b"1", 1),
        Err(Termination::Cancelled)
    );
    let mut fresh = page("<p></p>", false);
    assert_eq!(
        fresh.run_script(&mut h, b"bad(@", 1000),
        Err(Termination::Cancelled)
    );
}

#[test]
fn listeners_get_text_hits_and_ignore_primitive_option_properties() {
    let mut p = page("<p id=n>old</p>", false);
    run(
        &mut p,
        r#"
        let n=document.getElementById("n");
        Object.prototype.once=true;
        Object.prototype.passive=true;
        n.addEventListener('click',e=>{
            e.preventDefault();e.stopImmediatePropagation();
            n.textContent+="!";
        },1);
        n.addEventListener('click',()=>{throw 1},true);
    "#,
    );
    let n = by_id(p.document(), "n");
    let text = p.document().node(n).unwrap().first_child().unwrap();
    for _ in 0..2 {
        assert_eq!(
            p.click(&mut Clock::default(), text, 100000),
            Ok(Outcome::Normal)
        );
        assert!(p.default_prevented());
    }
    assert_eq!(first(p.document(), n), "old!!");
    assert_eq!(p.listener_errors(), 0);
    run(
        &mut p,
        r#"document.body.textContent="";document.addEventListener("click",e=>{if(e.target===document)e.preventDefault()})"#,
    );
    assert_eq!(
        p.click(&mut Clock::default(), n, 100000),
        Ok(Outcome::Normal)
    );
    assert!(p.default_prevented());
}

#[test]
fn replacing_text_at_the_document_node_limit() {
    let memory = Budget::new(16 << 20).unwrap();
    let (doc, _) = parse_with_options(
        "<p id=a>first</p>",
        ParseLimits::default(),
        &memory,
        ParseOptions { scripting: true },
    );
    let doc = doc.unwrap();
    let limits = ParseLimits {
        nodes: doc.len(),
        ..ParseLimits::default()
    };
    let mut page = Page::new(
        doc,
        limits,
        EngineOptions {
            hash_key: [2, 3],
            stress: false,
            verify: false,
            print: false,
        },
        &mut Clock::default(),
    )
    .unwrap();
    let n = by_id(page.document(), "a");
    let old = page.document().node(n).unwrap().first_child().unwrap();
    run(
        &mut page,
        "let a=document.getElementById('a');a.textContent='second'",
    );
    assert_eq!(first(page.document(), n), "second");
    run(&mut page,"a.textContent='';a.textContent='third';document.addEventListener('click',e=>{if(e.target===document)e.preventDefault()})");
    assert!(page.document().node(old).is_none());
    assert_eq!(
        page.click(&mut Clock::default(), old, 100000),
        Ok(Outcome::Normal)
    );
    assert!(page.default_prevented());
    let fresh = page.document().node(n).unwrap().first_child().unwrap();
    assert_eq!(fresh.index(), old.index());
    assert_ne!(fresh.generation(), old.generation());
    run(
        &mut page,
        r#"
        const text=a.firstChild;
        let refused=false;
        try { a.textContent="fourth" } catch(e) { refused=e instanceof RangeError }
        if(!refused || a.firstChild!==text || text.data!=="third") throw 1;
        a.textContent="";
        text.data="detached";
        if(text.parentNode || a.firstChild) throw 2;
    "#,
    );
    assert_eq!(
        page.document().node(fresh).unwrap().text(),
        Some("detached")
    );
}

#[test]
fn body_in_a_frameset_document() {
    use td_html::document::{
        mutable::{Fuel, MutableDocument},
        Namespace,
    };
    // td-html's parser ignores frameset markup. Exercise an adopted tree.
    let memory = Budget::new(16 << 20).unwrap();
    let limits = ParseLimits::default();
    let (doc, _) = parse_with_options(
        "<html id=h></html>",
        limits,
        &memory,
        ParseOptions { scripting: true },
    );
    let mut live = MutableDocument::new(doc.unwrap(), limits).unwrap();
    let html = by_id(live.document(), "h");
    let mut fuel = Fuel::new(50000);
    let frames = live
        .create_element("frameset", Namespace::Html, &mut fuel)
        .unwrap();
    live.set_attribute(frames, "id", "frames", &mut fuel)
        .unwrap();
    live.replace_children(html, Some(frames), &mut fuel)
        .unwrap();
    let mut p = Page::new(
        live.snapshot(&memory).unwrap(),
        limits,
        EngineOptions {
            hash_key: [3, 4],
            stress: false,
            verify: false,
            print: false,
        },
        &mut Clock::default(),
    )
    .unwrap();
    run(
        &mut p,
        "if(document.body!==document.getElementById('frames')) throw 1",
    );
}

#[test]
fn microtask_order_and_errors() {
    let mut h = Clock::default();
    let mut s = load(
        r#"<p id=x>start</p><script>
      const node=document.getElementById("x");
      Promise.resolve().then(()=>node.textContent+="A");
      queueMicrotask(function(){ "use strict";
        if(this!==undefined || arguments.length) throw "args";
        node.textContent+="B";queueMicrotask(()=>node.textContent+="D");
        throw "ignored";
      });
      Promise.resolve().then(()=>node.textContent+="C");
      try{queueMicrotask(3)}catch(e){node.textContent+="!"}
    </script><script>node.textContent+="E"</script>"#,
        &mut h,
    )
    .unwrap()
    .unwrap();
    let doc = &s.snapshot(&Budget::new(2 << 20).unwrap()).unwrap();
    assert_eq!(first(doc, by_id(doc, "x")), "start!ABCDE");
    assert_eq!(s.errors(), 1);
}

#[test]
fn timer_registration() {
    let mut p = page("<p id=x>start</p>", true);
    run(
        &mut p,
        "const id=setInterval(()=>{},7);clearTimeout(id);clearInterval(setTimeout(()=>{}));
         setTimeout(()=>document.getElementById('x').textContent='done');",
    );
    let mut h = Clock::default();
    let out = p.step(&mut h, Task::Timer, 1).unwrap();
    assert_eq!(out, Outcome::Suspended);
    assert_eq!(finish(&mut p, &mut h, out), Outcome::Normal);
    assert_eq!(first(p.document(), by_id(p.document(), "x")), "done");
}

fn assert_timer_text(s: &mut Session, want: &str) {
    let snapshot = s.snapshot(&Budget::new(2 << 20).unwrap()).unwrap();
    assert_eq!(first(&snapshot, by_id(&snapshot, "x")), want);
}

#[test]
fn timer_tasks_and_rearming() {
    let mut h = Clock {
        ms: 500,
        ..Clock::default()
    };
    let mut s = load(
        r#"<p id=x>.</p><script>
      const n=document.getElementById('x');
      function record(a,b){if(this!==window)throw 1;n.textContent+=a+b}
      document.addEventListener("DOMContentLoaded",()=>n.textContent+="D");
      setTimeout(record,20,"L","!");
      const id=setTimeout(()=>n.textContent+="bad",7);
      const timer=setInterval(function(arg){n.textContent+=arg;
         if(n.textContent.endsWith("II"))clearTimeout(timer);
      },3,"I");
      setTimeout(()=>{n.textContent+="A";queueMicrotask(()=>n.textContent+="a");throw 1},-1);
      setTimeout(()=>n.textContent+="B",0);
      clearInterval(id);
      clearInterval(id);
    </script>"#,
        &mut h,
    )
    .unwrap()
    .unwrap();
    assert_timer_text(&mut s, ".D");
    assert_eq!(s.next_timer_ms(), Some(500));
    assert!(s.run_due_timer(&mut h).unwrap());
    assert_timer_text(&mut s, ".DAa");
    assert_eq!(s.errors(), 1);
    assert!(s.run_due_timer(&mut h).unwrap());
    assert_timer_text(&mut s, ".DAaB");
    assert_eq!(s.next_timer_ms(), Some(503));
    assert!(!s.run_due_timer(&mut h).unwrap());
    h.ms = 510;
    assert!(s.run_due_timer(&mut h).unwrap());
    assert_eq!(s.next_timer_ms(), Some(513));
    h.ms = 520;
    assert!(s.run_due_timer(&mut h).unwrap());
    assert_eq!(s.next_timer_ms(), Some(520));
    assert!(s.run_due_timer(&mut h).unwrap());
    assert_timer_text(&mut s, ".DAaBIIL!");
    assert_eq!(s.next_timer_ms(), None);
    assert!(!s.run_due_timer(&mut h).unwrap());
}

#[test]
fn timer_nesting_and_cancellation() {
    let mut h = Clock::default();
    let mut s = load(
        r#"<script>
      const schedule=()=>setTimeout(schedule,0);
      schedule();
    </script>"#,
        &mut h,
    )
    .unwrap()
    .unwrap();
    for _ in 0..6 {
        assert!(s.run_due_timer(&mut h).unwrap());
    }
    assert_eq!(s.next_timer_ms(), Some(4));
    assert!(!s.run_due_timer(&mut h).unwrap());
    h.ms = 4;
    h.stop = true;
    assert_eq!(s.run_due_timer(&mut h), Err(Termination::Cancelled));
    h.stop = false;
    assert_eq!(s.run_due_timer(&mut h), Err(Termination::Cancelled));
    assert_eq!(s.next_timer_ms(), None);
    assert!(s.snapshot(&Budget::new(2 << 20).unwrap()).is_err());
}

#[test]
fn timer_string_policy_and_intrinsics() {
    for strings in [false, true] {
        let mut h = Clock {
            strings,
            ms: u64::MAX - 10,
            ..Clock::default()
        };
        let mut s = load(
            r#"<p id=x>.</p><script>
          const n=document.getElementById('x');
          Promise.prototype.then=Promise.prototype.constructor=eval=()=>{throw 42};
          Map.prototype.get=Map.prototype.set=Map.prototype.delete=()=>{throw 42};
          Object.defineProperty(Array.prototype,'0',{set(){throw 42}});
          setTimeout("document.getElementById('x').textContent+='S'",2);
          setTimeout(()=>queueMicrotask(()=>n.textContent+='M'),2);
        </script>"#,
            &mut h,
        )
        .unwrap()
        .unwrap();
        assert_eq!(s.next_timer_ms(), Some(h.ms + 2));
        h.ms += 2;
        assert!(s.run_due_timer(&mut h).unwrap());
        assert!(s.run_due_timer(&mut h).unwrap());
        assert_timer_text(&mut s, if strings { ".SM" } else { ".M" });
        assert_eq!(s.errors(), u32::from(!strings));
    }
}

#[test]
fn timer_nesting_across_microtasks() {
    let mut p = page("<p id=x></p>", false);
    run(
        &mut p,
        "
        function loop(){queueMicrotask(()=>setTimeout(loop,0))}
        setTimeout(loop,0);
        document.addEventListener('click',()=>setTimeout(()=>{},0));
    ",
    );
    let mut h = Clock::default();
    for _ in 0..6 {
        let out = p.step(&mut h, Task::Timer, 1).unwrap();
        assert_eq!(out, Outcome::Suspended);
        assert_eq!(finish(&mut p, &mut h, out), Outcome::Normal);
    }
    assert_eq!(p.dom.next_timer, Some(4));
    assert_eq!(
        p.click(&mut h, by_id(p.document(), "x"), 50_000),
        Ok(Outcome::Normal)
    );
    assert_eq!(p.dom.next_timer, Some(0));
}

#[test]
fn timer_heap_and_slices() {
    let mut h = Clock::default();
    let mut s = load(
        r#"<p id=x>.</p><script>
      const n=document.getElementById('x'), ids=[];
      for(let i=0;i<64;i++) ids[i]=setTimeout(()=>{
        if(i===13) for(let j=0;j<5000;j++) {}
        n.textContent+=i+',';
      }, (i*41)%13);
      for(let i=0;i<64;i+=3) clearTimeout(ids[i]);
    </script>"#,
        &mut h,
    )
    .unwrap()
    .unwrap();
    let mut expected = [0u64; 42];
    let mut count = 0;
    for ms in 0..13 {
        h.ms = ms;
        for i in 0..64 {
            if i % 3 != 0 && (i * 41) % 13 == ms {
                assert_eq!(s.next_timer_ms(), Some(ms));
                assert!(s.run_due_timer(&mut h).unwrap());
                *expected.get_mut(count).unwrap() = i;
                count += 1;
            }
        }
        assert!(!s.run_due_timer(&mut h).unwrap());
    }
    let snapshot = s.snapshot(&Budget::new(2 << 20).unwrap()).unwrap();
    let text = first(&snapshot, by_id(&snapshot, "x"));
    let seen = text
        .strip_prefix('.')
        .unwrap()
        .split_terminator(',')
        .map(|i| i.parse::<u64>().unwrap());
    assert!(seen.eq(expected));
    assert_eq!(s.errors(), 0);
}

#[test]
fn selectors_over_the_live_tree() {
    for stress in [false, true] {
        let mut p = page(
            "<template><b>hidden</b></template><main><div id=target><i>one</i> <!--c--><b class='go'>two</b><i>three</i></div><b>later</b></main>",
            stress,
        );
        run(
            &mut p,
            r##"
            const div=document.querySelector("#target"), b=document.querySelector("b");
            if(div!==document.getElementById("target") || b.textContent!=="two") throw 1;
            if(document.querySelector(":scope > body")!==document.body) throw 2;
            if(div.querySelector(":scope, #target, body, main>b")!==null) throw 3;
            if(div.querySelector("body > main :scope > i + b")!==b) throw 4;
            if(!b.matches(".go:nth-child(2):scope") || b.matches(":visited")) throw 5;
            if(b.closest(":scope")!==b || b.closest("body, div")!==div) throw 6;
            if(b.closest("main:scope")!==null || !b.closest(":root")) throw 7;
            const list=div.querySelectorAll(".go, i, b, ::before");
            if(list.length!==3 || list[1]!==b || list.item(1)!==b || list.item(3)!==null) throw 8;
            let out="";
            for(const x of list) out+=x.textContent;
            if(out!=="onetwothree" || [...list.keys()].join()!=="0,1,2") throw 9;
            list.forEach((x,i,self)=>{if(self!==list || list[i]!==x) throw 10});
            if([...list.values()][1]!==b || [...list.entries()][1][1]!==b) throw 11;
            b.className="new";
            if(div.querySelector(".go")!==null || div.querySelector(".new")!==b) throw 12;
            document.body.textContent="";
            if(document.querySelector("#target")!==null || list[1]!==b || b.closest("#target")!==div) throw 13;
            if(div.querySelector(":scope > .new")!==b || b.closest(":root")) throw 14;
            div.textContent="done";
            if(div.querySelectorAll("*").length || !b.matches(":scope.go, b.new") || b.closest("div")) throw 15;
            if(list[1]!==b || list.length!==3) throw 16;
        "##,
        );
    }
}

#[test]
fn selector_conversion_failures_and_private_intrinsics() {
    let mut p = page(
        "<main><a href=x>link</a></main><svg id=s><rect id=r /></svg><math id=m></math>",
        false,
    );
    run(
        &mut p,
        r#"
        const main=document.querySelector("main");
        const a=main.querySelector({toString(){main.className="now";return "main.now > :link"}});
        if(!a || a.textContent!=="link" || document.querySelector("rect")) throw 1;
        const drawing=document.getElementById("s");
        if(drawing.querySelectorAll("*").length || drawing.closest("body")!==document.body) throw 5;
        for(const id of ["m","r"]) {
            const excluded=document.getElementById(id);
            if(excluded.querySelector("body") || excluded.querySelectorAll("*").length ||
                excluded.closest("body") || excluded.matches("*")) throw 6;
        }
        function fails(f,T) {
            try {f()} catch(e){if(e instanceof T) return}
            throw 2;
        }
        fails(()=>a.matches("a, #"),SyntaxError);
        fails(()=>a.closest(":not("),SyntaxError);
        fails(()=>main.querySelectorAll(""),SyntaxError);
        fails(()=>document.querySelector(),TypeError);
        fails(()=>a.closest(Symbol()),TypeError);
        fails(()=>main.querySelector.call(document,"main"),TypeError);
        fails(()=>document.querySelector.call(main,"main"),TypeError);
        fails(()=>a.matches.call({}, {toString(){throw 0}}),TypeError);
        const nodes=main.querySelectorAll("*");
        fails(()=>nodes.item(),TypeError);
        fails(()=>nodes.item.call({},0),TypeError);
        fails(()=>new nodes.constructor(),TypeError);
        if(Reflect.set(nodes,"0",null) || nodes[0]!==a) throw 7;
        if(nodes.values!==nodes[Symbol.iterator] || nodes.values!==Array.prototype.values ||
           nodes.forEach!==Array.prototype.forEach) throw 8;
        String.prototype.charCodeAt=Object.defineProperty=Reflect.apply=()=>{throw 3};
        Object.prototype.get=1;
        let list=document.querySelectorAll("a, svg");
        if(list[0]!==a || list.length!==2 || !list[1].matches("svg")) throw 4;
    "#,
    );
}

#[test]
fn query_limits_and_large_node_ids() {
    let budget = Budget::new(16 << 10).unwrap();
    let mut markup = td_alloc::BudgetString::new(&budget).unwrap();
    markup.try_push_str("<main>").unwrap();
    for _ in 0..620 {
        markup.try_push_str("<i></i>").unwrap();
    }
    markup.try_push_str("<b>last</b></main>").unwrap();
    let mut p = page(&markup, false);
    run(
        &mut p,
        r#"
        let found=document.querySelectorAll("b");
        if(found.length!==1 || found.item(0).textContent!=="last") throw 1;
        function refused(f) {
            try {f()} catch(e){if(e instanceof RangeError) return}
            throw 2;
        }
        refused(()=>document.querySelectorAll(":nth-child(1)"));
        refused(()=>document.body.matches("i,".repeat(257)+"b"));
        if(document.querySelector("b")!==found[0]) throw 3;
    "#,
    );
}

#[test]
fn a_query_hits_its_deadline_between_candidates() {
    struct Ticks(u64);
    impl Host for Ticks {
        fn now(&mut self) -> u64 {
            self.0 += 1;
            self.0
        }
        fn deadline(&self) -> Option<u64> {
            Some(2000)
        }
        fn cancelled(&self) -> bool {
            false
        }
        fn wall_time_ms(&mut self) -> i64 {
            0
        }
        fn print(&mut self, _: StrView<'_>) {}
        fn random_u64(&mut self) -> u64 {
            42
        }
        fn allow_compile_strings(&self) -> bool {
            false
        }
    }
    let b = Budget::new(64 << 10).unwrap();
    let mut markup = td_alloc::BudgetString::new(&b).unwrap();
    for _ in 0..2400 {
        markup.try_push_str("<br>").unwrap();
    }
    let mut p = page(&markup, false);
    let mut h = Ticks(0);
    assert_eq!(
        p.run_script(&mut h, b"document.querySelector('br')", u64::MAX),
        Ok(Outcome::Normal)
    );
    h.0 = 0;
    assert_eq!(
        p.run_script(&mut h, b"document.querySelector('i')", u64::MAX),
        Err(Termination::Deadline)
    );
    assert_eq!(p.snapshot(&b).err(), Some(MutationError::State));
}

#[test]
fn mutable_node_identity_and_navigation() {
    let mut p = page(
        "<!doctype html><div id=p>first<!--comment--><i></i>last</div>",
        false,
    );
    run(
        &mut p,
        r##"
        const d=document,p=d.getElementById("p");
        if(d.nodeType!==9 || d.nodeName!=="#document" || d.textContent!==null) throw 1;
        if(d.firstChild.nodeType!==10 || d.firstChild.nodeName!=="html") throw 2;
        if(d.firstElementChild.parentNode!==d || d.firstElementChild.parentElement) throw 3;
        const a=p.firstChild,c=a.nextSibling,i=p.firstElementChild,z=p.lastChild;
        if(a.nodeType!==3 || a.nodeName!=="#text" || a.parentElement!==p || a.data!=="first") throw 4;
        if(c.nodeType!==8 || c.data!=="comment" || i.previousSibling!==c || c.previousSibling!==a) throw 5;
        if(i!==p.lastElementChild || z.previousElementSibling!==i || a.nextElementSibling!==i) throw 6;
        const b=d.createElement("BuTTon"), t=d.createTextNode("🍀\ud800");
        if(b.tagName!=="BUTTON" || b.localName!=="button" || b.nodeName!==b.tagName) throw 7;
        if(b.appendChild(t)!==t || b.textContent!=="🍀\ufffd" || t.nodeValue!==t.data) throw 8;
        b.id="made";
        if(p.insertBefore(b,i)!==b || b.nextSibling!==i || b.previousSibling!==c) throw 9;
        if(d.getElementById("made")!==b || p.querySelector("button")!==b) throw 10;
        if(p.removeChild(b)!==b || b.parentNode!==null || d.getElementById("made")) throw 11;
        t.data="updated";
        if(b.textContent!=="updated") throw 12;
        b.textContent="changed";
        if(t.parentNode!==null || t.data!=="updated" || b.firstChild===t) throw 13;
        p.replaceChildren(b,"!",a,b);
        if(p.firstChild.data!=="!" || a.nextSibling!==b || p.textContent!=="!firstchanged") throw 14;
        if(i.parentNode!==null || c.parentNode!==null || z.parentNode!==null) throw 15;
        p.replaceChildren("");
        if(!p.firstChild || p.firstChild.data!=="" || p.firstChild!==p.lastChild) throw 16;
        const empty=p.firstChild;
        p.replaceChildren();
        if(empty.parentNode!==null || p.firstChild!==null) throw 17;
        p.insertBefore(a,null);
        p.textContent=null;
        if(a.parentNode!==null || a.data!=="first") throw 18;
    "##,
    );
}

#[test]
fn malformed_edits_and_conversions() {
    let mut p = page("<div id=parent><b>one</b><i></i></div>", false);
    run(
        &mut p,
        r#"
        const d=document, p=d.getElementById("parent"), b=p.firstChild, i=p.lastChild;
        function reject(f) {try {f()} catch(e){if(e instanceof TypeError) return} throw 1}
        reject(()=>d.createElement(""));
        reject(()=>d.createElement("9tag"));
        reject(()=>d.createElement("bad tag"));
        reject(()=>d.createElement("a/b"));
        reject(()=>d.createElement(Symbol()));
        reject(()=>d.createTextNode());
        reject(()=>d.createElement.call(p,"div"));
        reject(()=>p.insertBefore(b));
        reject(()=>p.insertBefore(b,d.body));
        reject(()=>d.body.removeChild(b));
        reject(()=>b.appendChild(p));
        reject(()=>b.appendChild(d));
        reject(()=>b.firstChild.appendChild(i));
        reject(()=>p.appendChild(Object.create(b)));
        reject(()=>p.appendChild(b.classList));
        reject(()=>p.appendChild.call(window,b));
        reject(()=>p.replaceChildren(i,Symbol()));
        if(p.firstChild!==b || p.lastChild!==i) throw 2;
    "#,
    );
    assert!(!p.dirty());
    run(
        &mut p,
        r#"
        Array.prototype[Symbol.iterator]=()=>{throw 1};
        Reflect.apply=WeakMap.prototype.get=()=>{throw 2};
        p.replaceChildren(i,{toString(){if(i.parentNode!==p) throw 3;return "x"}},b);
        if(p.textContent!=="xone" || p.firstChild!==i || p.lastChild!==b) throw 4;
    "#,
    );
    assert!(p.dirty());
}

#[test]
fn filterable_list_keeps_delegation_across_renders() {
    let mut h = Clock::default();
    let mut session=load(r##"
        <main>
            <button id=all>All tasks</button><button id=open>Open tasks</button>
            <ul id=tasks></ul><output id=count></output>
        </main>
        <script>
            const tasks=[{name:"Water",done:false},{name:"Prune",done:true},{name:"Plant",done:false}];
            const list=document.querySelector("#tasks"), count=document.querySelector("output");
            let openOnly=false;
            function render() {
                const items=[];
                for(let i=0;i<tasks.length;i++) {
                    const task=tasks[i];
                    if(openOnly && task.done) continue;
                    const item=document.createElement("li");
                    item.className=task.done?"done":"open";
                    const button=document.createElement("button");
                    button.id="task"+i;
                    button.appendChild(document.createTextNode(task.name));
                    item.appendChild(button);
                    items.push(item);
                }
                list.replaceChildren(...items);
                count.textContent=list.querySelectorAll(":scope > li.open").length+" open";
            }
            document.getElementById("all").addEventListener("click",()=>{openOnly=false;render()});
            document.getElementById("open").addEventListener("click",()=>{openOnly=true;render()});
            list.addEventListener("click",e=>{
                const target=e.target.closest("li > button");
                if(!target || e.currentTarget!==list) throw 1;
                const task=tasks[+target.id.slice(4)];
                task.done=!task.done;
                render();
                if(target.closest("ul")!==null) throw 2;
            });
            render();
        </script>
    "##,&mut h).unwrap().unwrap();
    let budget = Budget::new(8 << 20).unwrap();
    let mut doc = session.snapshot(&budget).unwrap();
    let count = by_id(&doc, "count");
    let list = by_id(&doc, "tasks");
    let attached = |doc: &Document, id: &str| {
        dom::descendants(doc, list)
            .find(|(_, n)| n.element().and_then(|e| e.attribute("id")) == Some(id))
            .map(|(id, _)| id)
    };
    let old = attached(&doc, "task0").unwrap();
    for (target, shown, text) in [
        ("open", 2, "2 open"),
        ("task0", 1, "1 open"),
        ("task2", 0, "0 open"),
        ("all", 3, "0 open"),
        ("task1", 3, "1 open"),
        ("open", 1, "1 open"),
    ] {
        let id = attached(&doc, target).unwrap_or_else(|| by_id(&doc, target));
        assert!(!session.click(&mut h, id).unwrap());
        assert!(session.dirty());
        doc = session.snapshot(&budget).unwrap();
        assert!(!session.dirty());
        assert_eq!(doc.children(list).count(), shown);
        assert_eq!(first(&doc, count), text);
        assert_eq!(session.errors(), 0);
    }
    assert!(!session.click(&mut h, old).unwrap());
    assert!(!session.dirty());
    assert_eq!(session.errors(), 0);
}

#[test]
fn failed_conversion_and_fragment_queries() {
    let mut p = page("<div><i></i></div><b></b>", false);
    run(
        &mut p,
        r#"
        const d=document,a=d.querySelector("div"),b=d.querySelector("b");
        function fails(f) {try{f()}catch(e){if(e instanceof TypeError)return}throw 1}
        fails(()=>d.replaceChildren("x","y"));
        fails(()=>a.replaceChildren("x",d));
    "#,
    );
    assert!(!p.dirty());
    run(
        &mut p,
        r#"
        fails(()=>a.replaceChildren(b,a));
        if(!a.matches(":scope") || a.matches(":root")) throw 2;
        if(a.parentElement!==null || a.parentNode.nodeType!==11 || a.parentNode!==b.parentNode) throw 3;
        if(a.previousElementSibling!==b || !a.matches("b + div:last-child")) throw 4;
        const i=a.querySelector(":scope > i");
        if(!i || i.closest("div")!==a || a.querySelectorAll("*").length!==1) throw 5;
        const fragment=a.parentNode;
        d.body.appendChild(fragment);
        if(d.body.firstChild!==b || d.body.lastChild!==a) throw 6;
    "#,
    );
    assert!(p.dirty());
    p.snapshot(&Budget::new(2 << 20).unwrap()).unwrap();
    let before = p.dom.tree.live_nodes();
    run(&mut p, r#"fails(()=>a.replaceChildren("x",fragment,d));"#);
    assert_eq!(p.dom.tree.live_nodes(), before);
    assert!(!p.dirty());
}

#[test]
fn character_data_and_element_names() {
    let mut p = page("<!doctype html><svg></svg>", false);
    run(
        &mut p,
        r#"
        const t=document.createTextNode("a");
        t.data=null;
        if(t.data!=="") throw 1;
        t.data=undefined;
        if(t.data!=="undefined") throw 2;
        const svg=document.querySelector("svg");
        if(svg.tagName!=="svg" || svg.localName!=="svg" || svg.nodeName!=="svg") throw 3;
        if("nextElementSibling" in document.firstChild || "previousElementSibling" in document) throw 4;
        for(const name of [":a","_","Éléphant"]) if(document.createElement(name).localName!==name)throw 5;
        let refused=false;
        try{document.createElement("a".repeat(1025))}catch(e){refused=e instanceof RangeError}
        if(!refused) throw 6;
    "#,
    );
}

mod storage;

mod fetch;

mod script;
