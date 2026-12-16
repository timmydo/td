//! Single-page application regression for HTML animation frames and
//! session history, DOM §§2, 4.3 and the detached-tree publication contract.
use super::*;
use std::time::Instant;

const APP: &str = r#"<input type=search id=q><main id=rows></main>
<p id=status>idle</p><p id=selection>none</p><p id=route>home</p>
<script>
const q=document.getElementById("q"), rows=document.getElementById("rows");
const statusLine=document.getElementById("status"), selection=document.getElementById("selection");
let live=0, renders=0;
customElements.define("x-result",class extends HTMLElement {
    connectedCallback(){live++}
    disconnectedCallback(){live--}
});
new MutationObserver(()=>{
    statusLine.textContent=q.value+":"+live+":"+rows.childElementCount+":"+ ++renders;
}).observe(rows,{childList:true});
addEventListener("popstate",e=>{
    document.getElementById("route").textContent=e.state.query;
});
q.addEventListener("input",()=>{
    const query=q.value;
    queueMicrotask(()=>{
        history.pushState({query},"","?q="+query);
        requestAnimationFrame(()=>{
            const data=new Uint8Array(512*1024);
            data[0]=query.length;
            const page=structuredClone(data,{transfer:[data.buffer]});
            if(data.length!==0)throw 1;
            const next=document.createDocumentFragment();
            for(let i=0;i<24;i++){
                const row=document.createElement("x-result");
                const field=document.createElement("input");
                field.value=query+"-"+i;
                row.append(field," result");
                row.addEventListener("click",e=>{
                    e.preventDefault();
                    Promise.resolve().then(()=>{
                        selection.textContent=row.firstChild.value+":"+page[0];
                    });
                });
                next.appendChild(row);
            }
            rows.replaceChildren(next);
        });
    });
});
</script>"#;

struct Window<'a> {
    script: &'a Budget,
    isolated: bool,
    script_max: usize,
    ms: u64,
    tasks: usize,
    yields: usize,
}
impl Window<'_> {
    fn used(&self) -> usize {
        self.script.used()
            + if self.isolated {
                super::isolate::site_bytes()
            } else {
                0
            }
    }
}
impl Host for Window<'_> {
    fn allow_compile_strings(&self) -> bool {
        false
    }
    fn random_u64(&mut self) -> u64 {
        7
    }
    fn print(&mut self, _: StrView<'_>) {}
    fn wall_time_ms(&mut self) -> i64 {
        self.ms as i64
    }
    fn now(&mut self) -> u64 {
        self.ms
    }
    fn deadline(&self) -> Option<u64> {
        None
    }
    fn cancelled(&self) -> bool {
        false
    }
}
impl PageHost for Window<'_> {
    fn has_history(&self) -> bool {
        true
    }
    fn task_phase(&mut self, phase: TaskPhase) {
        self.script_max = self.script_max.max(self.used());
        match phase {
            TaskPhase::Started => self.tasks += 1,
            TaskPhase::Suspended => self.yields += 1,
            TaskPhase::Finished => (),
        }
    }
}

struct Site(u64);
impl Drop for Site {
    fn drop(&mut self) {
        super::isolate::release(self.0);
    }
}

