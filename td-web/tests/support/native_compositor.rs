use super::mock_fetch::MockFetch;

use std::collections::BTreeMap;
use std::io::{self, Read};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use td_test_compositor::{remaining, write_until, Compositor, Controls, Directory};
use td_ui::control::{frame, hex, Decoder};

/// Every wait returns as soon as its condition holds. One request is
/// bounded by td-ui's control worker and one capture by the compositor's
/// control exchange, five seconds each; at 3840x2160 a debug build's
/// `frame` takes about a second and a capture two and a half, and on a
/// loaded host either can run out, so the comparison asks both again
/// until this deadline.
const TIMEOUT: Duration = Duration::from_secs(60);
/// The outputs td-web's pages are measured at, both at scale one,
/// the headless compositor's only scale.
const OUTPUTS: &[(usize, usize)] = &[(1920, 1200), (3840, 2160)];
const KEY_Q: u32 = 16;
const KEY_TAB: u32 = 15;
const KEY_ENTER: u32 = 28;
const KEY_LEFTCTRL: u32 = 29;

/// One td-web window, its control socket in its own runtime directory.
struct Web {
    child: Child,
    log: PathBuf,
    socket: PathBuf,
}

impl Web {
    fn start(runtime: &Directory, display: &Path, address: &str) -> Self {
        Self::launch(&runtime.0, display, address, true)
    }

    fn launch(runtime: &Path, display: &Path, address: &str, script: bool) -> Self {
        Self::launch_mode(runtime, display, address, script, false)
    }

    fn launch_mode(
        runtime: &Path,
        display: &Path,
        address: &str,
        script: bool,
        private: bool,
    ) -> Self {
        let log = runtime.join("stderr");
        let socket = runtime.join("control");
        let mut command = Command::new(env!("CARGO_BIN_EXE_td-web"));
        if private {
            command.arg("--private");
        }
        if !script {
            command.arg("--no-script");
        }
        let child = command
            .arg("--control-socket")
            .arg(&socket)
            .arg(address)
            .env_clear()
            .env("WAYLAND_DISPLAY", display)
            .env("XDG_RUNTIME_DIR", runtime)
            .env("XDG_CONFIG_HOME", runtime.join("config"))
            .env("HOME", runtime)
            .env("TMPDIR", runtime)
            // The cell face alone, as the seam's frame is painted, so the
            // window's pixels and the seam's can be held equal.
            .env("TD_UI_FACE", "bitmap")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(std::fs::File::create(&log).unwrap())
            .spawn()
            .unwrap();
        Self { child, log, socket }
    }

    fn stderr(&self) -> String {
        std::fs::read_to_string(&self.log).unwrap_or_default()
    }

    /// One request over the control socket: the reply's fields after the
    /// version and the ID.
    fn request(&self, words: &[&str]) -> Vec<String> {
        match self.try_request(words) {
            Some(fields) => fields,
            None => panic!(
                "{words:?}: no complete reply; td-web said: {}",
                self.stderr()
            ),
        }
    }

    /// `request`, or `None` when the window closed the connection with no
    /// reply, as its control worker does past its deadline.
    fn try_request(&self, words: &[&str]) -> Option<Vec<String>> {
        let deadline = Instant::now() + TIMEOUT;
        let mut stream = UnixStream::connect(&self.socket).unwrap();
        let payload = format!("1\t7\t{}", words.join("\t"));
        write_until(&mut stream, &frame(payload.as_bytes()).unwrap(), deadline).unwrap();
        let mut decoder = Decoder::default();
        let mut chunk = [0u8; 16384];
        loop {
            stream
                .set_read_timeout(Some(remaining(deadline).unwrap()))
                .unwrap();
            let count = match stream.read(&mut chunk) {
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                result => result.expect("control reply"),
            };
            if count == 0 {
                break;
            }
            decoder.push(&chunk[..count]).unwrap();
            if decoder.payload().is_some() {
                break;
            }
        }
        decoder.payload()?;
        let line = String::from_utf8(decoder.finish().unwrap()).unwrap();
        let fields: Vec<String> = line.split('\t').map(str::to_string).collect();
        assert_eq!(fields[..2], ["1", "7"], "{line}");
        assert_eq!(fields[2], "ok", "{words:?}: {line}");
        Some(fields[3..].to_vec())
    }

