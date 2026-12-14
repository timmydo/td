#![forbid(unsafe_code)]
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]

//! The semantic seam driven end to end by a toy consumer: a counter with a
//! four-row action table, a two-line composition and one verb of its own.
//! Everything a real consumer relies on is exercised here without a display:
//! the table's grammar, every generic verb and its refusals, the text read
//! back from the glyph stream, the frame digest and its pages, and the
//! whole thing behind the replay runner.

use std::io::{Read, Write};
use std::os::unix::net::UnixStream;
use std::time::{Duration, Instant};
use td_ui::control::{self, frame, hex, ErrorCode};
use td_ui::control_socket::Socket;
use td_ui::control_worker::{Job, Worker};
use td_ui::driven::{self, Binding, Controller, Input, Outcome, Payload, PointerPhase};
use td_ui::keyboard::Held;
use td_ui::raster::{Composition, Draw, GlyphStyle, Primitive, Rect, Scale, Surface, INK, PAPER};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Error {
    Wire(control::Error),
    Busy,
    Range,
    /// A shape the router let through that the toy does not know: it
    /// marks exactly what reached the consumer.
    Unknown,
}

impl From<control::Error> for Error {
    fn from(error: control::Error) -> Self {
        Self::Wire(error)
    }
}

impl ErrorCode for Error {
    fn code(&self) -> &'static str {
        match self {
            Self::Wire(error) => error.code(),
            Self::Busy => "busy",
            Self::Range => "range",
            Self::Unknown => "unknown",
        }
    }
}

const BINDINGS: &[Binding] = &[
    Binding {
        name: "increment",
        chord: Some("Up"),
        arguments: "",
        help: "Count one up.",
    },
    Binding {
        name: "decrement",
        chord: Some("Down"),
        arguments: "",
        help: "Count one down.",
    },
    Binding {
        name: "add",
        chord: None,
        arguments: "N",
        help: "Add N to the count, |N| at most 1000.",
    },
    Binding {
        name: "quit",
        chord: Some("q"),
        arguments: "",
        help: "Leave.",
    },
];

struct Counter {
    count: i64,
    admission: td_alloc::Alloc,
    held: Held,
    focused: bool,
    surface: Surface,
    pointer: Option<(u32, u32)>,
    ticks: u64,
    busy: bool,
    compositions: std::cell::Cell<usize>,
    marker: &'static str,
    cover: Option<Rect>,
}

impl Counter {
    fn new() -> Self {
        Self {
            count: 0,
            admission: td_alloc::Alloc::UNLIMITED,
            held: Held::default(),
            focused: false,
            surface: Surface::new(160, 48, Scale::new(1).unwrap()).unwrap(),
            pointer: None,
            ticks: 0,
            busy: false,
            compositions: std::cell::Cell::new(0),
            marker: "*",
            cover: None,
        }
    }

    fn glyphs(&self, damage: Rect, row: i64, column: i64, text: &str, sink: &mut dyn FnMut(Draw)) {
        let scale = self.surface.scale.value() as i64;
        for (index, scalar) in text.chars().enumerate() {
            sink(Draw {
                clip: damage,
                primitive: Primitive::Glyph {
                    x: (column + index as i64) * 8 * scale,
                    y: row * 16 * scale,
                    scalar,
                    style: GlyphStyle::regular(INK, PAPER),
                },
            });
        }
    }
}

impl Composition for Counter {
    fn surface(&self) -> Surface {
        self.surface
    }

    fn emit(&self, damage: Rect, sink: &mut dyn FnMut(Draw)) {
        sink(Draw {
            clip: damage,
            primitive: Primitive::Fill {
                rect: self.surface.bounds(),
                color: PAPER,
            },
        });
        self.glyphs(damage, 0, 0, &format!("count={}", self.count), sink);
        // A mark is a hint's pixel, not text: `text` reads through it to
        // the count's first cell.
        sink(Draw {
            clip: damage,
            primitive: Primitive::Mark {
                x: 0,
                y: 0,
                scalar: 'M',
                ink: PAPER,
            },
        });
        // A glyph whose clip excludes it entirely is not shown, so `text`
        // must not report it.
        let hidden = Rect {
            x: 0,
            y: 0,
            width: 0,
            height: 0,
        };
        self.glyphs(hidden, 1, 0, "X", sink);
        // Later draws over earlier ones in a cell: the first letter of the
        // focus word is overpainted with a marker.
        let word = if self.focused { "focused" } else { "blurred" };
        self.glyphs(damage, 2, 1, word, sink);
        self.glyphs(damage, 2, 1, self.marker, sink);
        // An opaque panel over the text, when a test places one.
        if let Some(rect) = self.cover {
            sink(Draw {
                clip: damage,
                primitive: Primitive::Fill { rect, color: PAPER },
            });
        }
    }
}

impl Controller for Counter {
    type Error = Error;

    fn reply_reservations(&self) -> &dyn td_alloc::Reservations {
        &self.admission
    }

