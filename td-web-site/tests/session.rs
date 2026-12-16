#![forbid(unsafe_code)]
#![allow(clippy::unwrap_used, clippy::panic)]

use std::io::{self, Read, Write};
use std::time::{Duration, Instant};
use td_alloc::Budget;
use td_draw::Primitive;
mod support;
use support::{pane, surface, Clock};
use td_js_web::content::{self, FromPeer, Header, Message, Packet, Peer, Route, Sites};
use td_page::paint::stream;
use td_web_content::{enter, Channel, Process};
use td_web_site::Site;

fn write(to: &mut impl Write, packet: Packet<'_>) {
    for part in [packet.header.as_slice(), packet.first, packet.second] {
        to.write_all(part).unwrap();
    }
}

struct Timed<'a>(&'a mut Process, Instant);

impl Timed<'_> {
    fn arm(&self) -> io::Result<()> {
        self.0.set_timeout(
            Duration::from_secs(20)
                .checked_sub(self.1.elapsed())
                .filter(|d| !d.is_zero())
                .ok_or(io::ErrorKind::TimedOut)?,
        )
    }
}
impl Read for Timed<'_> {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        self.arm()?;
        self.0.read(out)
    }
}
impl Write for Timed<'_> {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        self.arm()?;
        self.0.write(data)
    }
    fn flush(&mut self) -> io::Result<()> {
        self.arm()?;
        self.0.flush()
    }
}

const EXIT: Message<'static> = Message::Click { x: -1, y: -1 };

fn child(mut channel: Channel) -> i32 {
    let b = Budget::new(128 << 20).unwrap();
    let mut input = td_alloc::BudgetVec::filled(&b, 4096, 0u8).unwrap();
    let mut output = td_alloc::BudgetVec::filled(&b, 64 << 10, 0u8).unwrap();
    let mut clock = Clock::new();
    let mut site = Site::new(&b, 2, 56 << 20, pane()).unwrap();
    loop {
        let mut bytes = [0; content::HEADER];
        match channel.read(&mut bytes) {
            Ok(0) => return 0,
            Ok(n) => {
                if channel.read_exact(bytes.get_mut(n..).unwrap()).is_err() {
                    return 2;
                }
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(_) => return 2,
        }
        let h = Header::parse(&bytes, FromPeer::Window).unwrap();
        let body = input.get_mut(..h.body_len()).unwrap();
        if channel.read_exact(body).is_err() {
            return 2;
        }
        let frame = h.decode(body).unwrap();
        clock.renew();
        if frame.message == EXIT {
            return 42;
        }
        if let Some(reply) = site
            .handle(
                frame,
                &mut clock,
                &std::sync::atomic::AtomicBool::new(false),
                &mut output,
            )
            .unwrap()
        {
            write(&mut channel, reply);
        }
    }
}

struct Link {
    source: Peer,
    process: Option<Process>,
}

fn launch(source: Peer) -> Option<Link> {
    let process = Process::spawn().unwrap();
    Some(Link {
        source,
        process: Some(process),
    })
}

fn exchange<'a>(
    sites: &mut Sites<Link>,
    route: &mut Route,
    packet: Packet<'_>,
    out: &'a mut [u8],
) -> Message<'a> {
    let link = sites.process(route.peer()).unwrap();
    let peer = link.source.try_clone().unwrap();
    let process = link.process.as_mut().unwrap();
    let start = Instant::now();
    let mut process = Timed(process, start);
    write(&mut process, packet);
    let mut bytes = [0; content::HEADER];
    process.read_exact(&mut bytes).unwrap();
    let h = Header::parse(&bytes, FromPeer::Site).unwrap();
    sites.admit(&peer, route, h).unwrap();
    let body = out.get_mut(..h.body_len()).unwrap();
    let proc = sites.process(&peer).unwrap().process.as_mut().unwrap();
    Timed(proc, start).read_exact(body).unwrap();
    sites.accept(&peer, route, h.decode(body).unwrap()).unwrap()
}

fn check_paint(sites: &mut Sites<Link>, route: &mut Route, want: &str) {
    let packet = sites.begin(route, Message::Paint).unwrap();
    let mut output = [0; 64 << 10];
    let Message::Painted(bytes) = exchange(sites, route, packet, &mut output) else {
        panic!("expected the paint reply");
    };
    let request = stream::Request {
        ticket: route.request(),
        surface: surface(),
        pane: pane().rect,
        damage: pane().rect,
    };
    let mut text = String::new();
    stream::replay(
        bytes,
        request,
        |_| false,
        |draw| {
            if let Primitive::Glyph { scalar, .. } = draw.primitive {
                text.push(scalar)
            }
        },
    )
    .unwrap();
    assert_eq!(text, want);
}