    fn placement(&self, compositor: &Compositor) -> td_test_compositor::Placement {
        let deadline = Instant::now() + TIMEOUT;
        loop {
            if let Some(place) = compositor.focused_placement("td-web") {
                return place;
            }
            assert!(
                Instant::now() < deadline,
                "no td-web window: {}",
                self.stderr()
            );
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    fn state(&self) -> BTreeMap<String, String> {
        self.request(&["state"])
            .into_iter()
            .map(|field| {
                let (key, value) = field.split_once('=').unwrap();
                (key.to_string(), value.to_string())
            })
            .collect()
    }

    /// Waits for the state to hold `facts`.
    fn until(&self, facts: &[(&str, &str)]) -> BTreeMap<String, String> {
        let deadline = Instant::now() + TIMEOUT;
        loop {
            let state = self.state();
            if facts
                .iter()
                .all(|(key, value)| state.get(*key).map(String::as_str) == Some(*value))
            {
                return state;
            }
            assert!(
                Instant::now() < deadline,
                "{facts:?}: {state:?}; td-web said: {}",
                self.stderr()
            );
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    /// The window read back as text.
    fn text(&self) -> String {
        let reply = self.request(&["text"]);
        let bytes = td_ui::control::unhex(&reply[2]).unwrap();
        String::from_utf8(bytes).unwrap()
    }

    fn click_menu_item(&self, compositor: &mut Compositor, label: &str) {
        let p = self.placement(compositor);
        let deadline = Instant::now() + TIMEOUT;
        loop {
            let text = self.text();
            for (row, line) in text.lines().enumerate() {
                if let Some((before, _)) = line.split_once(label) {
                    // Readback rounds the glyph origin down to a cell. The
                    // cell's bottom edge still lies inside the menu row.
                    let x = p.x + (before.chars().count() + 1) * td_ui::CELL_WIDTH;
                    let y = p.y + (row + 1) * td_ui::CELL_HEIGHT;
                    compositor.click(x, y);
                    return;
                }
            }
            assert!(
                Instant::now() < deadline,
                "missing menu item {label:?} in {text}"
            );
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    /// Waits for the window to exit and says whether it exited well.
    fn finish(mut self) -> bool {
        let deadline = Instant::now() + TIMEOUT;
        loop {
            if let Some(status) = self.child.try_wait().unwrap() {
                return status.success();
            }
            assert!(
                Instant::now() < deadline,
                "td-web did not exit; it said: {}",
                self.stderr()
            );
            std::thread::sleep(Duration::from_millis(5));
        }
    }
}

impl Drop for Web {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// FNV-1a 64, as the seam's `frame` digests a frame's RGB rows.
fn fnv1a64(bytes: &[u8]) -> u64 {
    bytes.iter().fold(0xcbf29ce484222325, |hash, byte| {
        (hash ^ u64::from(*byte)).wrapping_mul(0x100000001b3)
    })
}

/// The picture's one colour and size.
const BLUE: [u8; 3] = [30, 140, 220];
const PICTURE: (usize, usize) = (24, 16);

/// A page with a heading, prose, a link, a list and a picture its own
/// fetch brings, and the page the link goes to.
fn site() -> Vec<super::mock_fetch::Page> {
    let (w, h) = PICTURE;
    let picture = td_png::encode_rgb8(w, h, &BLUE.repeat(w * h)).unwrap();
    vec![
        (
            "https://example.org/",
            "text/html",
            b"<!doctype html><title>Measured</title>\
              <h1>td-web at an output</h1>\
              <p>A paragraph of prose, wrapped at the pane's width.\
              <p><a href=/next>the next page</a>\
              <ul><li>one<li>two</ul>\
              <p><img src=/blue.png alt=blue> after a picture"
                .to_vec(),
        ),
        ("https://example.org/blue.png", "image/png", picture),
        (
            "https://example.org/next",
            "text/html",
            b"<title>Next</title><p>arrived by the seat".to_vec(),
        ),
    ]
}

/// A site setting a Strict and a Lax cookie on its home page, which
/// links to its own `/next`, and another site linking there.
fn cookie_sites() -> (Vec<super::mock_fetch::Page>, Vec<super::mock_fetch::Header>) {
    let pages = vec![
        (
            "https://example.org/",
            "text/html",
            b"<title>Home</title><p><a href=/next>next</a>".to_vec(),
        ),
        (
            "https://example.org/next",
            "text/html",
            b"<title>Next</title><p>next".to_vec(),
        ),
        (
            "https://other.example/",
            "text/html",
            b"<title>Other</title><p><a href=\"https://example.org/next\">there</a>".to_vec(),
        ),
    ];
    let headers = vec![
        ("https://example.org/", "set-cookie: s=1; SameSite=Strict"),
        ("https://example.org/", "set-cookie: l=1"),
    ];
    (pages, headers)
}

/// The binary's cookies through the fetch service's protocol: the home
/// page's `set-cookie`s kept, both sent on to its own link, and only the
/// Lax one when another site's link leads there.
#[test]
#[ignore = "ready supplies the disposable native compositor"]
fn cookies_go_through_the_service_as_the_window_chose() {
    let server = Directory::in_memory("td-web-process");
    let compositor = Compositor::start(
        &server.0,
        Controls {
            capture: false,
            clipboard: false,
        },
    );
    let runtime = Directory::in_memory("td-web-process");
    let (pages, headers) = cookie_sites();
    let service = MockFetch::start_with(&runtime.0, pages, headers);
    let web = Web::start(&runtime, &compositor.display(), "https://example.org/");
    let deadline = Instant::now() + TIMEOUT;
    while compositor.focused_placement("td-web").is_none() {
        assert!(
            Instant::now() < deadline,
            "no td-web window; it said: {}",
            web.stderr()
        );
        std::thread::sleep(Duration::from_millis(10));
    }
    web.until(&[("title", "Home - td-web"), ("loading", "none")]);
    assert_eq!(
        service.cookies("https://example.org/"),
        [None],
        "no cookie header at all"
    );
    web.request(&["action", "next-link"]);
    web.until(&[("link", "https://example.org/next")]);
    web.request(&["action", "follow"]);
    web.until(&[("title", "Next - td-web"), ("loading", "none")]);
    let other = hex(b"https://other.example/");
    web.request(&["action", "open", &other]);
    web.until(&[("title", "Other - td-web"), ("loading", "none")]);
    web.request(&["action", "next-link"]);
    web.until(&[("link", "https://example.org/next")]);
    web.request(&["action", "follow"]);
    web.until(&[
        ("title", "Next - td-web"),
        ("loading", "none"),
        ("back", "3"),
    ]);
    assert_eq!(
        service.cookies("https://example.org/next"),
        [Some("s=1; l=1".into()), Some("l=1".into())]
    );
    web.request(&["action", "close"]);
    assert!(web.finish(), "td-web did not close well");
}

/// The window's tile once the output shows what the seam paints: the
/// window paints the frame the seam digests when its picture has been
/// laid out, which `loading=none` does not wait for, and the output
/// shows that frame once the window has committed it, so both are asked
/// until the tile's digest is the seam's and the picture is on it.
fn shown(compositor: &Compositor, web: &Web, place: &td_test_compositor::Placement) -> Vec<u8> {
    let deadline = Instant::now() + TIMEOUT;
    let mut last = String::new();
    loop {
        assert!(
            Instant::now() < deadline,
            "the output never showed the seam's frame with its picture: {last}; td-web said: {}",
            web.stderr()
        );
        let Some(reply) = web.try_request(&["frame"]) else {
            last = "no frame reply".into();
            continue;
        };
        let (w, h) = (
            reply[0].parse::<usize>().unwrap(),
            reply[1].parse::<usize>().unwrap(),
        );
        assert_eq!((w, h, reply[2].as_str()), (place.width, place.height, "1"));
        let digest = u64::from_str_radix(&reply[3], 16).unwrap();
        let tile = compositor.tile(place);
        let blue = tile
            .as_chunks::<3>()
            .0
            .iter()
            .filter(|px| **px == BLUE)
            .count();
        if fnv1a64(&tile) == digest && blue >= PICTURE.0 * PICTURE.1 {
            return tile;
        }
        last = format!(
            "digest {digest:016x}, tile {:016x}, {blue} blue",
            fnv1a64(&tile)
        );
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// The window at each measured output: it fills the output but for
/// td-compositor's frame, fetches the page and its picture, reads back as
/// its words, and the compositor's capture of it is the seam's frame of
/// it, the picture on it; then the seat's Tab and Return follow the link,
/// the seam steps back and opens, and the seat's Ctrl+Q closes it.
#[test]
#[ignore = "ready supplies the disposable native compositor"]
fn the_window_at_each_measured_output() {
    for &(width, height) in OUTPUTS {
        let server = Directory::in_memory("td-web-process");
        let mut compositor = Compositor::start_sized(
            &server.0,
            Controls {
                capture: true,
                clipboard: false,
            },
            width,
            height,
        );
        assert_eq!(compositor.size(), (width, height));
        let runtime = Directory::in_memory("td-web-process");
        let service = MockFetch::start(&runtime.0, site());
        let started = Instant::now();
        let web = Web::start(&runtime, &compositor.display(), "https://example.org/");
        let place = web.placement(&compositor);
        let state = web.until(&[
            ("title", "Measured - td-web"),
            ("loading", "none"),
            ("body", "page"),
        ]);
        let loaded = started.elapsed();
        assert_eq!(state["status"], "200", "{state:?}");
        let text = web.text();
        for words in [
            "https://example.org/",
            "td-web at an output",
            "A paragraph of prose",
            "the next page",
            "after a picture",
        ] {
            assert!(text.contains(words), "{width}x{height}: {words}: {text}");
        }
        assert!(
            service
                .asked()
                .iter()
                .any(|url| url == "https://example.org/blue.png"),
            "{:?}",
            service.asked()
        );
        // The output but for the compositor's frame: a few columns and
        // a title's rows.
        assert!(
            place.x + place.width <= width
                && place.y + place.height <= height
                && width - place.width <= 16
                && height - place.height <= 64,
            "the window does not fill the output: {place:?}"
        );
        shown(&compositor, &web, &place);
        eprintln!(
            "td-web-native: {width}x{height}: window {}x{}, state loaded in {} ms",
            place.width,
            place.height,
            loaded.as_millis()
        );
        // The seat's keys: Tab to the link, Return to follow it.
        compositor.tap(KEY_TAB);
        web.until(&[("link", "https://example.org/next")]);
        compositor.tap(KEY_ENTER);
        web.until(&[
            ("title", "Next - td-web"),
            ("loading", "none"),
            ("back", "1"),
        ]);
        assert!(web.text().contains("arrived by the seat"));
        web.request(&["action", "back"]);
        web.until(&[("title", "Measured - td-web"), ("forward", "1")]);
        let open = hex(b"https://example.org/next");
        web.request(&["action", "open", &open]);
        web.until(&[("title", "Next - td-web"), ("loading", "none")]);
        compositor.chord(&[KEY_LEFTCTRL], KEY_Q);
        assert!(web.finish(), "td-web did not close well");
        compositor.stop();
    }
}

/// The default window and --no-script load the same document.
/// Drive the queue with the compositor's pointer.
#[test]
#[ignore = "ready supplies the disposable native compositor"]
fn inline_script_updates_the_reading_queue_only_when_enabled() {
    use td_fs::TempDir;
    const HOME: &str = "https://example.org/queue";
    const QUEUE: &[u8] = include_bytes!("../fixtures/reading-queue.html");
    for script in [false, true] {
        let server = TempDir::new_in(Path::new("/dev/shm"), "td-queue-seat").unwrap();
        let mut compositor = Compositor::start(server.path(), Controls::default());
        let runtime = TempDir::new_in(Path::new("/dev/shm"), "td-queue").unwrap();
        let service = MockFetch::start(runtime.path(), vec![(HOME, "text/html", QUEUE.to_vec())]);
        let web = Web::launch(runtime.path(), &compositor.display(), HOME, script);
        let place = web.placement(&compositor);
        let expected = if script {
            "3 chapters left - td-web"
        } else {
            "Reading queue - td-web"
        };
        web.until(&[("loading", "none"), ("title", expected)]);
        // The button spans the page's top 120 pixels below the address.
        let (x, y) = (place.x + place.width / 2, place.y + 85);
        if script {
            let first = web.text();
            assert!(
                first.contains("The Arrival") && first.contains("3 chapters left"),
                "{first}"
            );
            for title in [
                "2 chapters left",
                "1 chapter left",
                "Book complete",
                "3 chapters left",
            ] {
                compositor.click(x, y);
                web.until(&[("title", &format!("{title} - td-web"))]);
                let text = web.text();
                assert!(text.contains(title), "{text}");
                assert_eq!(
                    text.contains("New Neighbours"),
                    matches!(title, "3 chapters left" | "2 chapters left"),
                    "{text}"
                );
                assert_eq!(
                    text.contains("Start again"),
                    title == "Book complete",
                    "{text}"
                );
                assert_eq!(
                    text.contains("Finish the first chapter"),
                    title != "Book complete",
                    "{text}"
                );
                assert_eq!(
                    text.contains("The Arrival"),
                    title == "3 chapters left",
                    "{text}"
                );
                assert_eq!(
                    text.contains("The Orchard"),
                    title != "Book complete",
                    "{text}"
                );
            }
        } else {
            web.request(&["action", "address"]);
            web.until(&[("focus", "address")]);
            compositor.click(x, y);
            web.until(&[("focus", "page"), ("title", expected)]);
            let text = web.text();
            assert!(text.contains("Waiting for script"), "{text}");
            assert!(!text.contains("The Arrival"), "{text}");
            web.request(&["action", "site-script"]);
            web.until(&[
                ("title", expected),
                ("line", "JavaScript disabled by --no-script"),
            ]);
            assert!(!web.text().contains("The Arrival"));
        }
        assert_eq!(service.asked(), [HOME]);
        web.request(&["action", "close"]);
        assert!(web.finish(), "td-web did not close well");
        compositor.stop();
    }
}

#[test]
#[ignore = "ready supplies the disposable native compositor"]
fn a_secure_socket_uses_the_fetch_service_without_cookies() {
    use td_fs::TempDir;
    const HOME: &str = "https://example.org/monitor";
    const PAGE: &[u8] = br#"<title>Connecting</title><p>Monitor</p>
    <script>
      const s=new WebSocket("/events");
      s.binaryType="arraybuffer";
      let log="";
      s.onopen=()=>{s.send("go");s.send(new Uint8Array([0,255]))};
      s.onmessage=e=>{
        if(typeof e.data==="string")log+=e.data;
        else {log+=new Uint8Array(e.data)[1];s.close(1000,"ok")}
      };
      s.onclose=e=>document.querySelector("title").textContent=[log,e.code,e.reason,e.wasClean].join("/");
    </script>"#;
    let server = TempDir::new_in(Path::new("/dev/shm"), "td-wss-seat").unwrap();
    let mut compositor = Compositor::start(server.path(), Controls::default());
    let runtime = TempDir::new_in(Path::new("/dev/shm"), "td-wss").unwrap();
    let service = MockFetch::start_with(
        runtime.path(),
        vec![(HOME, "text/html", PAGE.to_vec())],
        vec![(HOME, "set-cookie: private=1; Path=/; Secure")],
    );
    let web = Web::launch(runtime.path(), &compositor.display(), HOME, true);
    web.placement(&compositor);
    web.until(&[
        ("loading", "none"),
        ("title", "go255/1000/ok/true - td-web"),
    ]);
    assert_eq!(service.asked(), [HOME, "wss://example.org/events"]);
    web.request(&["action", "close"]);
    assert!(web.finish(), "td-web did not close well");
    compositor.stop();
}

/// An inline module waits for JSON, handles clicks, and resumes at the
/// saved card after JavaScript is switched off and back on for the site.
#[test]
#[ignore = "ready supplies the disposable native compositor"]
fn an_inline_module_drives_study_cards_across_site_switches() {
    use td_fs::TempDir;
    const KEY_J: u32 = 36;
    const KEY_LEFTSHIFT: u32 = 42;
    const HOME: &str = "https://example.org/cards";
    const DATA: &str = "https://example.org/deck.json";
    let markup = include_bytes!("../fixtures/study-cards.html");
    let cards = br#"[{"english":"Cloud","spanish":"Nube"},{"english":"Book","spanish":"Libro"}]"#;
    let server = TempDir::new_in(Path::new("/dev/shm"), "td-cards-seat").unwrap();
    let mut compositor = Compositor::start(server.path(), Controls::default());
    let runtime = TempDir::new_in(Path::new("/dev/shm"), "td-cards").unwrap();
    let service = MockFetch::start(
        runtime.path(),
        vec![
            (HOME, "text/html", markup.to_vec()),
            (DATA, "application/json", cards.to_vec()),
        ],
    );
    let web = Web::launch(runtime.path(), &compositor.display(), HOME, true);
    let place = web.placement(&compositor);
    web.until(&[("loading", "none"), ("title", "Cloud - td-web")]);
    let text = web.text();
    assert!(
        text.contains("Show translation") && text.contains(&format!("Deck from {HOME}")),
        "{text}"
    );
    let (x, y) = (place.x + place.width / 2, place.y + 85);
    for title in ["Nube", "Book"] {
        compositor.click(x, y);
        web.until(&[("title", &format!("{title} - td-web"))]);
        let text = web.text();
        assert!(text.contains(title), "{text}");
    }
    compositor.chord(&[KEY_LEFTCTRL, KEY_LEFTSHIFT], KEY_J);
    web.until(&[("loading", "none"), ("title", "Study cards - td-web")]);
    let text = web.text();
    assert!(
        text.contains("Enable JavaScript") && !text.contains("Show translation"),
        "{text}"
    );
    assert_eq!(service.asked(), [HOME, DATA, HOME]);
    compositor.chord(&[KEY_LEFTCTRL, KEY_LEFTSHIFT], KEY_J);
    web.until(&[("loading", "none"), ("title", "Book - td-web")]);
    compositor.click(x, y);
    web.until(&[("title", "Libro - td-web")]);
    assert_eq!(service.asked(), [HOME, DATA, HOME, HOME, DATA]);
    web.request(&["action", "close"]);
    assert!(web.finish(), "td-web did not close well");
    compositor.stop();
}

/// Two modules import the same mutable model by different relative paths.
/// The view must see the click handler's updates through its live import.
#[test]
#[ignore = "ready supplies the disposable native compositor"]
fn shopping_basket_shares_a_model_across_external_modules() {
    use td_fs::TempDir;
    const HOME: &str = "https://example.org/basket/";
    const MAIN: &str = "https://example.org/basket/main.js";
    const MODEL: &str = "https://example.org/basket/model.js";
    const TOTAL: &str = "https://example.org/basket/components/total.js";
    const REWARDS: &str = "https://example.org/basket/components/rewards.js";
    let server = TempDir::new_in(Path::new("/dev/shm"), "td-basket-seat").unwrap();
    let mut compositor = Compositor::start(server.path(), Controls::default());
    let runtime = TempDir::new_in(Path::new("/dev/shm"), "td-basket").unwrap();
    let service = MockFetch::start(
        runtime.path(),
        vec![
            (
                HOME,
                "text/html",
                include_bytes!("../fixtures/basket/index.html").to_vec(),
            ),
            (
                MAIN,
                "text/javascript",
                include_bytes!("../fixtures/basket/main.js").to_vec(),
            ),
            (
                MODEL,
                "text/javascript",
                include_bytes!("../fixtures/basket/model.js").to_vec(),
            ),
            (
                TOTAL,
                "text/javascript",
                include_bytes!("../fixtures/basket/components/total.js").to_vec(),
            ),
            (
                REWARDS,
                "text/javascript",
                include_bytes!("../fixtures/basket/components/rewards.js").to_vec(),
            ),
        ],
    );
    let web = Web::launch(runtime.path(), &compositor.display(), HOME, true);
    let place = web.placement(&compositor);
    web.until(&[("loading", "none"), ("title", "0 pears / $0.00 - td-web")]);
    for total in [
        "1 pear / $0.65",
        "2 pears / $1.30 (10 points)",
        "3 pears / $1.95 (20 points)",
    ] {
        compositor.click(place.x + place.width / 2, place.y + 85);
        web.until(&[("title", &format!("{total} - td-web"))]);
        if total.starts_with("1 pear") {
            assert!(!service.asked().iter().any(|url| url == REWARDS));
        }
        let text = web.text();
        assert!(
            text.contains(total) && text.contains("Add one pear"),
            "{text}"
        );
    }
    let mut urls = service.asked();
    urls.sort();
    assert_eq!(urls, [HOME, REWARDS, TOTAL, MAIN, MODEL]);
    web.request(&["action", "close"]);
    assert!(web.finish(), "td-web did not close well");
    compositor.stop();
}

const BASELINE: [u8; 3] = [214, 231, 248];
const RESTORED: [u8; 3] = [19, 128, 89];

fn solar_chart(pixels: &[[u8; 3]], width: usize, panels: usize, ink: [u8; 3]) -> bool {
    if panels == 0 {
        // Wait for the empty chart's baseline before testing for absence.
        return pixels.iter().filter(|px| **px == ink).count() == 240 * 2
            && !pixels.contains(&BLUE)
            && !pixels.contains(&RESTORED);
    }
    let Some(bottom) = pixels.iter().rposition(|px| *px == ink) else {
        return false;
    };
    if pixels.contains(&BASELINE) || ink == RESTORED && pixels.contains(&BLUE) {
        return false;
    }
    let row = bottom / width;
    let Some(left) = pixels
        .chunks_exact(width)
        .nth(row)
        .and_then(|line| line.iter().position(|px| *px == ink))
    else {
        return false;
    };
    // A 40 px bar every 60 px, six rows per watt-hour.
    let heights = [2, 5, 4, 3].map(|wh| wh * 6 * panels);
    if left + 220 > width || heights.iter().any(|h| row + 1 < *h) {
        return false;
    }
    pixels.iter().enumerate().all(|(i, pixel)| {
        let height = (i % width)
            .checked_sub(left)
            .filter(|dx| dx % 60 < 40)
            .and_then(|dx| heights.get(dx / 60))
            .copied()
            .unwrap_or(0);
        let in_bar = row.checked_sub(i / width).is_some_and(|dy| dy < height);
        (*pixel == ink) == in_bar
    })
}

/// A worker computes hourly output. Only a read in a new transaction
/// after the write commits can update the chart. Reload with no worker.
#[test]
#[ignore = "ready supplies the disposable native compositor"]
fn a_solar_plan_round_trips_through_a_worker_indexeddb_and_canvas() {
    use td_fs::TempDir;
    const HOME: &str = "https://example.org/solar/";
    const MODULE: &str = "https://example.org/solar/planner.js";
    const WORKER: &str = "https://example.org/solar/estimate.js";
    let server = TempDir::new_in(Path::new("/dev/shm"), "td-solar-seat").unwrap();
    let mut compositor = Compositor::start(
        server.path(),
        Controls {
            capture: true,
            clipboard: false,
        },
    );
    let runtime = TempDir::new_in(Path::new("/dev/shm"), "td-solar").unwrap();
    let service = MockFetch::start(
        runtime.path(),
        vec![
            (
                HOME,
                "text/html",
                include_bytes!("../fixtures/solar/index.html").to_vec(),
            ),
            (
                MODULE,
                "text/javascript",
                include_bytes!("../fixtures/solar/planner.js").to_vec(),
            ),
            (
                WORKER,
                "text/javascript",
                include_bytes!("../fixtures/solar/estimate.js").to_vec(),
            ),
        ],
    );
    let web = Web::launch(runtime.path(), &compositor.display(), HOME, true);
    let place = web.placement(&compositor);
    web.until(&[("loading", "none"), ("title", "No panels yet - td-web")]);
    assert_eq!(service.asked(), [HOME, MODULE]);
    let verify_chart = |compositor: &Compositor, panels: usize, ink| {
        let deadline = Instant::now() + TIMEOUT;
        loop {
            let tile = compositor.tile(&place);
            let pixels = tile.as_chunks::<3>().0;
            if solar_chart(pixels, place.width, panels, ink) {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "missing chart for {panels} panels, {} pixels of {ink:?}; td-web said: {}",
                pixels.iter().filter(|px| **px == ink).count(),
                web.stderr()
            );
            std::thread::sleep(Duration::from_millis(20));
        }
    };
    verify_chart(&compositor, 0, BASELINE);
    for (panels, total) in [
        (1, "14 Wh / 1 panel"),
        (2, "28 Wh / 2 panels"),
        (3, "42 Wh / 3 panels"),
        (4, "56 Wh / 4 panels"),
        (1, "14 Wh / 1 panel"),
        (2, "28 Wh / 2 panels"),
    ] {
        compositor.click(place.x + place.width / 2, place.y + 85);
        web.until(&[("title", &format!("{total} - td-web"))]);
        let text = web.text();
        assert!(
            text.contains(total) && text.contains("Saved estimate"),
            "{text}"
        );
        verify_chart(&compositor, panels, BLUE);
    }
    web.request(&["action", "reload"]);
    web.until(&[
        ("loading", "none"),
        ("title", "Restored 28 Wh / 2 panels - td-web"),
    ]);
    assert!(web.text().contains("Restored estimate"));
    // Loading frames still showing the old blue bars cannot satisfy this.
    verify_chart(&compositor, 2, RESTORED);
    assert_eq!(service.asked(), [HOME, MODULE, WORKER, HOME, MODULE]);
    web.request(&["action", "close"]);
    assert!(web.finish(), "td-web did not close well");
    compositor.stop();
}

/// Five small pages fit the tab cache but only four sites fit the pool.
/// A process eviction must reload the lost page, preserving its Web
/// Storage outside the process. Privacy mode has its own storage.
#[test]
#[ignore = "ready supplies the disposable native compositor"]
fn site_eviction_reloads_only_the_lost_tab_and_private_state_is_separate() {
    use td_fs::TempDir;
    const SITES: &[&str] = &[
        "https://one.test/",
        "https://two.test/",
        "https://three.test/",
        "https://four.test/",
        "https://five.test/",
    ];
    let server = TempDir::new_in(Path::new("/dev/shm"), "td-site-seat").unwrap();
    let mut compositor = Compositor::start(server.path(), Controls::default());
    let runtime = TempDir::new_in(Path::new("/dev/shm"), "td-site-tabs").unwrap();
    let pages = SITES
        .iter()
        .enumerate()
        .map(|(i, &url)| {
            (
                url,
                "text/html",
                format!(
                    r#"<title>waiting</title><p>Site {i}</p><script>
        const count=Number(localStorage.getItem('loads'))+1;
        localStorage.setItem('loads',count);
        document.title='site {i} load '+count;
        </script>"#
                )
                .into_bytes(),
            )
        })
        .collect();
    let service = MockFetch::start(runtime.path(), pages);
    let web = Web::launch(runtime.path(), &compositor.display(), SITES[0], true);
    web.placement(&compositor);
    let open = |url: &str| {
        web.request(&["action", "open", &hex(url.as_bytes())]);
    };
    let expect = |i: usize, n: usize| {
        web.until(&[
            ("loading", "none"),
            ("title", &format!("site {i} load {n} - td-web")),
        ]);
    };
    expect(0, 1);
    for (i, &url) in SITES.iter().enumerate().skip(1) {
        web.request(&["action", "new-tab"]);
        open(url);
        expect(i, 1);
    }
    web.request(&["action", "previous-tab"]);
    expect(3, 1);
    web.request(&["action", "next-tab"]);
    expect(4, 1);
    assert_eq!(service.asked(), SITES);
    web.request(&["action", "next-tab"]);
    expect(0, 2);
    assert_eq!(service.asked().len(), 6);
    for (private, n) in [("1", 1), ("0", 3)] {
        web.request(&["action", "private"]);
        web.until(&[("private", private), ("tabs", "1")]);
        open(SITES[0]);
        if private == "1" {
            web.until(&[
                ("loading", "none"),
                ("title", "site 0 load 1 - td-web (private)"),
            ]);
        } else {
            expect(0, n);
        }
    }
    web.request(&["action", "close"]);
    assert!(web.finish(), "td-web did not close well");
    compositor.stop();
}

#[test]
#[ignore = "ready supplies the disposable native compositor"]
fn a_public_script_post_uses_cors_without_cookies() {
    use td_fs::TempDir;
    const HOME: &str = "https://example.org/editor";
    const SAVE: &str = "https://example.org:444/submit";
    const EDIT: &str = "https://example.org:444/edit";
    const PAGE: &[u8] = br#"<title>Draft</title><p>Editor</p>
    <script>
    fetch("https://example.org:444/submit",{method:"POST",credentials:"include",body:"save"})
      .then(async r=>{
        const decoder=new TextDecoder("utf-8",{fatal:true});
        let text="";
        for await(const chunk of r.body) text+=decoder.decode(chunk,{stream:true});
        const edit = await fetch("https://example.org:444/edit",{method:"PATCH",body:new Blob(["edit"],{type:"application/json"})});
        document.title=text+decoder.decode()+await edit.text();
      }).catch(()=>document.title="Failed");
    </script>"#;
    let server = TempDir::new_in(Path::new("/dev/shm"), "td-post-seat").unwrap();
    let mut compositor = Compositor::start(server.path(), Controls::default());
    let runtime = TempDir::new_in(Path::new("/dev/shm"), "td-post").unwrap();
    let service = MockFetch::start_with(
        runtime.path(),
        vec![
            (HOME, "text/html", PAGE.to_vec()),
            (SAVE, "text/plain", b"Saved".to_vec()),
            (EDIT, "text/plain", b" edit".to_vec()),
        ],
        vec![
            (HOME, "set-cookie: private=1; Path=/; Secure"),
            (SAVE, "access-control-allow-origin: https://example.org"),
            (EDIT, "access-control-allow-origin: *"),
            (EDIT, "access-control-allow-methods: PATCH"),
            (EDIT, "access-control-allow-headers: Content-Type"),
        ],
    );
    let web = Web::launch(runtime.path(), &compositor.display(), HOME, true);
    web.placement(&compositor);
    web.until(&[("loading", "none"), ("title", "Saved edit - td-web")]);
    assert_eq!(service.asked(), [HOME, SAVE, EDIT, EDIT]);
    assert_eq!(service.methods(), ["GET", "POST", "OPTIONS", "PATCH"]);
    web.request(&["action", "close"]);
    assert!(web.finish(), "td-web did not close well");
    compositor.stop();
}

#[test]
#[ignore = "ready supplies the disposable native compositor"]
fn private_startup_uses_the_same_script_policy_without_a_profile() {
    use td_fs::TempDir;
    const HOME: &str = "https://example.org/private";
    for script in [true, false] {
        let server = TempDir::new_in(Path::new("/dev/shm"), "td-private-seat").unwrap();
        let mut compositor = Compositor::start(server.path(), Controls::default());
        let runtime = TempDir::new_in(Path::new("/dev/shm"), "td-private-window").unwrap();
        let service = MockFetch::start(
            runtime.path(),
            vec![(
                HOME,
                "text/html",
                b"<title>static</title><script>document.title='active'</script>".to_vec(),
            )],
        );
        let web = Web::launch_mode(runtime.path(), &compositor.display(), HOME, script, true);
        web.placement(&compositor);
        let title = if script { "active" } else { "static" };
        web.until(&[
            ("private", "1"),
            ("profile", "private"),
            ("loading", "none"),
            ("title", &format!("{title} - td-web (private)")),
        ]);
        assert_eq!(service.asked(), [HOME]);
        web.request(&["action", "close"]);
        assert!(web.finish());
        compositor.stop();
    }
}

#[test]
#[ignore = "ready supplies the disposable native compositor"]
fn empty_live_gets_release_their_slots_without_reading() {
    use td_fs::TempDir;
    const HOME: &str = "https://example.org/index";
    const POLL: &str = "https://example.org/poll";
    const PAGE: &[u8] = br#"<title>Waiting</title><script>
      (async()=>{
        for(let i=0;i<6;i++) {
          if((await fetch("/poll")).status!==202) throw 1;
        }
        for(let i=0;i<6;i++) {
          const response=await fetch("/poll");
          await response.body.getReader().closed;
          if(response.bodyUsed) throw 2;
        }
        document.title="Complete";
      })().catch(()=>document.title="Failed");
    </script>"#;
    let server = TempDir::new_in(Path::new("/dev/shm"), "td-empty-seat").unwrap();
    let mut compositor = Compositor::start(server.path(), Controls::default());
    let runtime = TempDir::new_in(Path::new("/dev/shm"), "td-empty").unwrap();
    let service = MockFetch::start(
        runtime.path(),
        vec![
            (HOME, "text/html", PAGE.to_vec()),
            (POLL, "text/plain", Vec::new()),
        ],
    );
    let web = Web::launch(runtime.path(), &compositor.display(), HOME, true);
    web.placement(&compositor);
    web.until(&[("loading", "none"), ("title", "Complete - td-web")]);
    let asked = service.asked();
    assert_eq!(asked.len(), 13);
    assert_eq!(asked[0], HOME);
    assert!(asked[1..].iter().all(|url| url == POLL));
    web.request(&["action", "close"]);
    assert!(web.finish());
    compositor.stop();
}

#[test]
#[ignore = "ready supplies the disposable native compositor"]
fn script_fetch_headers_precede_frames_and_cancel_closes_the_connection() {
    use td_fs::TempDir;
    const HOME: &str = "https://example.org/index";
    const LIVE: &str = "https://example.org/live";
    const READY: &str = "https://example.org/ready";
    const PAGE: &[u8] = br#"<title>Waiting</title><p>Viewer</p><script>
      fetch(new Request("/live")).then(async response=>{
        const ready=await fetch("/ready");
        const other=ready.clone();
        const reader=response.body.getReader();
        const first=await reader.read();
        await reader.cancel();
        await reader.closed;
        const text=await ready.text();
        document.title=first.value[0]+" "+text+" "+await other.text();
      }).catch(e=>document.title="Failed "+e.name);
    </script>"#;
    let server = TempDir::new_in(Path::new("/dev/shm"), "td-live-seat").unwrap();
    let mut compositor = Compositor::start(server.path(), Controls::default());
    let runtime = TempDir::new_in(Path::new("/dev/shm"), "td-live").unwrap();
    let service = MockFetch::start(
        runtime.path(),
        vec![
            (HOME, "text/html", PAGE.to_vec()),
            (LIVE, "text/plain", Vec::new()),
            (READY, "text/plain", b"done".to_vec()),
        ],
    );
    let web = Web::launch(runtime.path(), &compositor.display(), HOME, true);
    web.placement(&compositor);
    web.until(&[("loading", "none"), ("title", "65 done done - td-web")]);
    assert_eq!(service.asked(), [HOME, LIVE, READY]);
    let end = std::time::Instant::now() + std::time::Duration::from_secs(3);
    while !service.cancelled() && std::time::Instant::now() < end {
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    assert!(
        service.cancelled(),
        "cancelling the body must close a silent socket"
    );
    web.request(&["action", "close"]);
    assert!(web.finish(), "td-web did not close well");
    compositor.stop();
}

#[test]
#[ignore = "ready supplies the disposable native compositor"]
fn fragmented_get_finishes_and_escape_interrupts_a_body_after_header_delivery() {
    use td_fs::TempDir;
    const HOME: &str = "https://example.org/index";
    const PARTS: &str = "https://example.org/fragments";
    const STALL: &str = "https://example.org/stall";
    const PAGE: &[u8] = br#"<title>Waiting</title><p>Viewer</p><script>
        fetch("/fragments").then(async r=>{
            const bytes=await r.bytes();
            const silent=await fetch("/stall");
            document.title="Waiting "+bytes.length;
            await silent.text();
            document.title="Unexpected";
        }).catch(e=>document.title="Failed "+e.name);
    </script>"#;
    let server = TempDir::new_in(Path::new("/dev/shm"), "td-body-seat").unwrap();
    let mut compositor = Compositor::start(server.path(), Controls::default());
    let runtime = TempDir::new_in(Path::new("/dev/shm"), "td-body").unwrap();
    let service = MockFetch::start(
        runtime.path(),
        vec![
            (HOME, "text/html", PAGE.to_vec()),
            (PARTS, "application/octet-stream", vec![42; 1 << 20]),
            (STALL, "text/plain", Vec::new()),
        ],
    );
    let web = Web::launch(runtime.path(), &compositor.display(), HOME, true);
    web.placement(&compositor);
    web.until(&[("loading", "none"), ("title", "Waiting 1048576 - td-web")]);
    assert_eq!(service.asked(), [HOME, PARTS, STALL]);
    web.request(&["action", "stop"]);
    let end = Instant::now() + Duration::from_secs(3);
    while !service.cancelled() && Instant::now() < end {
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(service.cancelled(), "Escape must close a stalled download");
    web.request(&["action", "close"]);
    assert!(web.finish(), "td-web did not close well");
    compositor.stop();
}

#[test]
#[ignore = "ready supplies the disposable native compositor"]
fn toolbar_and_address_completion_revisit_a_streamed_page() {
    use td_fs::TempDir;
    const HOME: &str = "https://example.org/index";
    const OTHER: &str = "https://other.example/";
    const LIVE: &str = "https://example.org/live";
    const READY: &str = "https://example.org/ready";
    const PAGE: &[u8] = br#"<title>Waiting</title>
    <style>body{margin:0}div{height:120px}button{width:100%;height:110px}</style>
    <div id=box>fallback</div>
    <script>
    const host=document.getElementById('box'), root=host.attachShadow({mode:'open'});
    root.innerHTML='<button type="button">Read</button>';
    const button=root.querySelector('button');
    let seen=false, got=0, timer=false;
    function check(){if(seen && got===65 && timer)document.title='Ready'}
    new ResizeObserver((entries,observer)=>{
        observer.disconnect();
        seen=true;
        check();
    }).observe(host);
    setTimeout(()=>{timer=true;check()},0);
    fetch('/live').then(async response=>{
        await (await fetch('/ready')).text();
        const reader=response.body.getReader();
        const first=await reader.read();
        await reader.cancel();
        got=first.value[0];
        check();
    });
    button.addEventListener('click',()=>{
        button.textContent='Opened';
        document.title='Opened';
    });
    </script>"#;
    let server = TempDir::new_in(Path::new("/dev/shm"), "td-toolbar-seat").unwrap();
    let mut compositor = Compositor::start(server.path(), Controls::default());
    let runtime = TempDir::new_in(Path::new("/dev/shm"), "td-toolbar").unwrap();
    let service = MockFetch::start(
        runtime.path(),
        vec![
            (HOME, "text/html", PAGE.to_vec()),
            (LIVE, "text/plain", Vec::new()),
            (READY, "text/plain", b"done".to_vec()),
            (
                OTHER,
                "text/html",
                b"<title>Next</title><p>Other</p>".to_vec(),
            ),
        ],
    );
    let web = Web::launch(runtime.path(), &compositor.display(), HOME, true);
    let p = web.placement(&compositor);
    let ready = [("loading", "none"), ("title", "Ready - td-web")];
    let next = [("loading", "none"), ("title", "Next - td-web")];
    web.until(&ready);
    assert_eq!(service.asked(), [HOME, LIVE, READY]);
    compositor.click(p.x + p.width / 2, p.y + 85);
    web.until(&[("title", "Opened - td-web")]);
    assert!(web.text().contains("Opened"));

    web.request(&["action", "open", &hex(OTHER.as_bytes())]);
    web.until(&next);
    compositor.click(p.x + 25, p.y + 10);
    web.until(&ready);
    compositor.click(p.x + 48, p.y + 10);
    web.until(&next);
    let count = service.asked().len();
    compositor.click(p.x + 80, p.y + 10);
    let end = Instant::now() + TIMEOUT;
    while service.asked().len() == count && Instant::now() < end {
        std::thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(service.asked().get(count).map(String::as_str), Some(OTHER));
    let reloaded = web.until(&next);
    assert_eq!(reloaded["back"], "1");
    assert_eq!(reloaded["forward"], "0");

    // Ctrl+L, then the prefix "exa". Both URLs contain it.
    compositor.chord(&[KEY_LEFTCTRL], 38);
    for key in [14, 18, 45, 30] {
        compositor.chord(&[], key);
    }
    web.until(&[
        ("address", "exa"),
        ("line", "Down: https://example.org/index and more"),
    ]);
    compositor.click(p.x + 320, p.y + td_ui::chrome::ROW + 10);
    let opened = web.until(&ready);
    assert_eq!(opened["back"], "2");
    assert_eq!(opened["forward"], "0");
    web.request(&["action", "close"]);
    assert!(web.finish());
    compositor.stop();
}

#[test]
#[ignore = "ready supplies the disposable native compositor"]
fn link_menu_opens_a_tab_and_the_toolbar_restores_it() {
    use td_fs::TempDir;
    const HOME: &str = "https://example.org/";
    const NEXT: &str = "https://example.org/next";
    let server = TempDir::new_in(Path::new("/dev/shm"), "td-actions-seat").unwrap();
    let mut compositor = Compositor::start(server.path(), Controls::default());
    let runtime = TempDir::new_in(Path::new("/dev/shm"), "td-actions").unwrap();
    let service = MockFetch::start(
        runtime.path(),
        vec![
            (
                HOME,
                "text/html",
                b"<title>Start</title><style>body{margin:0}</style><a href='/next'>Read more</a>"
                    .to_vec(),
            ),
            (
                NEXT,
                "text/html",
                b"<title>Article</title><p>More to read</p>".to_vec(),
            ),
        ],
    );
    let web = Web::launch(runtime.path(), &compositor.display(), HOME, true);
    let p = web.placement(&compositor);
    let article = [
        ("loading", "none"),
        ("title", "Article - td-web"),
        ("tabs", "2"),
    ];
    let home = [
        ("loading", "none"),
        ("title", "Start - td-web"),
        ("tabs", "1"),
    ];
    web.until(&home);
    let (x, y) = (p.x + 20, p.y + td_ui::chrome::ROW + 10);
    compositor.pointer(x, y, 2);
    compositor.pointer(x, y, 0);
    web.click_menu_item(&mut compositor, "Open link in new tab");
    web.until(&article);
    assert_eq!(service.asked(), [HOME, NEXT]);
    let menu = p.x + p.width - 32;
    compositor.click(menu, p.y + 10);
    web.click_menu_item(&mut compositor, "Close tab");
    web.until(&home);
    compositor.click(menu, p.y + 10);
    web.click_menu_item(&mut compositor, "Reopen closed tab");
    web.until(&article);
    web.request(&["action", "close"]);
    assert!(web.finish());
    compositor.stop();
}

#[test]
#[ignore = "ready supplies the disposable native compositor"]
fn download_streams_past_the_page_limit_and_cancel_discards_the_partial_file() {
    use td_fs::TempDir;
    const HOME: &str = "https://example.org/";
    const LARGE: &str = "https://example.org/large.bin";
    const PAUSE: &str = "https://example.org/pause.bin";
    const CUT: &str = "https://example.org/cut.bin";
    const REFUSED: &str = "https://example.org/refused.bin";
    for url in [LARGE, PAUSE, CUT, REFUSED] {
        let server = TempDir::new_in(Path::new("/dev/shm"), "td-save-seat").unwrap();
        let mut compositor = Compositor::start(server.path(), Controls::default());
        let runtime = TempDir::new_in(Path::new("/dev/shm"), "td-save").unwrap();
        let directory = runtime.join("Downloads");
        std::fs::create_dir(&directory).unwrap();
        let service = MockFetch::start_with(
            runtime.path(),
            vec![
                (HOME, "text/html", format!("<title>Start</title><style>body{{margin:0}}</style><a href='{url}'>Download</a>").into_bytes()),
                (url, "application/octet-stream", Vec::new()),
            ],
            vec![(PAUSE, "content-length: 10"), (CUT, "content-length: 10")],
        );
        let web = Web::launch(runtime.path(), &compositor.display(), HOME, true);
        let p = web.placement(&compositor);
        web.until(&[("loading", "none"), ("title", "Start - td-web")]);
        let (x, y) = (p.x + 20, p.y + td_ui::chrome::ROW + 10);
        compositor.pointer(x, y, 2);
        compositor.pointer(x, y, 0);
        web.click_menu_item(&mut compositor, "Save link");
        if url == LARGE {
            web.until(&[
                ("saving", "0"),
                (
                    "line",
                    "saved 16842752 bytes of example.org/large.bin in Downloads as large.bin",
                ),
            ]);
            let bytes = std::fs::read(directory.join("large.bin")).unwrap();
            assert_eq!(bytes.len(), 257 * 65536);
            assert!(bytes.iter().all(|&b| b == 42));
        } else if url == REFUSED {
            web.until(&[
                ("saving", "0"),
                (
                    "line",
                    "not saved: refused by the fetch service: response over 67108864 bytes",
                ),
            ]);
            assert_eq!(std::fs::read_dir(&directory).unwrap().count(), 0);
        } else if url == CUT {
            web.until(&[("saving", "0"), ("line", "not saved: incomplete download")]);
            assert_eq!(std::fs::read_dir(&directory).unwrap().count(), 0);
        } else {
            web.until(&[("saving", "1"), ("line", "Downloaded 3 of 10 bytes")]);
            assert_eq!(std::fs::read_dir(&directory).unwrap().count(), 0);
            web.request(&["action", "stop"]);
            web.until(&[("saving", "0"), ("line", "save stopped: no file saved")]);
            let end = Instant::now() + Duration::from_secs(3);
            while !service.cancelled() && Instant::now() < end {
                std::thread::sleep(Duration::from_millis(5));
            }
            assert!(service.cancelled());
            assert_eq!(std::fs::read_dir(&directory).unwrap().count(), 0);
        }
        assert_eq!(service.asked(), [HOME, url]);
        web.request(&["action", "close"]);
        assert!(web.finish());
        compositor.stop();
    }
}

#[test]
#[ignore = "ready supplies the disposable native compositor"]
fn a_navigated_attachment_uses_the_original_stream_once() {
    use td_fs::TempDir;
    const ADDRESS: &str = "https://example.org/report";
    let server = TempDir::new_in(Path::new("/dev/shm"), "td-report-seat").unwrap();
    let mut compositor = Compositor::start(server.path(), Controls::default());
    let runtime = TempDir::new_in(Path::new("/dev/shm"), "td-report").unwrap();
    let directory = runtime.join("Downloads");
    std::fs::create_dir(&directory).unwrap();
    let service = MockFetch::start_with(
        runtime.path(),
        vec![(ADDRESS, "text/html", vec![42; 16777217])],
        vec![(
            ADDRESS,
            "content-disposition: attachment; filename=report.bin",
        )],
    );
    let web = Web::launch(runtime.path(), &compositor.display(), ADDRESS, true);
    web.placement(&compositor);
    web.until(&[("loading", "none"), ("status", "200")]);
    assert!(web.text().contains("attachment"));
    assert_eq!(std::fs::read_dir(&directory).unwrap().count(), 0);
    web.request(&["action", "save"]);
    web.until(&[
        ("saving", "0"),
        (
            "line",
            "saved 16777217 bytes of example.org/report in Downloads as report.bin",
        ),
    ]);
    assert_eq!(
        std::fs::read(directory.join("report.bin")).unwrap(),
        vec![42; 16777217]
    );
    assert_eq!(service.asked(), [ADDRESS]);
    web.request(&["action", "close"]);
    assert!(web.finish());
    compositor.stop();
}

/// A fresh profile and the caller's real fetch service.
pub(super) fn check_public_page(url: &str, expected: &str) {
    let socket = td_fetch_client::socket_path().expect("need a running td-fetch service");
    let server = td_fs::TempDir::new_in(Path::new("/dev/shm"), "td-live-seat").unwrap();
    let mut compositor = Compositor::start_sized(server.path(), Controls::default(), 1920, 1200);
    let runtime = td_fs::TempDir::new_in(Path::new("/dev/shm"), "td-live").unwrap();
    let dir = runtime.path().join("td-fetch");
    std::fs::create_dir(&dir).unwrap();
    std::os::unix::fs::symlink(socket, dir.join("socket")).unwrap();
    let web = Web::launch(runtime.path(), &compositor.display(), url, true);
    web.placement(&compositor);
    let state = web.until(&[("loading", "none")]);
    assert_eq!(state["status"], "200", "{url} {}", state["line"]);
    assert_eq!(state["body"], "page", "{url} {}", state["line"]);
    // Hydration can finish well after navigation. A blank shell with a
    // successful response still fails this check.
    let deadline = Instant::now() + TIMEOUT;
    loop {
        let text = web.text();
        assert!(
            !text.contains("JavaScript is not available"),
            "{url} shows the JavaScript fallback"
        );
        if text.contains(expected) {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "{url} missing {expected:?} ({})",
            web.state()["line"]
        );
        std::thread::sleep(Duration::from_millis(250));
    }
    web.request(&["action", "close"]);
    assert!(web.finish());
    compositor.stop();
}