    fn bindings(&self) -> &'static [Binding] {
        BINDINGS
    }

    fn action(&mut self, name: &str, arguments: &[&str]) -> Result<Outcome, Error> {
        if self.busy {
            return Err(Error::Busy);
        }
        match (name, arguments) {
            ("increment", []) => {
                self.count += 1;
                Ok(Outcome::Changed)
            }
            ("decrement", []) => {
                self.count -= 1;
                Ok(Outcome::Changed)
            }
            ("add", [amount]) => {
                let amount: i64 = amount.parse().map_err(|_| control::Error::Protocol)?;
                if amount.abs() > 1000 {
                    return Err(Error::Range);
                }
                self.count += amount;
                Ok(Outcome::Changed)
            }
            ("quit", []) => Ok(Outcome::Quit),
            _ => Err(Error::Unknown),
        }
    }

    fn input(&mut self, input: Input<'_>) -> Result<Outcome, Error> {
        match input {
            Input::Key { chord } => match driven::bound(BINDINGS, chord) {
                Some(binding) => self.action(binding.name, &[]),
                None => Ok(Outcome::Ignored),
            },
            Input::Held(held) => {
                self.held = held;
                Ok(Outcome::Changed)
            }
            Input::Pointer {
                phase: PointerPhase::Press,
                x,
                y,
            } => {
                self.pointer = Some((x, y));
                Ok(Outcome::Changed)
            }
            Input::Pointer { .. } => Ok(Outcome::Ignored),
            Input::Wheel { rows, .. } => {
                self.count += i64::from(rows);
                Ok(Outcome::Changed)
            }
            Input::Resize {
                width,
                height,
                scale,
            } => {
                let scale = Scale::new(scale).map_err(|_| control::Error::Protocol)?;
                self.surface =
                    Surface::new(width, height, scale).map_err(|_| control::Error::Limit)?;
                Ok(Outcome::Changed)
            }
            Input::Focus(focused) => {
                self.focused = focused;
                Ok(Outcome::Changed)
            }
            Input::Tick(now) => {
                self.ticks = now;
                Ok(Outcome::Ignored)
            }
        }
    }

    fn state(&self, reply: driven::StateReply<'_>) -> Result<(), Error> {
        let pointer = self
            .pointer
            .map_or("-".to_string(), |(x, y)| format!("{x},{y}"));
        reply.send(format_args!(
            "count={}\tfocus={}\tpointer={}\tticks={}",
            self.count,
            u8::from(self.focused),
            pointer,
            self.ticks
        ))?;
        Ok(())
    }

    fn compose<R>(&self, view: impl FnOnce(&dyn Composition) -> R) -> Result<R, Error> {
        Ok(view(self))
    }

    fn compose_with_reservations<R>(
        &self,
        view: impl FnOnce(&dyn td_alloc::Reservations, &dyn Composition) -> R,
    ) -> Result<R, Error> {
        self.compositions.set(self.compositions.get() + 1);
        Ok(view(&self.admission, self))
    }

    fn request(
        &mut self,
        name: &str,
        arguments: &[&str],
        reply: driven::CustomReply<'_>,
    ) -> Result<(), Error> {
        match (name, arguments) {
            ("fields", [word]) => {
                use control::Field::*;
                Ok(reply.send_fields(
                    self.reply_reservations(),
                    control::Fields([Text("word"), Hex(word.as_bytes()), Hex(&[])]),
                )?)
            }
            ("double", []) => {
                let next = self.count.checked_mul(2).ok_or(Error::Range)?;
                reply.send(self.reply_reservations(), next)?;
                self.count = next;
                Ok(())
            }
            _ => Err(Error::Unknown),
        }
    }
}

fn ask(counter: &mut Counter, line: &str) -> String {
    driven::request(counter, line.as_bytes())
}

fn refusal(id: u64, code: &str) -> String {
    format!("1\t{id}\terror\t{code}\t{}", hex(code.as_bytes()))
}

#[test]
fn the_table_is_held_to_its_grammar_and_printed_aligned() {
    driven::check(BINDINGS).unwrap();
    let row = |name, chord, arguments, help| Binding {
        name,
        chord,
        arguments,
        help,
    };
    for (table, message) in [
        (
            vec![row("Up", None, "", "x")],
            "action name `Up` is outside the code grammar",
        ),
        (vec![row("a", None, "", "")], "action `a` has no help line"),
        (
            vec![row("a", None, "N\tM", "x")],
            "action `a` arguments is not printable ASCII",
        ),
        (
            vec![row("a", None, "", "caf\u{e9}")],
            "action `a` help is not printable ASCII",
        ),
        (
            vec![row("a", Some(""), "", "x")],
            "action `a` chord `` is outside the key bound",
        ),
        (
            vec![row("a", None, "", "x"), row("a", None, "", "y")],
            "action name `a` is bound twice",
        ),
        (
            vec![row("a", Some("q"), "", "x"), row("b", Some("q"), "", "y")],
            "chord `q` binds both `a` and `b`",
        ),
    ] {
        assert_eq!(driven::check(&table).unwrap_err().to_string(), message);
    }
    assert_eq!(
        driven::check(&[row("a", Some("x"), "", "x"), row("b", Some("x"), "", "y")]),
        Err(driven::BindingError::DuplicateChord("x", "a", "b"))
    );
    // Two unbound actions do not collide on the absent chord.
    driven::check(&[row("a", None, "", "x"), row("b", None, "", "y")]).unwrap();
    // Columns are padded in characters, so a multi-byte chord lines up.
    assert_eq!(
        driven::help(&[
            row("a", Some("\u{2192}"), "", "x"),
            row("bb", Some("Up"), "", "y")
        ])
        .to_string(),
        "a   \u{2192}   -  x\nbb  Up  -  y\n"
    );
    assert_eq!(driven::bound(BINDINGS, "Up").unwrap().name, "increment");
    assert!(driven::bound(BINDINGS, "Left").is_none());
    assert_eq!(
        driven::help(BINDINGS).to_string(),
        concat!(
            "increment  Up    -  Count one up.\n",
            "decrement  Down  -  Count one down.\n",
            "add        -     N  Add N to the count, |N| at most 1000.\n",
            "quit       q     -  Leave.\n",
        )
    );
}

