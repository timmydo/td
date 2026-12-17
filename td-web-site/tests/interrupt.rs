#![forbid(unsafe_code)]
#![allow(clippy::unwrap_used)]

use std::io::{self, Read, Write};
use std::sync::{Condvar, Mutex};
use std::time::{Duration, Instant};
use td_alloc::Budget;
use td_js::{Host, StrView};
use td_js_web::{
    content::{FromPeer, Header, Message, Packet, Sites, HEADER},
    PageHost, TaskPhase,
};
use td_page::view::Pane;
use td_web_content::{enter, Channel, Process, Reader, Writer};
use td_web_site::{
    control::{Activity, Command, Control},
    Site,
};

struct Clock<'a>(Instant, &'a Activity);
impl Host for Clock<'_> {
    fn allow_compile_strings(&self) -> bool {
        false
    }
    fn print(&mut self, _: StrView<'_>) {}
    fn wall_time_ms(&mut self) -> i64 {
        0
    }
    fn random_u64(&mut self) -> u64 {
        34
    }
    fn now(&mut self) -> u64 {
        self.0.elapsed().as_millis() as u64
    }
    fn deadline(&self) -> Option<u64> {
        None
    }
    fn cancelled(&self) -> bool {
        self.1.cancelled()
    }
}
impl PageHost for Clock<'_> {
    fn task_phase(&mut self, phase: TaskPhase) {
        let now = self.now();
        self.1.phase(phase, now)
    }
}

fn send(writer: &mut impl Write, p: Packet<'_>) -> io::Result<()> {
    for part in [p.header.as_slice(), p.first, p.second] {
        writer.write_all(part)?;
    }
    Ok(())
}

struct Shared<'a> {
    state: Mutex<(Control<'a>, Writer)>,
    work: Condvar,
    epoch: Instant,
}

impl Shared<'_> {
    fn read(&self, reader: &mut Reader, mut bytes: &mut [u8]) -> io::Result<bool> {
        let len = bytes.len();
        while !bytes.is_empty() {
            match reader.read(bytes) {
                Ok(0) if len == bytes.len() => return Ok(false),
                Ok(0) => return Err(io::ErrorKind::UnexpectedEof.into()),
                Ok(n) => bytes = bytes.get_mut(n..).unwrap(),
                Err(e)
                    if matches!(
                        e.kind(),
                        io::ErrorKind::WouldBlock
                            | io::ErrorKind::TimedOut
                            | io::ErrorKind::Interrupted
                    ) => {}
                Err(e) => return Err(e),
            }
            let mut state = self.state.lock().unwrap();
            if state.0.closed() {
                return Err(io::ErrorKind::BrokenPipe.into());
            }
            if let Some(warning) = state
                .0
                .warning(self.epoch.elapsed().as_millis() as u64, 100)
                .map_err(|_| io::ErrorKind::InvalidData)?
            {
                send(&mut state.1, warning)?;
            }
        }
        Ok(true)
    }

    fn receive(&self, reader: &mut Reader, b: &Budget) -> io::Result<()> {
        loop {
            let mut bytes = [0; HEADER];
            if !self.read(reader, &mut bytes)? {
                return Ok(());
            }
            let mut cmd = Command::new(b, &bytes).map_err(|_| io::ErrorKind::InvalidData)?;
            if !self.read(reader, cmd.body())? {
                return Err(io::ErrorKind::UnexpectedEof.into());
            }
            self.state
                .lock()
                .unwrap()
                .0
                .submit(cmd)
                .map_err(|_| io::ErrorKind::InvalidData)?;
            self.work.notify_one();
        }
    }

    fn render(&self, activity: &Activity, b: &Budget) -> io::Result<()> {
        let pane = Pane {
            rect: td_draw::Rect {
                x: 0,
                y: 0,
                width: 400,
                height: 300,
            },
            inset: 0,
            scale: 1,
            zoom: Default::default(),
            line: 16,
        };
        let mut site = Site::new(b, 2, 56 << 20, pane).map_err(|_| io::ErrorKind::OutOfMemory)?;
        let mut host = Clock(self.epoch, activity);
        let mut output = [0; 4096];
        loop {
            let cmd = {
                let mut state = self.state.lock().unwrap();
                loop {
                    if state.0.closed() {
                        return Ok(());
                    }
                    if let Some(cmd) = state.0.take() {
                        break cmd;
                    }
                    state = self.work.wait(state).unwrap();
                }
            };
            let reply = site
                .handle(
                    cmd.frame().map_err(|_| io::ErrorKind::InvalidData)?,
                    &mut host,
                    activity.flag(),
                    &mut output,
                )
                .map_err(|_| io::ErrorKind::InvalidData)?;
            let mut state = self.state.lock().unwrap();
            if state
                .0
                .finish(&cmd)
                .map_err(|_| io::ErrorKind::InvalidData)?
            {
                if let Some(reply) = reply {
                    send(&mut state.1, reply)?;
                }
            }
        }
    }
}

