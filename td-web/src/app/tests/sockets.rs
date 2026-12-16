//! The service's end of a secure socket is a deterministic text and
//! binary echo. Policy, admission, workers and event dispatch are real.
use super::*;
use crate::subresource::socket::{Connection, Wire};
use td_fetch_client::SocketMessage;

const DOC: &str = "https://example.org/site/index.html";
const NEXT: &str = "https://example.org/next";

#[derive(Default)]
struct Echo {
    no_reply: bool,
    sent: std::collections::VecDeque<(u8, Vec<u8>)>,
}

impl Wire for Echo {
    fn send(&mut self, msg: SocketMessage<'_>, _: &Connection) -> Option<()> {
        self.sent.push_back(match msg {
            SocketMessage::Close {
                code: None,
                reason: "",
            } if self.no_reply => return Some(()),
            SocketMessage::Close {
                code: None,
                reason: "",
            } => (9, Vec::new()),
            SocketMessage::Text(s) => (1, s.as_bytes().to_vec()),
            SocketMessage::Bytes(data) => (2, data.to_vec()),
            SocketMessage::Close {
                code: Some(3001),
                reason: "done",
            } => (8, Vec::new()),
            _ => return None,
        });
        Some(())
    }

    fn receive<'a>(&mut self, out: &'a mut [u8]) -> Option<Option<SocketMessage<'a>>> {
        let Some((kind, data)) = self.sent.pop_front() else {
            std::thread::sleep(Duration::from_millis(1));
            return Some(None);
        };
        let view = out.get_mut(..data.len())?;
        view.copy_from_slice(&data);
        Some(Some(match kind {
            1 => SocketMessage::Text(std::str::from_utf8(view).ok()?),
            2 => SocketMessage::Bytes(view),
            9 => SocketMessage::Close {
                code: None,
                reason: "",
            },
            _ => SocketMessage::Close {
                code: Some(3001),
                reason: "done",
            },
        }))
    }
}

struct Peer {
    release: AtomicBool,
    table: Table,
    starts: Mutex<Vec<(String, String)>>,
    stopped: mpsc::Sender<bool>,
}

impl Fetcher for Peer {
    fn get(&self, url: &str, ask: Ask, cookie: &str) -> Result<Reply, String> {
        self.table.get(url, ask, cookie)
    }

    fn socket(&self, link: &Connection, origin: &str) {
        self.starts
            .lock()
            .unwrap()
            .push((origin.to_owned(), link.url().to_owned()));
        if link.url().ends_with("/opening") {
            let deadline = Instant::now() + WAIT;
            while !link.cancelled() && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(1));
            }
        } else if !link.url().ends_with("/fail") {
            let _ = link.relay(Echo {
                no_reply: link.url().ends_with("/timeout"),
                ..Echo::default()
            });
        }
        let _ = self.stopped.send(link.cancelled());
        if link.url().ends_with("/held") {
            let deadline = Instant::now() + WAIT;
            while !self.release.load(Ordering::SeqCst) && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(2));
            }
        }
    }
}

fn start(table: Table, filters: &'static str) -> (App, Arc<Peer>, mpsc::Receiver<bool>) {
    let (stopped, closed) = mpsc::channel();
    let peer = Arc::new(Peer {
        release: AtomicBool::new(false),
        table,
        starts: Mutex::default(),
        stopped,
    });
    let mut app = app_over(peer.clone());
    app.blocking =
        Blocking::new(crate::blocking::tests::given(filters), &app.window_budget).unwrap();
    app.script = true;
    app.open(DOC);
    settle(&mut app);
    (app, peer, closed)
}

fn wait(app: &mut App, want: &str) {
    let deadline = Instant::now() + WAIT;
    while Instant::now() < deadline {
        app.poll(0);
        if page_text(app).trim() == want {
            return;
        }
        if !app.current.doc.script.as_ref().is_some_and(|s| s.running()) {
            break;
        }
        std::thread::sleep(Duration::from_millis(2));
    }
    assert_eq!(page_text(app).trim(), want);
}