#[test]
fn every_generic_verb_routes_through_the_controller_and_refuses_in_the_envelope() {
    let mut c = Counter::new();
    assert_eq!(
        ask(&mut c, "1\t1\tstate"),
        "1\t1\tok\tcount=0\tfocus=0\tpointer=-\tticks=0"
    );
    assert_eq!(ask(&mut c, "1\t2\taction\tincrement"), "1\t2\tok\tchanged");
    assert_eq!(ask(&mut c, "1\t3\taction\tadd\t5"), "1\t3\tok\tchanged");
    assert_eq!(ask(&mut c, "1\t4\taction\tadd\t5000"), refusal(4, "range"));
    assert_eq!(ask(&mut c, "1\t5\taction\tadd\tx"), refusal(5, "protocol"));
    assert_eq!(ask(&mut c, "1\t6\taction\tnope"), refusal(6, "protocol"));
    assert_eq!(
        ask(&mut c, "1\t7\taction\tincrement\textra"),
        refusal(7, "unknown")
    );
    assert_eq!(ask(&mut c, "1\t8\taction"), refusal(8, "protocol"));
    assert_eq!(ask(&mut c, "1\t9\taction\tquit"), "1\t9\tok\tquit");
    assert_eq!(c.count, 6);
    // Keys go through the consumer's own binding lookup.
    assert_eq!(
        ask(&mut c, &format!("1\t10\tkey\t{}", hex(b"Down"))),
        "1\t10\tok\tchanged"
    );
    assert_eq!(
        ask(&mut c, &format!("1\t11\tkey\t{}", hex(b"x"))),
        "1\t11\tok\tignored"
    );
    let full = "🌿".repeat(driven::KEY_BYTES / 4);
    assert_eq!(
        ask(&mut c, &format!("1\t11\tkey\t{}", hex(full.as_bytes()))),
        "1\t11\tok\tignored"
    );
    for bad in [
        "-",
        &hex(format!("{full}x").as_bytes()),
        &hex("x\u{85}".as_bytes()),
        &hex(b"a\nb"),
        &hex(&[b'k'; 33]),
        &hex(&[0xff]),
        "zz",
        &"zz".repeat(driven::KEY_BYTES + 1),
    ] {
        assert_eq!(
            ask(&mut c, &format!("1\t12\tkey\t{bad}")),
            refusal(12, "protocol"),
            "{bad}"
        );
    }
    assert_eq!(
        ask(&mut c, "1\t13\tpointer\tpress\t3\t4"),
        "1\t13\tok\tchanged"
    );
    assert_eq!(
        ask(&mut c, "1\t14\tpointer\tmove\t5\t6"),
        "1\t14\tok\tignored"
    );
    assert_eq!(
        ask(&mut c, "1\t15\tpointer\tdrag\t5\t6"),
        refusal(15, "protocol")
    );
    assert_eq!(
        ask(&mut c, "1\t16\tpointer\tpress\t-1\t6"),
        refusal(16, "protocol")
    );
    assert_eq!(
        ask(&mut c, "1\t17\tpointer\tpress\t4294967296\t6"),
        refusal(17, "protocol")
    );
    assert_eq!(ask(&mut c, "1\t18\twheel\t-2\t0"), "1\t18\tok\tchanged");
    assert_eq!(c.count, 3);
    assert_eq!(
        ask(&mut c, "1\t19\twheel\t16777216\t-16777216"),
        "1\t19\tok\tchanged"
    );
    assert_eq!(
        ask(&mut c, "1\t20\twheel\t-16777216\t16777216"),
        "1\t20\tok\tchanged"
    );
    assert_eq!(c.count, 3);
    assert_eq!(
        ask(&mut c, "1\t21\twheel\t16777217\t0"),
        refusal(21, "protocol")
    );
    assert_eq!(
        ask(&mut c, "1\t22\twheel\t0\t-16777217"),
        refusal(22, "protocol")
    );
    assert_eq!(ask(&mut c, "1\t23\twheel\t+1\t0"), refusal(23, "protocol"));
    assert_eq!(
        ask(&mut c, "1\t24\tresize\t320\t96\t2"),
        "1\t24\tok\tchanged"
    );
    assert_eq!(
        c.surface,
        Surface::new(320, 96, Scale::new(2).unwrap()).unwrap()
    );
    assert_eq!(
        ask(&mut c, "1\t25\tresize\t0\t96\t1"),
        refusal(25, "protocol")
    );
    assert_eq!(
        ask(&mut c, "1\t26\tresize\t9000\t96\t1"),
        refusal(26, "protocol")
    );
    assert_eq!(
        ask(&mut c, "1\t27\tresize\t8192\t8192\t1"),
        refusal(27, "limit")
    );
    assert_eq!(
        ask(&mut c, "1\t28\tresize\t320\t96\t5"),
        refusal(28, "protocol")
    );
    assert_eq!(ask(&mut c, "1\t29\tfocus\t1"), "1\t29\tok\tchanged");
    // The held roles as a chord prefix, in the prefix's own order only.
    assert_eq!(ask(&mut c, "1\t29\theld\tM-"), "1\t29\tok\tchanged");
    assert_eq!(
        c.held,
        Held {
            alt: true,
            ..Held::default()
        }
    );
    assert_eq!(ask(&mut c, "1\t29\theld\tC-M-S-"), "1\t29\tok\tchanged");
    assert_eq!(
        c.held,
        Held {
            control: true,
            alt: true,
            shift: true
        }
    );
    assert_eq!(ask(&mut c, "1\t29\theld\t-"), "1\t29\tok\tchanged");
    assert_eq!(c.held, Held::default());
    for bad in ["M-C-", "M", "", "C--", "X-"] {
        assert_eq!(
            ask(&mut c, &format!("1\t29\theld\t{bad}")),
            refusal(29, "protocol"),
            "{bad}"
        );
    }
    assert_eq!(ask(&mut c, "1\t30\tfocus\t2"), refusal(30, "protocol"));
    assert_eq!(ask(&mut c, "1\t31\ttick\t500"), "1\t31\tok\tignored");
    assert_eq!(
        ask(&mut c, "1\t32\tstate"),
        "1\t32\tok\tcount=3\tfocus=1\tpointer=3,4\tticks=500"
    );
    // The consumer's own verb, and the closed set around it.
    assert_eq!(ask(&mut c, "1\t33\tdouble"), "1\t33\tok\t6");
    assert_eq!(ask(&mut c, "1\t34\tdouble\t2"), refusal(34, "unknown"));
    assert_eq!(ask(&mut c, "1\t35\ttriple"), refusal(35, "unknown"));
    // A generic verb with fields it does not take is the router's
    // refusal; nothing reaches the toy, which would have said `unknown`.
    assert_eq!(ask(&mut c, "1\t36\tstate\textra"), refusal(36, "protocol"));
    for bad in [
        "actions\t1",
        "key",
        "held",
        "held\tM-\t1",
        "pointer\tpress\t1",
        "wheel\t1",
        "resize\t320\t96",
        "focus",
        "tick",
        "text\t1",
        "frame\t1",
        "frame-page\t0",
    ] {
        assert_eq!(
            ask(&mut c, &format!("1\t36\t{bad}")),
            refusal(36, "protocol"),
            "{bad}"
        );
    }
    assert_eq!(
        ask(&mut c, "1\t37\taction\tadd\t1\t2\t3\t4\t5\t6\t7\t8"),
        refusal(37, "protocol")
    );
    assert_eq!(
        ask(&mut c, "1\t38\taction\tadd\t1\t2\t3\t4\t5\t6\t7"),
        refusal(38, "unknown")
    );
    assert_eq!(ask(&mut c, "2\t39\tstate"), refusal(0, "protocol"));
    assert_eq!(ask(&mut c, "1\t40\tstáte"), refusal(0, "protocol"));
    // A consumer refusal keeps its own code; the transport's two map through.
    c.busy = true;
    assert_eq!(ask(&mut c, "1\t41\taction\tincrement"), refusal(41, "busy"));
    assert_eq!(
        ask(&mut c, &format!("1\t42\tkey\t{}", hex(b"Up"))),
        refusal(42, "busy")
    );
    c.busy = false;
    assert_eq!(
        ask(&mut c, "1\t43\tactions"),
        format!(
            "1\t43\tok\t4\tincrement\t{}\t-\t{}\tdecrement\t{}\t-\t{}\tadd\t-\t{}\t{}\tquit\t{}\t-\t{}",
            hex(b"Up"),
            hex(b"Count one up."),
            hex(b"Down"),
            hex(b"Count one down."),
            hex(b"N"),
            hex(b"Add N to the count, |N| at most 1000."),
            hex(b"q"),
            hex(b"Leave.")
        )
    );
}