fn main() {
    enter(child);
    let b = Budget::new(1 << 20).unwrap();
    let mut sites = Sites::new(&b, 2).unwrap();
    let markup = r#"<style>body{margin:0}div{height:80px}</style><body><div id=x></div>
        <script>const n=document.getElementById("x");n.textContent="First";
        n.onclick=e=>{e.preventDefault();n.textContent="Next";setTimeout(()=>n.textContent="Last",0)};
        </script>"#;
    let url = "https://one.test/";
    let (mut a, load) = sites.load(url, markup, launch).unwrap();
    let ready = Message::Done {
        dirty: true,
        prevented: false,
        wait_ms: None,
    };
    assert_eq!(exchange(&mut sites, &mut a, load, &mut []), ready);
    let (mut other, load) = sites.load("https://two.test/", markup, launch).unwrap();
    assert_eq!(exchange(&mut sites, &mut other, load, &mut []), ready);
    check_paint(&mut sites, &mut a, "First");
    let (mut sibling, load) = sites
        .load("https://one.test:8443/", markup, |_| None)
        .unwrap();
    assert_eq!(exchange(&mut sites, &mut sibling, load, &mut []), ready);
    let (mut excess, load) = sites.load(url, markup, |_| None).unwrap();
    assert_eq!(
        exchange(&mut sites, &mut excess, load, &mut []),
        Message::Failed
    );
    let release = sites.release(excess).unwrap();
    write(
        &mut Timed(
            sites.process(a.peer()).unwrap().process.as_mut().unwrap(),
            Instant::now(),
        ),
        release,
    );
    let click = sites
        .begin(&mut a, Message::Click { x: 12, y: 12 })
        .unwrap();
    assert_eq!(
        exchange(&mut sites, &mut a, click, &mut []),
        Message::Done {
            dirty: true,
            prevented: true,
            wait_ms: Some(0)
        }
    );
    check_paint(&mut sites, &mut a, "Next");
    let timer = sites.begin(&mut a, Message::Timer).unwrap();
    assert_eq!(exchange(&mut sites, &mut a, timer, &mut []), ready);
    check_paint(&mut sites, &mut a, "Last");
    check_paint(&mut sites, &mut sibling, "First");
    let release = sites.release(sibling).unwrap();
    write(
        &mut Timed(
            sites.process(a.peer()).unwrap().process.as_mut().unwrap(),
            Instant::now(),
        ),
        release,
    );
    let (mut reusing, load) = sites.load(url, markup, |_| None).unwrap();
    assert_eq!(exchange(&mut sites, &mut reusing, load, &mut []), ready);
    check_paint(&mut sites, &mut reusing, "First");
    // Deliberately lose one site without a reply.
    let failing = sites.begin(&mut a, EXIT).unwrap();
    let mut process = sites.process(a.peer()).unwrap().process.take().unwrap();
    let mut wire = Timed(&mut process, Instant::now());
    write(&mut wire, failing);
    assert_eq!(
        wire.read_exact(&mut [0; content::HEADER])
            .unwrap_err()
            .kind(),
        io::ErrorKind::UnexpectedEof
    );
    assert_eq!(process.finish().unwrap().code(), Some(42));
    assert!(sites.disconnected(a.peer()));
    assert!(sites.process(a.peer()).is_err());
    assert!(sites.begin(&mut a, Message::Timer).is_err());
    let lost = a.document();
    assert!(sites.release(a).is_err());
    assert!(sites.begin(&mut reusing, Message::Paint).is_err());
    check_paint(&mut sites, &mut other, "First");
    let (mut again, load) = sites.load(url, markup, launch).unwrap();
    assert_eq!(exchange(&mut sites, &mut again, load, &mut []), ready);
    assert_ne!(lost, again.document());
    check_paint(&mut sites, &mut again, "First");
    for route in [again, other] {
        let peer = route.peer().try_clone().unwrap();
        let release = sites.release(route).unwrap();
        let mut process = sites.process(&peer).unwrap().process.take().unwrap();
        write(&mut Timed(&mut process, Instant::now()), release);
        assert!(process.finish().unwrap().success());
    }
}