#[test]
fn socket_traffic_shares_a_page_with_fetch_and_timers() {
    let (mut app, peer, _) = start(
        site()
            .page(
                DOC,
                "text/html",
                r#"
    <p id=x>before</p>
    <script>
    const x=document.querySelector('#x');
    const ws=new WebSocket('live?z=1');
    let state='',timer='',api='';
    const show=()=>{
        x.textContent=state+timer+api;
        if (!(x.offsetWidth > 0)) x.textContent='missing layout';
    };
    ws.binaryType='arraybuffer';
    ws.onopen=()=>{
        ws.send('hi');
        ws.send(new Uint8Array([1,8]));
        state='open/';
        setTimeout(()=>{timer='/timer';show()},0);
        fetch('/next').then(r=>r.text()).then(s=>{api='/'+s;show()});
        show();
    };
    ws.onmessage=e=>{
        if(typeof e.data==='string')state+=e.data;
        else {state+=new Uint8Array(e.data)[1];ws.close(3001,'done')}
        show();
    };
    ws.onclose=e=>{state+='/'+e.code+'/'+e.reason+'/'+e.wasClean;show()};
    </script>"#,
            )
            .page(NEXT, "text/plain", "answer"),
        "",
    );
    wait(&mut app, "open/hi8/3001/done/true/timer/answer");
    assert_eq!(
        peer.starts.lock().unwrap().as_slice(),
        &[(
            "https://example.org".into(),
            "wss://example.org/site/live?z=1".into()
        )]
    );
    assert!(!app.current.doc.script.as_ref().unwrap().sockets.active());
}

#[test]
fn a_blocked_socket_and_a_failed_handshake_both_report_abnormal_closure() {
    let (mut app, peer, _) = start(
        site().page(
            DOC,
            "text/html",
            r#"
    <p id=x>before</p><script>
    const x=document.querySelector('#x');
    let hits=0, closed=0;
    for (const url of ['block','fail']){
        let s=new WebSocket(url);
        s.onerror=()=>hits++;
        s.onclose=e=>{closed+=e.code;x.textContent=hits+'/'+closed};
    }
    </script>"#,
        ),
        "|wss://example.org/site/block|$websocket\n",
    );
    wait(&mut app, "2/2012");
    assert_eq!(
        peer.starts.lock().unwrap().as_slice(),
        &[(
            "https://example.org".into(),
            "wss://example.org/site/fail".into()
        )]
    );
    assert_eq!(app.current.tally.as_ref().unwrap().count(), 1);
}

#[test]
fn early_close_never_connects() {
    let (mut app, peer, _) = start(
        site().page(
            DOC,
            "text/html",
            r#"
        <p id=x>before</p><script>
        let s=new WebSocket('early');
        s.onclose=e=>document.querySelector('#x').textContent=e.code;
        s.close();
        </script>"#,
        ),
        "",
    );
    wait(&mut app, "1006");
    assert!(peer.starts.lock().unwrap().is_empty());
}

#[test]
fn opening_closes_while_another_channel_and_worker_keep_running() {
    let (mut app, peer, stopped) = start(
        site()
            .page(
                DOC,
                "text/html",
                r#"
        <p id=x>connecting</p><script>
        const x=document.querySelector('#x');
        const a=new WebSocket('opening'), b=new WebSocket('other');
        const w=new Worker('/work.js');
        let ack=false, ready=false;
        function show(){if(ack && ready)x.textContent='click';}
        b.onopen=()=>b.send('test');
        b.onmessage=e=>{ack=e.data==='test';show()};
        w.onmessage=e=>{ready=e.data==='undefined';show()};
        a.onclose=e=>x.textContent=e.code+'/'+b.readyState;
        x.addEventListener('click',()=>a.close());
        </script>"#,
            )
            .page(
                "https://example.org/work.js",
                "application/javascript",
                "postMessage(typeof WebSocket)",
            ),
        "",
    );
    wait(&mut app, "click");
    let deadline = Instant::now() + WAIT;
    while peer.starts.lock().unwrap().len() != 2 {
        assert!(Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(2));
    }
    let at = point(&app, 0, 1);
    app.click_at(at, 5000);
    wait(&mut app, "1006/1");
    assert!(stopped.recv_timeout(WAIT).unwrap());
    assert!(app.stop());
    assert!(stopped.recv_timeout(WAIT).unwrap());
}