#[test]
fn text_readback_refuses_each_buffer_and_preserves_unicode_and_blank_rows() {
    struct Lines(Surface);
    impl Composition for Lines {
        fn surface(&self) -> Surface {
            self.0
        }

        fn emit(&self, clip: Rect, sink: &mut dyn FnMut(Draw)) {
            let style = GlyphStyle::regular(INK, PAPER);
            for (x, y, scalar, style) in [
                (
                    0,
                    16,
                    '雪',
                    style.with_family(td_ui::raster::TextFamily::Sans),
                ),
                (
                    16,
                    16,
                    '猫',
                    style.with_family(td_ui::raster::TextFamily::Sans),
                ),
                (0, 48, 'é', style),
                (8, 48, '\u{2003}', style),
                (24, 48, 'x', style),
                (32, 48, '\u{2003}', style),
            ] {
                sink(Draw {
                    clip,
                    primitive: Primitive::Glyph {
                        x,
                        y,
                        scalar,
                        style,
                    },
                });
            }
        }
    }
    let scene = Lines(Surface::new(80, 80, Scale::new(1).unwrap()).unwrap());
    let expected = (5, 10, "\n雪猫\n\né\u{2003} x".to_string());
    struct RefuseProse(std::cell::Cell<usize>);
    impl td_alloc::Reservations for RefuseProse {
        fn admit_allocation(&self) -> Result<(), td_alloc::Error> {
            let n = self.0.get();
            self.0.set(n + 1);
            (n < 2).then_some(()).ok_or(td_alloc::Error)
        }
    }
    let refused = RefuseProse(std::cell::Cell::new(0));
    assert_eq!(
        driven::text_in(&refused, &scene),
        Err(td_ui::raster::Error::Limit)
    );
    assert_eq!(
        refused.0.get(),
        3,
        "stop collecting after the first refusal"
    );
    // Two grids, one proportional-glyph buffer and one UTF-8 result.
    for attempts in 0..4 {
        assert_eq!(
            driven::text_in(&td_alloc::Alloc::new(attempts), &scene),
            Err(td_ui::raster::Error::Limit)
        );
    }
    let mut scratch = driven::TextScratch::default();
    for attempts in [3, 0] {
        let visible = scratch
            .read(&td_alloc::Alloc::new(attempts), &scene)
            .unwrap();
        assert_eq!(visible.chars().collect::<String>(), expected.2);
    }
    let read = driven::text_in(&td_alloc::Alloc::new(4), &scene);
    assert_eq!(read, Ok(expected));
}

#[test]
fn outcome_storage_is_reserved_after_validation_and_before_input_or_action() {
    let mut c = Counter::new();
    c.admission = td_alloc::Alloc::new(0);
    for verb in [
        "action\tincrement",
        "key\t5570",
        "held\tC-",
        "pointer\tpress\t7\t9",
        "wheel\t3\t-2",
        "resize\t80\t16\t1",
        "focus\t1",
        "tick\t31",
    ] {
        assert_eq!(
            ask(&mut c, &format!("1\t41\t{verb}")),
            refusal(41, "limit"),
            "{verb}"
        );
    }
    assert_eq!(c.count, 0);
    assert_eq!(c.held, Held::default());
    assert_eq!(c.pointer, None);
    assert_eq!(c.surface.width, 160);
    assert!(!c.focused);
    assert_eq!(c.ticks, 0);
    c.admission = td_alloc::Alloc::new(1);
    for bad in [
        "action\tmissing",
        "key\tff",
        "focus\t01",
        "wheel\t+1\t0",
        "resize\t1\t1\t0",
    ] {
        assert_eq!(
            ask(&mut c, &format!("1\t42\t{bad}")),
            refusal(42, "protocol"),
            "{bad}"
        );
    }
    assert_eq!(
        ask(&mut c, "1\t18446744073709551615\taction\tincrement"),
        "1\t18446744073709551615\tok\tchanged"
    );
    assert_eq!(
        ask(&mut c, "1\t44\taction\tincrement"),
        refusal(44, "limit")
    );
    assert_eq!(c.count, 1);
}

#[test]
fn actions_charge_one_complete_reply_and_keep_the_id_on_refusal() {
    let mut counter = Counter::new();
    let query = "1\t18446744073709551615\tactions";
    let expected = ask(&mut counter, query);
    assert!(expected.starts_with("1\t18446744073709551615\tok\t4\tincrement\t5570\t-\t"));
    counter.admission = td_alloc::Alloc::new(0);
    assert_eq!(ask(&mut counter, query), refusal(u64::MAX, "limit"));
    counter.admission = td_alloc::Alloc::new(1);
    assert_eq!(ask(&mut counter, query), expected);
    assert_eq!(ask(&mut counter, query), refusal(u64::MAX, "limit"));
}