fn child(channel: Channel) -> i32 {
    let b = Budget::new(128 << 20).unwrap();
    let activity = Activity::default();
    let (mut reader, writer) = channel.split();
    let shared = Shared {
        state: Mutex::new((Control::new(&b, 8, &activity).unwrap(), writer)),
        work: Condvar::new(),
        epoch: Instant::now(),
    };
    std::thread::scope(|scope| {
        let renderer = std::thread::Builder::new()
            .stack_size(8 << 20)
            .spawn_scoped(scope, || {
                let result = shared.render(&activity, &b);
                shared.state.lock().unwrap().0.close();
                result
            })
            .unwrap();
        let result = shared.receive(&mut reader, &b);
        shared.state.lock().unwrap().0.close();
        shared.work.notify_one();
        if renderer.join().unwrap().is_ok() && result.is_ok() {
            0
        } else {
            3
        }
    })
}

fn main() {
    enter(child);
    let b = Budget::new(1 << 20).unwrap();
    let mut sites = Sites::new(&b, 1).unwrap();
    const URL: &str = "https://one.test/";
    let (mut busy, load) = sites
        .load(
            URL,
            "<script>[1].forEach(()=>{while(true){}})</script>",
            |peer| {
                let process = Process::spawn_with_poll(Duration::from_millis(20)).unwrap();
                process.set_timeout(Duration::from_secs(15)).unwrap();
                Some((peer, Some(process)))
            },
        )
        .unwrap();
    let (source, process) = sites.process(busy.peer()).unwrap();
    let source = source.try_clone().unwrap();
    let mut process = process.take().unwrap();
    send(&mut process, load).unwrap();
    let mut bytes = [0; HEADER];
    process.read_exact(&mut bytes).unwrap();
    let parse = |bytes: &[u8]| {
        Header::parse(bytes, FromPeer::Site)
            .unwrap()
            .decode(&[])
            .unwrap()
    };
    assert_eq!(
        sites.accept(&source, &mut busy, parse(&bytes)),
        Ok(Message::Slow)
    );

    // Stop must reach a native callback even after a second load queues.
    let (mut other, load) = sites
        .load(URL, "<script>setTimeout(()=>{},0)</script>", |_| None)
        .unwrap();
    send(&mut process, load).unwrap();
    send(&mut process, sites.begin(&mut busy, Message::Stop).unwrap()).unwrap();
    send(&mut process, sites.release(busy).unwrap()).unwrap();
    process.read_exact(&mut bytes).unwrap();
    let mut message = sites.accept(&source, &mut other, parse(&bytes)).unwrap();
    if message == Message::Slow {
        process.read_exact(&mut bytes).unwrap();
        message = sites.accept(&source, &mut other, parse(&bytes)).unwrap();
    }
    assert_eq!(
        message,
        Message::Done {
            dirty: true,
            prevented: false,
            wait_ms: Some(0)
        }
    );
    send(&mut process, sites.release(other).unwrap()).unwrap();
    assert!(process.finish().unwrap().success());

    // A partial header and a complete header missing its load body
    // both fail the channel instead of reporting orderly shutdown.
    let header = td_js_web::content::Frame {
        document: 1,
        request: 1,
        message: Message::Load {
            url: URL,
            markup: "x",
        },
    }
    .encode()
    .unwrap()
    .header;
    for prefix in [header.get(..13).unwrap(), header.as_slice()] {
        let mut process = Process::spawn_with_poll(Duration::from_millis(20)).unwrap();
        process.write_all(prefix).unwrap();
        assert_eq!(process.finish().unwrap().code(), Some(3));
    }
}