fn exercise<const ROUNDS: usize>(isolated: bool) {
    let script = Budget::new(32 << 20).unwrap();
    let tree = Budget::new(4 << 20).unwrap();
    let empty = (script.used(), tree.used());
    let mut host = Window {
        script: &script,
        isolated,
        script_max: 0,
        ms: 0,
        tasks: 0,
        yields: 0,
    };
    let empty_site = isolated.then(super::isolate::empty_site_bytes);
    let site = isolated.then_some(0x535041).map(Site);
    let mut prepared =
        Session::prepare_scripts(APP, &script, &mut host, false, "https://app.test/search")
            .unwrap()
            .unwrap();
    if let Some(Site(key)) = &site {
        prepared.isolate(crate::isolate::Link {
            key: *key,
            call: super::isolate::relay,
        });
    }
    let mut session = prepared
        .start(
            EngineOptions {
                hash_key: [17, 20],
                stress: false,
                verify: false,
                print: false,
            },
            &mut host,
        )
        .unwrap();
    assert_eq!(session.errors(), 0);
    let mut tree_max = 0;
    let mut publish = |session: &mut Session, previous: Option<&Document>| {
        if previous.is_some() {
            assert!(session.dirty());
        }
        let next = session.snapshot_over(&tree, previous).unwrap();
        assert!(!session.dirty());
        tree_max = tree_max.max(tree.used());
        next
    };
    let mut snapshot = publish(&mut session, None);
    let live_nodes = snapshot.nodes().count() + 24 * 3;
    let query = by_id(&snapshot, "q");
    let rows = by_id(&snapshot, "rows");
    let status = by_id(&snapshot, "status");
    let selection = by_id(&snapshot, "selection");
    let route = by_id(&snapshot, "route");
    let baseline = host.used();
    host.script_max = baseline;
    host.tasks = 0;
    host.yields = 0;
    let mut previous = None;
    let mut times = [0u128; ROUNDS];
    for (index, time) in times.iter_mut().enumerate() {
        let start = Instant::now();
        let i = index + 1;
        let value = format!("term{i}");
        session
            .input(&mut host, query, Control::Text(&value), Some(&value))
            .unwrap();
        assert_eq!(session.next_timer_ms(), Some(host.ms + 16));
        host.ms += 16;
        assert!(session.run_due_timer(&mut host).unwrap());
        assert_eq!(session.errors(), 0, "frame {i}");
        let next = publish(&mut session, Some(&snapshot));
        assert_eq!(next.nodes().count(), live_nodes, "frame {i}");
        assert_eq!(first(&next, status), format!("{value}:24:24:{i}"));
        if let Some((old, field)) = previous {
            assert!(snapshot.node(old).is_some());
            assert!(next.node(old).is_none());
            assert!(session.control(field).is_none());
        }
        let row = next.node(rows).unwrap().first_child().unwrap();
        let field = next.node(row).unwrap().first_child().unwrap();
        assert!(
            matches!(session.control(field), Some(Control::Text(text)) if text == format!("{value}-0"))
        );
        previous = Some((row, field));
        assert!(session.click(&mut host, row).unwrap());
        snapshot = publish(&mut session, Some(&next));
        drop(next);
        let selected = format!("{value}-0:{}", value.len());
        assert_eq!(first(&snapshot, selection), selected);
        if i % 16 == 0 {
            assert!(session.traverse(&mut host, -1).unwrap());
            let back = publish(&mut session, Some(&snapshot));
            assert_eq!(first(&back, route), format!("term{}", i - 1));
            assert_eq!(first(&back, selection), selected);
            assert!(session.traverse(&mut host, 1).unwrap());
            snapshot = publish(&mut session, Some(&back));
            assert_eq!(first(&snapshot, route), value);
            assert_eq!(first(&snapshot, selection), selected);
        }
        let history = session.history().unwrap();
        assert_eq!((history.back, history.forward), (i.min(63), 0));
        assert_eq!(history.url, format!("https://app.test/search?q={value}"));
        assert_eq!(session.errors(), 0, "interaction {i}");
        assert_eq!(session.next_timer_ms(), None);
        *time = start.elapsed().as_micros();
    }
    times.sort_unstable();
    let percentile = |percent: usize| times.get((percent * ROUNDS).div_ceil(100) - 1).unwrap();
    eprintln!(
        "isolated={isolated} rounds={ROUNDS} tasks={} yields={} p50_us={} p95_us={} \
         initial_script_bytes={baseline} max_sampled_script_bytes={} \
         final_script_bytes={} max_snapshot_bytes={tree_max} nodes={live_nodes}",
        host.tasks,
        host.yields,
        percentile(50),
        percentile(95),
        host.script_max,
        host.used()
    );
    assert_eq!(host.tasks, 3 * ROUNDS + 2 * (ROUNDS / 16));
    // Each task sequence transfers 512 KiB into listeners on disposable
    // rows. Keep a margin for the realm's arenas and bounded history.
    assert!(host.script_max <= baseline + (8 << 20));
    drop(snapshot);
    drop(session);
    drop(site);
    assert_eq!((script.used(), tree.used()), empty);
    if let Some(before) = empty_site {
        assert_eq!(super::isolate::site_bytes(), before);
    }
}

#[test]
fn interactive_rerenders_release_old_pages() {
    exercise::<80>(false);
}

#[test]
fn interactive_rerenders_in_isolated_realm() {
    exercise::<80>(true);
}

#[test]
#[ignore = "extended interactive memory and timing measurement"]
fn sustained_interaction() {
    exercise::<1024>(false);
}