#[test]
fn the_socket_grant_requires_https_and_no_policy() {
    let page = r#"<p id=x>before</p><script>document.querySelector('#x').textContent=typeof WebSocket</script>"#;
    let (mut app, peer, _) = start(
        site()
            .reply(
                DOC,
                200,
                &[
                    ("content-type", "text/html"),
                    ("content-security-policy", "script-src 'unsafe-inline'"),
                ],
                page.as_bytes(),
            )
            .page("http://example.org/", "text/html", page)
            .page(NEXT,"text/html",r#"<meta http-equiv="Content-Security-Policy" content="script-src 'unsafe-inline'">
              <p id=x>before</p><script>document.querySelector('#x').textContent=typeof WebSocket</script>"#),
        "",
    );
    assert_eq!(page_text(&app).trim(), "undefined");
    app.open(NEXT);
    settle(&mut app);
    assert_eq!(page_text(&app).trim(), "undefined");
    app.open("http://example.org/");
    settle(&mut app);
    assert_eq!(page_text(&app).trim(), "undefined");
    assert!(peer.starts.lock().unwrap().is_empty());
}

#[test]
fn parked_and_stopped_documents_disconnect_without_waiting_for_the_renderer() {
    for action in ["park", "escape", "navigate", "toggle", "private", "drop"] {
        let (mut app, peer, stopped) = start(
            site()
                .page(
                    DOC,
                    "text/html",
                    r#"
            <p id=x>before</p><script>
            const x=document.querySelector('#x');
            let s=new WebSocket('live');
            s.onopen=()=>x.textContent='open';
            s.onclose=e=>x.textContent=e.code;
            </script>"#,
                )
                .page(NEXT, "text/plain", "next"),
            "",
        );
        wait(&mut app, "open");
        assert_eq!(app.slots.out(), 0);
        assert_eq!(app.timer_wait(), Some(LOADING_WAIT_MS));
        let held = hold_render(&app);
        match action {
            "park" => key(&mut app, "C-t"),
            "escape" => assert!(app.stop()),
            "navigate" => app.open(NEXT),
            "toggle" => key(&mut app, "C-S-j"),
            "private" => key(&mut app, "C-S-p"),
            _ => app.show_own(Document::blank()),
        }
        assert!(stopped.recv_timeout(WAIT).unwrap(), "{action}");
        drop(held);
        if action == "park" {
            key(&mut app, "C-1");
            wait(&mut app, "1006");
        }
        assert_eq!(peer.starts.lock().unwrap().len(), 1);
    }
}

#[test]
fn reconnect_in_the_close_handler_waits_for_the_worker_slot() {
    let (mut app, peer, stopped) = start(
        site().page(
            DOC,
            "text/html",
            r#"
    <p id=x>start</p><script>
    const x=document.querySelector('#x');
    const a=new WebSocket('held');
    let count=0;
    for(const s of [a,new WebSocket('b'),new WebSocket('c'),new WebSocket('d')]) {
        s.onopen=()=>{if (++count===4) {x.textContent='full';a.close()}};
    }
    a.onclose=e=>{
        const c=new WebSocket('replacement');
        c.onopen=()=>x.textContent=e.code+'/'+e.wasClean;
        c.onerror=()=>x.textContent='no slot';
    }
    </script>"#,
        ),
        "",
    );
    wait(&mut app, "full");
    assert!(!stopped.recv_timeout(WAIT).unwrap());
    app.poll(0);
    let posted = app.current.task.is_some();
    peer.release.store(true, Ordering::SeqCst);
    assert!(!posted, "terminal event posted before slot release");
    wait(&mut app, "1005/true");
    assert_eq!(peer.starts.lock().unwrap().len(), 5);
}

#[test]
fn workers_winding_down_still_count_against_the_window() {
    let (mut app, peer, stopped) = start(
        site()
            .page(
                DOC,
                "text/html",
                r#"
    <p id=x>start</p><script>
    let count=0;
    for(const path of ['a/held','b/held','c/held','d/held']) {
        new WebSocket(path).onopen=()=>document.querySelector('#x').textContent=++count;
    }
    </script>"#,
            )
            .page(
                NEXT,
                "text/html",
                r#"
    <p id=x>start</p><script>
    new WebSocket('/fifth').onclose=e=>document.querySelector('#x').textContent=e.code;
    </script>"#,
            ),
        "",
    );
    wait(&mut app, "4");
    app.open(NEXT);
    settle(&mut app);
    wait(&mut app, "1006");
    peer.release.store(true, Ordering::SeqCst);
    for _ in 0..4 {
        assert!(stopped.recv_timeout(WAIT).unwrap());
    }
    assert_eq!(peer.starts.lock().unwrap().len(), 4);
}

#[test]
fn a_silent_peer_cannot_hold_a_local_close_forever() {
    let (mut app, _, _) = start(
        site().page(
            DOC,
            "text/html",
            r#"
    <p id=x>start</p><script>
    let s=new WebSocket('/timeout');
    s.onopen=()=>s.close();
    s.onclose=e=>document.querySelector('#x').textContent=e.code+'/'+e.wasClean;
    </script>"#,
        ),
        "",
    );
    wait(&mut app, "1006/false");
}