#[test]
fn text_reply_charges_the_complete_line_and_preserves_utf8() {
    let mut counter = Counter::new();
    let query = "1\t18446744073709551615\ttext";
    counter.marker = "🌿猫é";
    for attempts in 0..3 {
        counter.admission = td_alloc::Alloc::new(attempts);
        assert_eq!(ask(&mut counter, query), refusal(u64::MAX, "limit"));
    }
    counter.admission = td_alloc::Alloc::new(3);
    assert_eq!(
        ask(&mut counter, query),
        format!(
            "1\t{}\tok\t3\t20\t{}",
            u64::MAX,
            hex("count=0\n\n 🌿猫érred".as_bytes())
        )
    );

    counter.surface = Surface::new(4, 16, Default::default()).unwrap();
    counter.admission = td_alloc::Alloc::new(0);
    assert_eq!(ask(&mut counter, query), refusal(u64::MAX, "limit"));
    counter.admission = td_alloc::Alloc::new(1);
    assert_eq!(
        ask(&mut counter, query),
        "1\t18446744073709551615\tok\t1\t0\t-"
    );
}

#[test]
fn frame_and_page_charge_the_pixel_buffer_and_each_complete_reply() {
    let mut counter = Counter::new();
    for (query, needed) in [
        ("1\t9\tframe", 2),
        ("1\t18446744073709551615\tframe", 2),
        ("1\t9\tframe-page\t1\t7", 2),
        ("1\t9\tframe-page\t23040\t1", 2),
    ] {
        counter.admission = td_alloc::Alloc::UNLIMITED;
        let expected = ask(&mut counter, query);
        let id = query.split('\t').nth(1).unwrap().parse::<u64>().unwrap();
        assert!(expected.starts_with(&format!("1\t{id}\tok\t")));
        for attempts in 0..needed {
            counter.admission = td_alloc::Alloc::new(attempts);
            assert_eq!(ask(&mut counter, query), refusal(id, "limit"));
        }
        counter.admission = td_alloc::Alloc::new(needed);
        assert_eq!(ask(&mut counter, query), expected);
    }
}

#[test]
fn text_reads_the_glyph_grid_and_frames_are_digested_and_paged() {
    let mut c = Counter::new();
    assert_eq!(
        driven::text(&c).unwrap(),
        (3, 20, "count=0\n\n *lurred".to_string())
    );
    c.focused = true;
    c.count = 42;
    assert_eq!(driven::text(&c).unwrap().2, "count=42\n\n *ocused");
    assert_eq!(
        ask(&mut c, "1\t1\ttext"),
        format!("1\t1\tok\t3\t20\t{}", hex(b"count=42\n\n *ocused"))
    );
    // Scale doubles every cell; the grid is the same.
    c.surface = Surface::new(320, 96, Scale::new(2).unwrap()).unwrap();
    assert_eq!(
        driven::text(&c).unwrap(),
        (3, 20, "count=42\n\n *ocused".into())
    );
    // A surface smaller than the text clips it to the cells that exist.
    c.surface = Surface::new(40, 20, Scale::new(1).unwrap()).unwrap();
    assert_eq!(driven::text(&c).unwrap(), (1, 5, "count".into()));
    // Narrower than one cell: no columns, nothing to read.
    c.surface = Surface::new(4, 16, Scale::new(1).unwrap()).unwrap();
    assert_eq!(driven::text(&c).unwrap(), (1, 0, String::new()));
    // ROWS is the grid's height; the text has at most that many lines.
    c.surface = Surface::new(160, 160, Scale::new(1).unwrap()).unwrap();
    assert_eq!(
        driven::text(&c).unwrap(),
        (10, 20, "count=42\n\n *ocused".to_string())
    );
    c.surface = Surface::new(160, 48, Scale::new(1).unwrap()).unwrap();
    // An opaque fill hides the cells it wholly covers: the whole third
    // row, then exactly the marker's cell; a partial cover hides nothing.
    c.cover = Some(Rect {
        x: 0,
        y: 32,
        width: 160,
        height: 16,
    });
    assert_eq!(driven::text(&c).unwrap().2, "count=42");
    c.cover = Some(Rect {
        x: 8,
        y: 32,
        width: 8,
        height: 16,
    });
    assert_eq!(driven::text(&c).unwrap().2, "count=42\n\n  ocused");
    c.cover = Some(Rect {
        x: 8,
        y: 32,
        width: 4,
        height: 16,
    });
    assert_eq!(driven::text(&c).unwrap().2, "count=42\n\n *ocused");
    c.cover = None;

    let frame = driven::paint(&c).unwrap();
    assert_eq!(frame.rgb.len(), 160 * 48 * 3);
    assert!(frame.ppm().starts_with(b"P6\n160 48\n255\n"));
    assert_eq!(
        frame.ppm().len(),
        b"P6\n160 48\n255\n".len() + frame.rgb.len()
    );
    let digest = format!("{:016x}", driven::fnv1a64(&frame.rgb));
    assert_eq!(
        ask(&mut c, "1\t2\tframe"),
        format!("1\t2\tok\t160\t48\t1\t{digest}")
    );
    // The same state paints the same frame; a change paints another.
    assert_eq!(
        ask(&mut c, "1\t3\tframe"),
        format!("1\t3\tok\t160\t48\t1\t{digest}")
    );
    c.count = 43;
    assert_ne!(
        ask(&mut c, "1\t4\tframe"),
        format!("1\t4\tok\t160\t48\t1\t{digest}")
    );
    c.count = 42;
    // Pages reassemble the body exactly, the last one short.
    let mut body = Vec::new();
    let mut offset = 0;
    loop {
        let reply = ask(&mut c, &format!("1\t5\tframe-page\t{offset}\t10000"));
        let fields: Vec<&str> = reply.split('\t').collect();
        assert_eq!(
            &fields[..6],
            &["1", "5", "ok", "160", "48", &offset.to_string()]
        );
        let page = control::unhex(fields[6]).unwrap();
        if page.is_empty() {
            break;
        }
        body.extend_from_slice(&page);
        offset += page.len();
    }
    assert_eq!(body, frame.rgb);
    assert_eq!(
        ask(&mut c, &format!("1\t6\tframe-page\t{}\t1", frame.rgb.len())),
        format!("1\t6\tok\t160\t48\t{}\t-", frame.rgb.len())
    );
    assert_eq!(
        ask(
            &mut c,
            &format!("1\t7\tframe-page\t{}\t1", frame.rgb.len() + 1)
        ),
        refusal(7, "protocol")
    );
    assert_eq!(
        ask(
            &mut c,
            &format!("1\t8\tframe-page\t0\t{}", driven::PAGE_BYTES + 1)
        ),
        refusal(8, "limit")
    );
    assert_eq!(ask(&mut c, "1\t9\tframe-page\t0"), refusal(9, "protocol"));
    assert_eq!(
        ask(&mut c, "1\t9\tframe-page\t0\t0"),
        refusal(9, "protocol")
    );
    // The largest page, hex-doubled, still frames under the ceiling.
    c.surface = Surface::new(640, 160, Scale::new(1).unwrap()).unwrap();
    let reply = ask(
        &mut c,
        &format!("1\t10\tframe-page\t0\t{}", driven::PAGE_BYTES),
    );
    assert!(reply.starts_with("1\t10\tok\t640\t160\t0\t"));
    let page = control::unhex(reply.rsplit('\t').next().unwrap()).unwrap();
    assert_eq!(page.len(), driven::PAGE_BYTES);
    assert!(control::frame(reply.as_bytes()).is_ok());
}

