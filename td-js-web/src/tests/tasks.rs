//! td-js/DESIGN.md, "Suspension". The window can observe a task
//! before its first slice and can stop it between or within slices.
use super::*;
use core::cell::Cell;

#[derive(Default)]
struct Watch {
    active: Option<u64>,
    started: usize,
    suspended: usize,
    finished: usize,
    stop_at_yield: bool,
    expire: bool,
    stop: bool,
    lines: usize,
    ms: Cell<u64>,
}

impl PageHost for Watch {
    fn task_phase(&mut self, phase: TaskPhase) {
        match phase {
            TaskPhase::Started => {
                assert!(self.active.replace(self.ms.get()).is_none());
                self.started += 1;
            }
            TaskPhase::Suspended => {
                assert!(self.active.is_some());
                self.suspended += 1;
                self.stop |= self.stop_at_yield;
            }
            TaskPhase::Finished => {
                assert!(self.active.take().is_some());
                self.finished += 1;
            }
        }
    }
}

impl Host for Watch {
    fn allow_compile_strings(&self) -> bool {
        false
    }
    fn random_u64(&mut self) -> u64 {
        7
    }
    fn print(&mut self, _: StrView<'_>) {
        assert!(self.active.is_some());
        self.lines += 1;
    }
    fn wall_time_ms(&mut self) -> i64 {
        0
    }
    fn now(&mut self) -> u64 {
        self.ms.get()
    }
    fn deadline(&self) -> Option<u64> {
        (self.expire && self.active.is_some()).then_some(0)
    }
    fn cancelled(&self) -> bool {
        if let Some(start) = self.active {
            // Simulate a stop on another thread during the native callback.
            if self.lines != 0 {
                self.ms.set(self.ms.get() + 1000);
                return self.ms.get() - start >= SLOW_TASK_MS;
            }
        }
        self.stop
    }
}

fn options() -> EngineOptions {
    EngineOptions {
        hash_key: [11, 23],
        stress: false,
        verify: true,
        print: true,
    }
}

#[test]
fn task_spans_microtasks_and_detached_collection() {
    let mut p = page("<p id=x></p>", false);
    let mut h = Watch::default();
    let source = br#"
        queueMicrotask(()=>{
            document.getElementById('x').textContent='job';
            for(let i=0;i<80;i++) document.createElement('input');
        });
        throw 1;
    "#;
    assert_eq!(
        p.run_script(&mut h, source, u64::MAX),
        Ok(Outcome::Suspended)
    );
    assert_eq!(p.collecting, Some(Outcome::Threw));
    assert_eq!((h.started, h.suspended, h.finished), (1, 1, 0));
    assert_eq!(p.resume(&mut h, u64::MAX), Ok(Outcome::Threw));
    assert_eq!((h.started, h.suspended, h.finished), (1, 1, 1));
    let doc = p.document();
    assert_eq!(first(doc, by_id(doc, "x")), "job");
}

#[test]
fn session_can_be_stopped_between_slices_through_storage() {
    let mut store = Storage::new(&Budget::new(16 << 20).unwrap()).unwrap();
    let mut h = Watch::default();
    let mut session = store
        .load(
            "https://a.example",
            0,
            r#"<script>
        let count=0;
        for (let i=0;i<20000;i++) count++;
        queueMicrotask(()=>localStorage.n=count);
        window.onload=()=>{
            if(localStorage.n!=='20000')throw 1;
            setTimeout(()=>{for(let i=0;i<20000;i++)count++},100);
        }
        </script>"#,
            &Budget::new(32 << 20).unwrap(),
            options(),
            &mut h,
        )
        .unwrap()
        .unwrap();
    // One script, DOMContentLoaded, readystatechange and load.
    assert_eq!(session.errors(), 0);
    assert_eq!((h.started, h.finished), (4, 4));
    assert!(h.suspended > 0);
    assert_eq!(session.run_due_timer(&mut store, &mut h), Ok(false));
    assert_eq!((h.started, h.finished), (4, 4));
    let yields = h.suspended;
    h.stop_at_yield = true;
    h.ms.set(100);
    assert_eq!(
        session.run_due_timer(&mut store, &mut h),
        Err(Termination::Cancelled)
    );
    assert_eq!((h.started, h.suspended, h.finished), (5, yields + 1, 5));
    h.stop = false;
    assert!(session.snapshot(&Budget::new(2 << 20).unwrap()).is_err());
    assert_eq!(
        session.run_due_timer(&mut store, &mut h),
        Err(Termination::Cancelled)
    );
    assert_eq!((h.started, h.finished), (5, 5));
}

#[test]
fn invalid_transitions_and_early_cancellation_keep_task_pairs() {
    let mut h = Watch::default();
    let mut idle = page("", false);
    assert!(idle.resume(&mut h, 1).is_err());
    assert_eq!((h.started, h.finished), (0, 0));
    let mut busy = page("", false);
    assert_eq!(
        busy.run_script(&mut h, b"while(true){}", 1),
        Ok(Outcome::Suspended)
    );
    assert!(busy.run_script(&mut h, b"1", 1).is_err());
    assert_eq!((h.started, h.finished), (1, 1));
    let mut fresh = page("", false);
    h.stop = true;
    assert_eq!(
        fresh.run_script(&mut h, b"1", 1),
        Err(Termination::Cancelled)
    );
    assert_eq!((h.started, h.finished), (2, 2));
}

#[test]
fn task_start_is_visible_while_a_native_callback_holds_the_slice() {
    let mut h = Watch::default();
    let b = Budget::new(32 << 20).unwrap();
    let limits = ParseLimits::default();
    let (doc, _) = parse_with_options("", limits, &b, ParseOptions { scripting: true });
    let mut p = Page::new(doc.unwrap(), limits, options(), &mut h).unwrap();
    let script = br#"[1].forEach(()=>{print('entered');for(let i=0;i<100000;i++){}print('done')})"#;
    assert_eq!(
        p.run_script(&mut h, script, 8192),
        Err(Termination::Cancelled)
    );
    assert_eq!(h.lines, 1);
    assert_eq!(h.ms.get(), SLOW_TASK_MS);
    assert_eq!((h.started, h.suspended, h.finished), (1, 0, 1));
}

#[test]
fn worker_intervals_cover_setup_and_deadline() {
    let b = Budget::new(32 << 20).unwrap();
    let mut h = Watch::default();
    let mut p = Session::prepare_scripts(
        "<script>new Worker('x');new Worker('x')</script>",
        &b,
        &mut h,
        false,
        "https://a.example/",
    )
    .unwrap()
    .unwrap();
    assert!(p
        .enable_workers(&[WorkerScript {
            url: "https://a.example/x",
            source: "1"
        }])
        .unwrap());
    let mut s = p.start(options(), &mut h).unwrap();
    let n = h.finished;
    assert!(s.run_worker_slice(&mut h).unwrap());
    assert_eq!((h.started, h.finished), (n + 1, n + 1));
    h.expire = true;
    assert_eq!(s.run_worker_slice(&mut h), Err(Termination::Deadline));
    assert!(!s.worker_pending());
    assert_eq!((h.started, h.finished), (n + 2, n + 2));
}
