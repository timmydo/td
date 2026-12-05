//! The review's costliest strokes per unit of `Work`: each a function
//! returning (path, stroke, map, region), the path an iterator so one
//! long enough to spend `DEFAULT_FILL_WORK` is never held.
//!
//! Timing needs a release build and a quiet machine, one test at a
//! time:
//!
//!   cargo test --release --test stroke_oracle -- --ignored \
//!       --test-threads=1 --nocapture time_probe
//!
//! `the_costliest_strokes_charge_what_they_cost` does not time: it
//! counts the units each construction is charged a cycle against a
//! floor (see `FLOORS`), and runs in a debug build with the rest.
//!
//! Measured at 29a22cf06 on the review's machine, where the commit
//! message's own worst case (dashed cubics above the region, 5.13 ns a
//! unit and 1.38 s there) took 3.8 ns a unit and 1.03 s:
//!
//!   hostile_four_segments        19.5 to 20.1 ns a unit   5.2 to 5.4 s
//!   quads_in_a_gap               18.5                     4.96
//!   cubics_in_a_gap              14.7                     3.94
//!   culled_dashed_cubics         10.8                     2.89
//!   lines_in_a_gap                9.5 (10.1 across)       2.55
//!   moves_and_closes              8.3                     2.23
//!   held_square_dots              7.7                     2.05
//!   moves                         5.6                     1.51
//!
//! and `held_square_dots` held 1.4 GiB the while (or was refused
//! `Alloc` at the next doubling past 512 MiB, where a gigabyte was not
//! to be had).
//!
//! After the review's fixes, on a machine where 29a22cf06 ran the
//! message's case at 3.9 ns, with lengths summed without `hypot`, a
//! cubic's length by forward differences, and segments, turns, curve
//! set-ups, curve pieces, arc pieces and a dashed line's clip charged:
//!
//!   dashed cubics above           1.8 ns a unit            0.49 s
//!   hostile_four_segments         4.1 to 4.2               1.10 to 1.13
//!   quads_in_a_gap                3.3                      0.90
//!   cubics_in_a_gap               2.9                      0.77
//!   culled_dashed_cubics          2.0                      0.53
//!   lines_in_a_gap                3.4 (3.7 across)         0.91 (0.99)
//!   moves_and_closes              2.4                      0.65
//!   held_square_dots              2.9
//!   moves                         2.0 to 2.1               0.52 to 0.57
//!
//! and `held_square_dots` is refused `Edges` past `MAX_FILL_EDGES / 4`
//! dots held, 4 MiB.
//!
//! Found since: hairline dots a quarter pixel apart on lines 8192
//! long just off the margin, 5.0 to 5.5 ns a unit (1.34 to 1.46 s)
//! while a line's pattern wrapped in its exact remainder was charged a
//! unit; 3.6 to 3.8 (0.97 to 1.02 s) charged its wrap.

use crate::oracle::{pen, region, Nothing};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Instant;
use td_ui::coverage::{Affine, FillError, Rasterizer, Region, Segment, Work, DEFAULT_FILL_WORK};
use td_ui::stroke::{Cap, Join, Stroke};