#[test]
fn every_driven_reply_reuses_the_same_storage() {
    let mut owned = Counter::new();
    let mut reused = Counter::new();
    let mut out = String::with_capacity(1024);
    let ptr = out.as_ptr();
    for (query, attempts) in [
        ("1\t1\tactions", 0),
        ("1\t2\tstate", 0),
        ("1\t3\taction\tincrement", 0),
        ("1\t18446744073709551615\tfocus\t1", 0),
        ("1\t5\tdouble", 0),
        ("1\t6\tkey\tff", 0),
        ("1\t7\ttext", 2),
        ("1\t8\tframe", 1),
        ("1\t9\tframe-page\t0\t200", 1),
        ("1\t10\tframe-page\t23040\t1", 1),
        ("1\t11\taction\tadd\t5000", 0),
        ("bad", 0),
    ] {
        reused.admission = td_alloc::Alloc::new(attempts);
        driven::request_into(&mut reused, query.as_bytes(), &mut out);
        assert_eq!(out, ask(&mut owned, query), "{query}");
        assert_eq!(ptr, out.as_ptr(), "{query}");
    }
    assert_eq!(reused.count, 2);
    assert!(reused.focused);
}

#[test]
fn state_reserves_once_and_short_command_storage_prevents_effects() {
    let mut counter = Counter::new();
    counter.admission = td_alloc::Alloc::new(1);
    assert!(ask(&mut counter, "1\t7\tstate").contains("\tok\t"));
    assert_eq!(ask(&mut counter, "1\t8\tstate"), refusal(8, "limit"));
    let mut out = String::from("old");
    driven::request_into(&mut counter, b"1\t9\taction\tincrement", &mut out);
    assert_eq!(out, refusal(9, "limit"));
    assert_eq!(counter.count, 0);
    driven::request_into(&mut counter, b"1\t9\taction\tincrement", &mut out);
    assert_eq!(out, "1\t9\tok\tchanged");
    assert_eq!(counter.count, 1);
}

#[test]
fn streamed_state_refusal_restores_the_prefix_and_reuse_needs_no_growth() {
    let none = td_alloc::Alloc::new(0);
    let mut out = String::from("猫");
    let result = driven::StateReply::new(17, &mut out, &none)
        .stream_in(&none, |_| panic!("header must fit first"));
    assert_eq!(result, Err(control::Error::Limit));
    assert_eq!(out, "猫");
    let large = "z".repeat(control::MAX_FRAME);
    out.reserve(64);
    let result = driven::StateReply::new(17, &mut out, &none).stream_in(&none, |writer| {
        write!(writer, "a=1")?;
        write!(writer, "\tb={large}")
    });
    assert_eq!(result, Err(control::Error::Limit));
    assert_eq!(out, "猫");
    out.reserve(large.len() + 64);
    driven::StateReply::new(17, &mut out, &none)
        .stream_in(&none, |writer| write!(writer, "a=1\tb={large}"))
        .unwrap();
    assert_eq!(out, format!("猫1\t17\tok\ta=1\tb={large}"));
}

#[test]
fn custom_replies_admit_storage_before_committing_effects() {
    let mut c = Counter::new();
    c.count = 3;
    c.admission = td_alloc::Alloc::new(0);
    let mut out = String::new();
    driven::request_into(&mut c, b"1\t9\tdouble", &mut out);
    assert_eq!(out, refusal(9, "limit"));
    assert_eq!(c.count, 3);
    let ptr = out.as_ptr();
    driven::request_into(&mut c, b"1\t9\tdouble", &mut out);
    assert_eq!(out, "1\t9\tok\t6");
    assert_eq!(out.as_ptr(), ptr);
    assert_eq!(c.count, 6);
    assert_eq!(ask(&mut c, "1\t9\tdouble\tbad"), refusal(9, "unknown"));
    assert_eq!(c.count, 6);
}

#[test]
fn custom_fields_size_before_encoding_and_reuse_the_line() {
    let mut c = Counter::new();
    let word = "abc".repeat(256);
    let query = format!("1\t10\tfields\t{word}");
    let expected = format!("1\t10\tok\tword\t{}\t-", hex(word.as_bytes()));
    c.admission = td_alloc::Alloc::new(0);
    assert_eq!(ask(&mut c, &query), refusal(10, "limit"));
    c.admission = td_alloc::Alloc::new(1);
    let mut out = ask(&mut c, &query);
    assert_eq!(out, expected);
    let ptr = out.as_ptr();
    driven::request_into(&mut c, query.as_bytes(), &mut out);
    assert_eq!(out, expected);
    assert_eq!(out.as_ptr(), ptr);
}

#[test]
fn frame_scratch_clears_untouched_pixels_and_recovers_after_refused_growth() {
    struct Empty(Surface);
    impl Composition for Empty {
        fn surface(&self) -> Surface {
            self.0
        }
        fn emit(&self, _: Rect, _: &mut dyn FnMut(Draw)) {}
    }

    let scene = Counter::new();
    let expected = driven::paint(&scene).unwrap();
    let mut scratch = driven::FrameScratch::default();
    let none = td_alloc::Alloc::new(0);
    let (surface, rgb) = scratch.capture(&td_alloc::Alloc::new(1), &scene).unwrap();
    assert_eq!(surface, expected.surface);
    assert_eq!(rgb, expected.rgb);
    assert!(rgb.iter().any(|&b| b != 0));
    let smaller = Surface::new(80, 16, surface.scale).unwrap();
    let (_, blank) = scratch.capture(&none, &Empty(smaller)).unwrap();
    assert_eq!(blank, &[0; 80 * 16 * 3]);
    let larger = Surface::new(320, 96, surface.scale).unwrap();
    assert_eq!(
        scratch.capture(&none, &Empty(larger)),
        Err(td_ui::raster::Error::Limit)
    );
    assert_eq!(scratch.capture(&none, &scene).unwrap().1, expected.rgb);
}

#[test]
fn session_scratch_reuses_both_readbacks_without_reusing_results() {
    let mut scratch = driven::Scratch::default();
    let mut c = Counter::new();
    let mut reference = Counter::new();
    let mut out = String::with_capacity(1024);
    for (verb, attempts, limited) in [
        ("text", 2, false),
        ("frame", 1, false),
        ("action\tincrement", 0, false),
        ("text", 0, false),
        ("frame-page\t0\t200", 0, false),
        ("frame", 0, false),
        ("resize\t320\t96\t1", 0, false),
        ("text", 1, true), // The second grid refuses growth.
        ("frame-page\t0\t200", 0, true),
        ("resize\t80\t16\t1", 0, false),
        ("frame", 0, false),
        ("text", 0, false),
        ("frame-page\t3841\t1", 0, false),
        ("frame-page\t3840\t1", 0, false),
    ] {
        let query = format!("1\t8\t{verb}");
        c.admission = td_alloc::Alloc::new(attempts);
        scratch.request_into(&mut c, query.as_bytes(), &mut out);
        let expected = if limited {
            refusal(8, "limit")
        } else {
            ask(&mut reference, &query)
        };
        assert_eq!(out, expected, "{verb}");
    }
}

#[test]
fn frame_requests_alone_need_the_callers_font_and_can_retry() {
    let mut c = Counter::new();
    let mut scratch = td_widgets::driven::Scratch::default();
    let mut out = String::new();
    let count = std::cell::Cell::new(0);
    let face = td_ui::font::pinned().unwrap();
    let get = || {
        count.set(count.get() + 1);
        td_ui::raster::cell_font(&face)
    };
    for verb in ["state", "text", "frame\textra", "frame-page\t0\t0"] {
        let line = format!("1\t7\t{verb}");
        scratch.request_into(&mut c, line.as_bytes(), &mut out, get);
        assert_eq!(out, ask(&mut Counter::new(), &line));
    }
    assert_eq!(count.get(), 0);
    scratch.request_into(&mut c, b"1\t7\tframe", &mut out, || {
        Err(td_ui::raster::Error::Limit)
    });
    assert_eq!(out, refusal(7, "limit"));
    for verb in ["frame", "frame-page\t0\t5"] {
        let line = format!("1\t7\t{verb}");
        scratch.request_into(&mut c, line.as_bytes(), &mut out, get);
        assert_eq!(out, ask(&mut Counter::new(), &line));
    }
    assert_eq!(count.get(), 2);
}

#[test]
fn only_well_formed_capture_verbs_borrow_the_scene_once() {
    let mut c = Counter::new();
    for verb in [
        "state",
        "actions",
        "key\tff",
        "text\textra",
        "frame\t1",
        "frame-page\t0\t0",
        "frame-page\t0\t262145",
    ] {
        let _ = ask(&mut c, &format!("1\t7\t{verb}"));
        assert_eq!(c.compositions.get(), 0, "{verb}");
    }
    for verb in ["text", "frame", "frame-page\t1\t2", "frame-page\t23041\t1"] {
        let _ = ask(&mut c, &format!("1\t8\t{verb}"));
        assert_eq!(c.compositions.replace(0), 1, "{verb}");
    }
}

#[test]
fn the_seam_runs_behind_the_replay_runner() {
    let mut c = Counter::new();
    let mut stream = Vec::new();
    for request in [
        &b"1\t1\taction\tadd\t7"[..],
        b"1\t2\tstate",
        b"1\t3\tnope",
        b"1\t4\ttext",
    ] {
        stream.extend_from_slice(&frame(request).unwrap());
    }
    let mut output = Vec::new();
    td_ui::replay::run(&mut stream.as_slice(), &mut output, |bytes| {
        driven::request(&mut c, bytes)
    })
    .unwrap();
    let mut replies = Vec::new();
    let mut rest = output.as_slice();
    while !rest.is_empty() {
        let length = u32::from_be_bytes(rest[..4].try_into().unwrap()) as usize;
        replies.push(String::from_utf8(rest[4..4 + length].to_vec()).unwrap());
        rest = &rest[4 + length..];
    }
    assert_eq!(
        replies,
        [
            "1\t1\tok\tchanged".to_string(),
            "1\t2\tok\tcount=7\tfocus=0\tpointer=-\tticks=0".to_string(),
            refusal(3, "unknown"),
            format!("1\t4\tok\t3\t20\t{}", hex(b"count=7\n\n *lurred")),
        ]
    );
}

/// A private directory for a socket, as a window's runtime directory is.
struct Directory(std::path::PathBuf);

impl Directory {
    fn new() -> Self {
        use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
        use std::sync::atomic::{AtomicU64, Ordering};
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let path = std::env::temp_dir().join(format!(
            "tdui-driven-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::DirBuilder::new()
            .mode(0o700)
            .create(&path)
            .unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700)).unwrap();
        Self(path)
    }
}