/// A stroke to cost: its path, pen, map and region.
type Case<I> = (I, Stroke<'static>, Affine, Region);

const SMALL: Region = Region {
    left: 0,
    top: 0,
    right: 16,
    bottom: 16,
};

/// Enough cycles of any construction here to spend the default budget.
const ENDLESS: u64 = 1 << 30;

fn dashed(dashes: &'static [f32], offset: f64, width: f64) -> Stroke<'static> {
    Stroke {
        dashes,
        dash_offset: offset,
        ..pen(width, Join::Miter, Cap::Butt)
    }
}

/// A pattern whose first gap never ends, entered at once: every
/// segment after is walked with the pen up.
fn in_a_gap() -> Stroke<'static> {
    dashed(&[0.001, 1e30], 1.0, 1.0)
}

/// `a`, `b`, `a`, `b` and on for `cycles` of the pair: a counted map,
/// so the path costs the stroke reading it as little as a path can.
fn alternate(cycles: u64, a: Segment, b: Segment) -> impl Iterator<Item = Segment> + Clone {
    (0..2 * cycles).map(move |i| if i % 2 == 0 { a } else { b })
}

/// A moveto to `start`, then `alternate`.
fn after(
    start: (f32, f32),
    cycles: u64,
    a: Segment,
    b: Segment,
) -> impl Iterator<Item = Segment> + Clone {
    (0..2 * cycles + 1).map(move |i| match i {
        0 => Segment::Move(start),
        i if i % 2 == 1 => a,
        _ => b,
    })
}

/// The commit message's worst case, for this machine's scale: dashed
/// cubics above the region, each its own subpath. A cycle is a moveto
/// and a cubic.
fn dashed_cubics_above(cycles: u64) -> Case<impl Iterator<Item = Segment> + Clone> {
    let path = alternate(
        cycles,
        Segment::Move((0.0, -3.0)),
        Segment::Cubic((5.0, -9.0), (11.0, -9.0), (16.0, -3.0)),
    );
    (path, dashed(&[3.0, 2.0], 0.0, 1.0), Affine::IDENTITY, SMALL)
}

/// Four segments that spend any budget: a cubic and a line 10²⁰ across
/// under a pen of 10¹⁵⁰, round, its one dash never ending, over a
/// region 3 wide and 8192 tall. Arc pieces halved through the region,
/// a unit each for a hull placed and tested. 19.5 ns a unit.
fn hostile_four_segments() -> Case<impl Iterator<Item = Segment> + Clone> {
    let path = [
        Segment::Move((1e20, 1e9)),
        Segment::Move((5e8, 0.0)),
        Segment::Cubic((1e20, 1e-45), (-1e-45, -1e20), (-0.0, -1.0)),
        Segment::Line((1e-30, 1e30)),
    ];
    let stroke = Stroke {
        width: 1e150,
        join: Join::Round,
        cap: Cap::Butt,
        miter_limit: 1.000_000_1,
        dashes: &[f32::MAX],
        dash_offset: 1e300,
    };
    let map = Affine {
        a: -1.0,
        e: 16.0,
        ..Affine::IDENTITY
    };
    (path.into_iter(), stroke, map, region(0, 0, 3, 8192))
}

/// Small quadratics above the region, in a gap of the pattern: each is
/// lifted, placed twice, its steps counted, its hull tested and its
/// length flattened, for 7 units (13 a cubic). 18.5 ns a unit. A cycle is two
/// quadratics.
fn quads_in_a_gap(cycles: u64) -> Case<impl Iterator<Item = Segment> + Clone> {
    let path = after(
        (0.0, -50.0),
        cycles,
        Segment::Quad((1.0, -49.5), (3.0, -50.0)),
        Segment::Quad((1.0, -50.5), (0.0, -50.0)),
    );
    (path, in_a_gap(), Affine::IDENTITY, SMALL)
}

/// The same of cubics. 14.7 ns a unit. A cycle is two cubics.
fn cubics_in_a_gap(cycles: u64) -> Case<impl Iterator<Item = Segment> + Clone> {
    let path = after(
        (0.0, -50.0),
        cycles,
        Segment::Cubic((1.0, -49.5), (2.0, -49.5), (3.0, -50.0)),
        Segment::Cubic((1.0, -50.5), (2.0, -50.5), (0.0, -50.0)),
    );
    (path, in_a_gap(), Affine::IDENTITY, SMALL)
}

/// Dashed cubics far above the region, each culled to its chord and its
/// length flattened in 4096 steps, a unit a step. 10.9 ns a unit. A
/// cycle is a moveto and a cubic.
fn culled_dashed_cubics(cycles: u64) -> Case<impl Iterator<Item = Segment> + Clone> {
    let path = alternate(
        cycles,
        Segment::Move((0.0, -9000.0)),
        Segment::Cubic((90000.0, -99000.0), (-90000.0, -99000.0), (16.0, -9000.0)),
    );
    (path, dashed(&[3.0, 2.0], 0.0, 1.0), Affine::IDENTITY, SMALL)
}

/// Lines back and forth above the region in a gap of the pattern: each
/// turned to, placed, clipped and skipped for 2 units. 9.5 ns a unit
/// (10.1 across the region's rows instead, at y = 8). A cycle is two
/// lines.
fn lines_in_a_gap(cycles: u64, y: f32) -> Case<impl Iterator<Item = Segment> + Clone> {
    let path = after(
        (0.0, y),
        cycles,
        Segment::Line((16.0, y)),
        Segment::Line((0.0, y)),
    );
    (path, in_a_gap(), Affine::IDENTITY, SMALL)
}

/// Lines 8192 long back and forth 1.2 pixels off a region a pixel
/// thin, just past the margin a hairline is clipped within, under a
/// pattern of dots a quarter pixel apart, round: each line turned to,
/// placed, clipped and skipped, its 31 508 periods wrapped in one exact
/// remainder. Along the region's row, or `down` its column. A cycle is
/// two lines.
fn hairline_dots_off_the_margin(
    cycles: u64,
    down: bool,
) -> Case<impl Iterator<Item = Segment> + Clone> {
    let (start, end, area) = if down {
        ((-1.2, 0.0), (-1.2, 8192.0), region(0, 0, 1, 8192))
    } else {
        ((0.0, -1.2), (8192.0, -1.2), region(0, 0, 8192, 1))
    };
    let path = after(start, cycles, Segment::Line(end), Segment::Line(start));
    let stroke = Stroke {
        dashes: &[0.0, 0.26],
        dash_offset: 0.0,
        ..pen(0.01, Join::Miter, Cap::Round)
    };
    (path, stroke, Affine::IDENTITY, area)
}

/// Zero-length subpaths under square caps with no direction anywhere in
/// the path: each is a dot held for one, 16 bytes for 3 units, so the
/// default budget holds 89 million of them, 1.4 GiB, before it is
/// spent (and they are all drawn at the path's end, along x). 7.7 ns a
/// unit. A cycle is a moveto and a close.
fn held_square_dots(cycles: u64) -> Case<impl Iterator<Item = Segment> + Clone> {
    let path = alternate(cycles, Segment::Move((3.0, 3.0)), Segment::Close);
    (
        path,
        pen(1.0, Join::Miter, Cap::Square),
        Affine::IDENTITY,
        SMALL,
    )
}

/// Subpaths of nothing, butt: a moveto and a close a cycle. 8.3 ns a
/// unit.
fn moves_and_closes(cycles: u64) -> Case<impl Iterator<Item = Segment> + Clone> {
    let path = alternate(cycles, Segment::Move((3.0, -5.0)), Segment::Close);
    (
        path,
        pen(1.0, Join::Round, Cap::Butt),
        Affine::IDENTITY,
        SMALL,
    )
}

/// Movetos alone, one a cycle. 5.6 ns a unit.
fn moves(cycles: u64) -> Case<impl Iterator<Item = Segment> + Clone> {
    let path = (0..cycles).map(|_| Segment::Move((3.0, -5.0)));
    (
        path,
        pen(1.0, Join::Round, Cap::Round),
        Affine::IDENTITY,
        SMALL,
    )
}

/// The stroke drawn to nowhere under `budget`: its result, the work it
/// spent, and the seconds it took.
fn spend(
    (path, stroke, map, area): Case<impl Iterator<Item = Segment>>,
    budget: u64,
) -> (Result<(), FillError>, u64, f64) {
    let mut work = Work::new(budget);
    let started = Instant::now();
    let result = Rasterizer::new().stroke(
        &UNLIMITED,
        path,
        &map,
        &stroke,
        area,
        &mut work,
        &mut Nothing,
    );
    (
        result,
        budget - work.left(),
        started.elapsed().as_secs_f64(),
    )
}

/// Nanoseconds a unit, the stroke spending the default budget.
fn cost(name: &str, case: Case<impl Iterator<Item = Segment>>) -> f64 {
    let (result, spent, seconds) = spend(case, DEFAULT_FILL_WORK);
    let each = seconds * 1e9 / spent.max(1) as f64;
    println!("{name}: {result:?} after {spent} units in {seconds:.2} s, {each:.2} ns a unit");
    assert_eq!(result, Err(FillError::Work), "{name} is to spend it all");
    each
}

/// What a unit may cost when a stroke spends the whole budget. DESIGN
/// ("Cost") states at most 4.2 ns for these, 1.13 s an op.
const CEILING_NS: f64 = 5.5;

#[test]
#[ignore = "timing: release, --test-threads=1"]
fn the_costliest_strokes_stay_under_the_ceiling_a_unit() {
    let reference = cost(
        "dashed cubics above (the message's)",
        dashed_cubics_above(ENDLESS),
    );
    let costs = [
        cost("hostile four segments", hostile_four_segments()),
        cost("quads in a gap", quads_in_a_gap(ENDLESS)),
        cost("cubics in a gap", cubics_in_a_gap(ENDLESS)),
        cost("culled dashed cubics", culled_dashed_cubics(ENDLESS)),
        cost("lines in a gap, above", lines_in_a_gap(ENDLESS, -50.0)),
        cost("lines in a gap, across", lines_in_a_gap(ENDLESS, 8.0)),
        cost(
            "hairline dots off the margin",
            hairline_dots_off_the_margin(ENDLESS, false),
        ),
        cost(
            "hairline dots off the margin, down",
            hairline_dots_off_the_margin(ENDLESS, true),
        ),
        cost("moves and closes", moves_and_closes(ENDLESS)),
        cost("moves", moves(ENDLESS)),
    ];
    let most = costs.iter().copied().fold(reference, f64::max);
    assert!(
        most <= CEILING_NS,
        "a unit costs up to {most:.1} ns ({:.1} times the message's worst case here): the \
         default budget is {:.1} s of it",
        most / reference,
        most * DEFAULT_FILL_WORK as f64 / 1e9
    );
}

/// Units a cycle, over `cycles` of them under the default budget.
fn units_a_cycle(case: Case<impl Iterator<Item = Segment>>, cycles: u64) -> f64 {
    let (result, spent, _) = spend(case, DEFAULT_FILL_WORK);
    assert_eq!(result, Ok(()));
    spent as f64 / cycles as f64
}

/// The least a cycle of each construction should be charged: the time
/// it took at 29a22cf06 on the review's machine, over the 3.8 ns a unit
/// the message's worst case cost there in the same run (102 units and
/// 392 ns a cycle), so none costs more a unit than that case. What each
/// was charged then is beside it
/// (`measure_the_costliest_strokes_a_cycle` prints these).
///
///                        ns a cycle   charged   floor
///   quads in a gap          260         14        68
///   cubics in a gap         380         26       100
///   culled dashed cubics  45800       4233     12000
///   lines in a gap        38 to 40       4        10
///   moves and closes         18          2         5
///   moves                   6.2          1         2
///
/// These are a reviewer's figures for one machine: a floor is a count
/// to move with the charges, not a law, and cheapening the work does
/// as well as charging for it. The four-segment case has no cycle;
/// only the timing test holds it.
///
/// Remade after the fixes cheapened the curves, from the nanoseconds a
/// cycle there over the same 3.8 ns a unit (the message's case itself
/// now costs 1.8):
///
///                        ns a cycle   charged   floor
///   quads in a gap          152         46        40
///   cubics in a gap         165         58        43
///   culled dashed cubics   8350       4232      2200
///   lines in a gap        40 to 44      12        11
///   moves and closes         16          6         4
///   moves                   6.6          3         2
///
/// and, found since and charged a remainder's wrap:
///
///   hairline dots off       75 to 76     20 to 21     19
///   the margin
struct Floors {
    quads: f64,
    cubics: f64,
    culled: f64,
    lines: f64,
    dots: f64,
    closes: f64,
    moves: f64,
}

const FLOORS: Floors = Floors {
    quads: 40.0,
    cubics: 43.0,
    culled: 2200.0,
    lines: 11.0,
    dots: 19.0,
    closes: 4.0,
    moves: 2.0,
};

#[test]
fn the_costliest_strokes_charge_what_they_cost() {
    let cycles = 2000;
    let charged = [
        (
            "quads in a gap",
            units_a_cycle(quads_in_a_gap(cycles), cycles),
            FLOORS.quads,
        ),
        (
            "cubics in a gap",
            units_a_cycle(cubics_in_a_gap(cycles), cycles),
            FLOORS.cubics,
        ),
        (
            "culled dashed cubics",
            units_a_cycle(culled_dashed_cubics(cycles), cycles),
            FLOORS.culled,
        ),
        (
            "lines in a gap, above",
            units_a_cycle(lines_in_a_gap(cycles, -50.0), cycles),
            FLOORS.lines,
        ),
        (
            "lines in a gap, across",
            units_a_cycle(lines_in_a_gap(cycles, 8.0), cycles),
            FLOORS.lines,
        ),
        (
            "hairline dots off the margin",
            units_a_cycle(hairline_dots_off_the_margin(cycles, false), cycles),
            FLOORS.dots,
        ),
        (
            "hairline dots off the margin, down",
            units_a_cycle(hairline_dots_off_the_margin(cycles, true), cycles),
            FLOORS.dots,
        ),
        (
            "moves and closes",
            units_a_cycle(moves_and_closes(cycles), cycles),
            FLOORS.closes,
        ),
        ("moves", units_a_cycle(moves(cycles), cycles), FLOORS.moves),
    ];
    let mut short = vec![];
    for (name, units, floor) in charged {
        println!("{name}: {units:.1} units a cycle, floor {floor}");
        if units < floor {
            short.push(format!("{name}: {units:.1} of {floor}"));
        }
    }
    assert!(short.is_empty(), "charged under their cost: {short:?}");
}

/// Units and nanoseconds a cycle of one construction.
fn measure(name: &str, case: Case<impl Iterator<Item = Segment>>, cycles: u64) {
    let (result, spent, seconds) = spend(case, DEFAULT_FILL_WORK);
    assert_eq!(result, Ok(()));
    let (units, each) = (spent as f64 / cycles as f64, seconds * 1e9 / cycles as f64);
    println!(
        "{name}: {units:.1} units and {each:.1} ns a cycle, {:.1} ns a unit",
        each / units
    );
}

/// What `FLOORS` is made from: run it to remake them on another
/// machine or after the charges move (the floor is the nanoseconds a
/// cycle over 3.8, the first line's nanoseconds a unit at 29a22cf06).
#[test]
#[ignore = "timing: release, --test-threads=1 --nocapture"]
fn measure_the_costliest_strokes_a_cycle() {
    let n = 1_000_000;
    measure(
        "dashed cubics above (the message's)",
        dashed_cubics_above(n),
        n,
    );
    measure("quads in a gap", quads_in_a_gap(n), n);
    measure("cubics in a gap", cubics_in_a_gap(n), n);
    measure("culled dashed cubics", culled_dashed_cubics(20_000), 20_000);
    measure("lines in a gap, above", lines_in_a_gap(n, -50.0), n);
    measure("lines in a gap, across", lines_in_a_gap(n, 8.0), n);
    let dots = 100_000;
    measure(
        "hairline dots off the margin",
        hairline_dots_off_the_margin(dots, false),
        dots,
    );
    measure(
        "hairline dots off the margin, down",
        hairline_dots_off_the_margin(dots, true),
        dots,
    );
    measure("moves and closes", moves_and_closes(n), n);
    measure("moves", moves(n), n);
    measure("held square dots", held_square_dots(100_000), 100_000);
}

/// This process's resident set in KiB, from /proc/self/status.
fn resident_kib() -> u64 {
    std::fs::read_to_string("/proc/self/status")
        .unwrap_or_default()
        .lines()
        .find(|line| line.starts_with("VmRSS:"))
        .and_then(|line| line.split_whitespace().nth(1))
        .and_then(|value| value.parse().ok())
        .unwrap_or(0)
}

/// The most the resident set grew while `run` ran, in MiB, sampled
/// every millisecond from another thread.
fn resident_growth_mib(run: impl FnOnce()) -> f64 {
    let before = resident_kib();
    let (stop, most) = (AtomicBool::new(false), AtomicU64::new(before));
    std::thread::scope(|scope| {
        scope.spawn(|| {
            while !stop.load(Ordering::Relaxed) {
                most.fetch_max(resident_kib(), Ordering::Relaxed);
                std::thread::sleep(std::time::Duration::from_millis(1));
            }
        });
        run();
        stop.store(true, Ordering::Relaxed);
    });
    (most.load(Ordering::Relaxed) - before) as f64 / 1024.0
}

/// A stroke holds no more than a fill does for a path it only reads:
/// the square dots waiting for a direction grew the review's process by
/// 1390 MiB before the default budget refused the stroke.
#[test]
#[ignore = "memory: 1.4 GiB at 29a22cf06; --test-threads=1"]
fn held_square_dots_are_bounded() {
    let mut outcome = None;
    let grown = resident_growth_mib(|| {
        outcome = Some(spend(held_square_dots(ENDLESS), DEFAULT_FILL_WORK));
    });
    let (result, spent, seconds) = outcome.unwrap();
    println!(
        "{result:?} after {spent} units in {seconds:.2} s; the resident set grew {grown:.0} MiB"
    );
    assert!(result.is_err());
    assert!(
        grown < 64.0,
        "{grown:.0} MiB held for dots awaiting a direction"
    );
}

/// The same without the budget's help: ten million dots, 160 MB of
/// them at 29a22cf06, in a path that then gives them a direction far
/// off the region.
#[test]
#[ignore = "memory; --test-threads=1"]
fn ten_million_held_dots_are_bounded() {
    let (dots, stroke, map, area) = held_square_dots(10_000_000);
    let path = dots.chain([Segment::Move((0.0, -900.0)), Segment::Line((9.0, -900.0))]);
    let mut outcome = None;
    let grown = resident_growth_mib(|| {
        outcome = Some(spend((path, stroke, map, area), DEFAULT_FILL_WORK));
    });
    let (result, spent, _) = outcome.unwrap();
    println!("{result:?} after {spent} units; the resident set grew {grown:.0} MiB");
    assert!(
        grown < 64.0,
        "{grown:.0} MiB held for dots awaiting a direction"
    );
}

static UNLIMITED: td_alloc::Alloc = td_alloc::Alloc::UNLIMITED;