impl Drop for Directory {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn next_job(worker: &Worker<Payload>) -> Job<Payload> {
    let until = Instant::now() + Duration::from_secs(2);
    loop {
        if let Some(job) = worker.try_request().unwrap() {
            return job;
        }
        assert!(Instant::now() < until, "worker request timeout");
        std::thread::sleep(Duration::from_millis(1));
    }
}

/// One request on its own connection, as the worker serves them.
fn send(path: &std::path::Path, request: &[u8]) -> UnixStream {
    let mut peer = UnixStream::connect(path).unwrap();
    peer.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
    peer.write_all(&frame(request).unwrap()).unwrap();
    peer
}

fn reply(peer: &mut UnixStream) -> String {
    let mut length = [0u8; 4];
    peer.read_exact(&mut length).unwrap();
    let mut payload = vec![0u8; u32::from_be_bytes(length) as usize];
    peer.read_exact(&mut payload).unwrap();
    String::from_utf8(payload).unwrap()
}

#[test]
fn a_payload_is_judged_on_the_worker_thread_and_answered_on_the_turn() {
    use td_ui::control::Parse;
    // The envelope and the field count are refused before any turn.
    for (bad, id) in [
        ("2\t1\tstate", 0),
        ("1\tx\tstate", 0),
        ("1\t5", 5),
        ("1\t6\taction\tadd\t1\t2\t3\t4\t5\t6\t7\t8", 6),
    ] {
        let refused = Payload::parse(bad.as_bytes()).err().unwrap();
        assert_eq!(refused.response(), refusal(id, "protocol"), "{bad}");
        assert_eq!(
            Payload::parse_owned(bad.as_bytes().to_vec()).err(),
            Some(refused)
        );
    }
    let bytes = b"1\t7\taction\tadd\t3".to_vec();
    let ptr = bytes.as_ptr();
    let owned = Payload::parse_owned(bytes).unwrap();
    assert_eq!(owned.bytes().as_ptr(), ptr);
    let mut c = Counter::new();
    let payload = Payload::parse(b"1\t7\taction\tadd\t3").ok().unwrap();
    assert_eq!(payload.bytes(), b"1\t7\taction\tadd\t3");
    assert_eq!(
        driven::request(&mut c, payload.bytes()),
        "1\t7\tok\tchanged"
    );

    // The wiring a window uses: the worker parses, the turn answers.
    let dir = Directory::new();
    let path = dir.0.join("control");
    let worker = Worker::<Payload>::start(Socket::bind(&path).unwrap()).unwrap();
    let mut peer = send(&path, b"1\t8\taction\tincrement");
    let job = next_job(&worker);
    assert!(job
        .respond_with(|payload| driven::request(&mut c, payload.bytes()))
        .unwrap());
    assert_eq!(reply(&mut peer), "1\t8\tok\tchanged");
    // A generic verb's arity is the turn's refusal over the socket too.
    let mut peer = send(&path, b"1\t9\tstate\textra");
    let job = next_job(&worker);
    assert!(job
        .respond_with(|payload| driven::request(&mut c, payload.bytes()))
        .unwrap());
    assert_eq!(reply(&mut peer), refusal(9, "protocol"));
    // A malformed envelope never becomes a job.
    let mut peer = send(&path, b"2\t10\tstate");
    assert_eq!(reply(&mut peer), refusal(0, "protocol"));
    assert!(worker.try_request().unwrap().is_none());
    let mut peer = send(&path, b"1\t11\tstate");
    let job = next_job(&worker);
    assert_eq!(job.request().bytes(), b"1\t11\tstate");
    assert!(job
        .respond_with(|payload| driven::request(&mut c, payload.bytes()))
        .unwrap());
    assert_eq!(
        reply(&mut peer),
        "1\t11\tok\tcount=4\tfocus=0\tpointer=-\tticks=0"
    );
    worker.close().unwrap();
    assert!(!path.exists());
}

#[test]
fn borrowed_ppm_validates_before_admission_and_leaves_the_frame_available() {
    let one = td_alloc::Alloc::new(1);
    let mut frame = driven::Frame {
        surface: Surface::new(1, 1, Scale::default()).unwrap(),
        rgb: vec![4, 5],
    };
    assert_eq!(
        frame.ppm_in(&one),
        Err(td_ui::raster::Error::InvalidArgument)
    );
    assert_eq!(frame.ppm(), b"P6\n1 1\n255\n\x04\x05");
    frame.rgb.push(6);
    assert_eq!(frame.ppm_in(&one).unwrap(), b"P6\n1 1\n255\n\x04\x05\x06");
    assert_eq!(frame.ppm_in(&one), Err(td_ui::raster::Error::Limit));
    assert_eq!(frame.rgb, [4, 5, 6]);
    assert_eq!(frame.ppm(), frame.into_ppm().unwrap());
}

#[test]
fn owned_ppm_reuses_spare_capacity_and_admits_tiny_frames() {
    let surface = Surface::new(1, 1, Scale::default()).unwrap();
    let frame = |rgb| driven::Frame { surface, rgb };
    let mut rgb = Vec::with_capacity(14);
    rgb.extend_from_slice(&[4, 5, 6]);
    let base = rgb.as_ptr();
    let no = td_alloc::Alloc::new(0);
    let output = frame(rgb).into_ppm_in(&no).unwrap();
    assert_eq!(output, b"P6\n1 1\n255\n\x04\x05\x06");
    assert_eq!(base, output.as_ptr());
    assert!(frame(vec![4, 5, 6]).into_ppm_in(&no).is_err());
    assert_eq!(
        frame(vec![4, 5, 6])
            .into_ppm_in(&td_alloc::Alloc::new(1))
            .unwrap(),
        output
    );
    for bad in [vec![4], vec![4, 5, 6, 7]] {
        assert!(frame(bad).into_ppm().is_err());
    }
}

#[test]
fn adopting_an_xrgb_frame_keeps_its_allocation_and_skips_row_padding() {
    let surface = Surface::new(1, 2, Scale::default()).unwrap();
    let pixels = vec![3, 2, 1, 0, 9, 9, 9, 9, 6, 5, 4, 0, 8, 8, 8, 8, 7];
    let base = pixels.as_ptr();
    let frame = driven::Frame::from_xrgb(surface, 8, pixels).unwrap();
    assert_eq!(frame.surface, surface);
    assert_eq!(frame.rgb.as_ptr(), base);
    assert_eq!(frame.rgb, [1, 2, 3, 4, 5, 6]);
    assert!(driven::Frame::from_xrgb(surface, 8, vec![0; 15]).is_err());
}
