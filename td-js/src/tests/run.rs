//! A test host for the interpreter: `print` into a string, a clock that
//! moves as it is read, a deadline and a cancel flag the test sets.

use super::KEY;
use crate::heap::object::Class;
use crate::heap::PropertyKey;
use crate::interp::numconv_for_tests::number_text;
use crate::{Engine, EngineOptions, Host, Outcome, StrView, Value, ValueKind};
use td_alloc::Budget;

#[derive(Default)]
pub(crate) struct TestHost {
    pub out: String,
    pub clock: u64,
    pub wall_time: i64,
    pub zone: Option<(i64, [i32; 2])>,
    pub random: u64,
    /// Include the clock read on script entry when targeting a later
    /// poll in a built-in or job.
    pub deadline: Option<u64>,
    pub cancel: bool,
    pub deny_eval: bool,
    pub imports: bool,
    /// Cancel once this many lines have been printed.
    pub cancel_after_lines: Option<usize>,
}

impl Host for TestHost {
    fn allow_dynamic_import(&self) -> bool {
        self.imports
    }
    fn allow_compile_strings(&self) -> bool {
        !self.deny_eval
    }
    fn random_u64(&mut self) -> u64 {
        self.random = self
            .random
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        self.random
    }
    fn print(&mut self, text: StrView<'_>) {
        self.out
            .extend(char::decode_utf16(text.units()).map(|c| c.unwrap_or('\u{FFFD}')));
        self.out.push('\n');
        if let Some(n) = self.cancel_after_lines {
            if self.out.lines().count() >= n {
                self.cancel = true;
            }
        }
    }
    fn wall_time_ms(&mut self) -> i64 {
        self.wall_time
    }
    fn utc_offset_seconds(&self, unix_seconds: i64) -> i32 {
        match self.zone {
            Some((at, [a, b])) => {
                if unix_seconds < at {
                    a
                } else {
                    b
                }
            }
            None => 0,
        }
    }
    fn time_zone_offsets(&self) -> &[i32] {
        match &self.zone {
            Some((_, offsets)) => offsets,
            None => &[],
        }
    }
    fn now(&mut self) -> u64 {
        self.clock += 1;
        self.clock
    }
    fn deadline(&self) -> Option<u64> {
        self.deadline
    }
    fn cancelled(&self) -> bool {
        self.cancel
    }
}

pub(crate) struct Run {
    pub out: String,
    pub outcome: Outcome,
    pub result: String,
}

#[derive(Clone, Copy)]
pub(crate) struct Opts {
    pub stress: bool,
    pub verify: bool,
    pub fuel: u64,
    pub budget: usize,
}

impl Default for Opts {
    fn default() -> Opts {
        Opts {
            stress: false,
            verify: false,
            fuel: u64::MAX / 4,
            budget: 256 << 20,
        }
    }
}

pub(crate) fn options(o: Opts) -> EngineOptions {
    EngineOptions {
        hash_key: KEY,
        stress: o.stress,
        verify: o.verify,
        print: true,
    }
}

pub(crate) fn engine(o: Opts) -> (Budget, Engine) {
    let budget = Budget::new(o.budget).unwrap();
    let engine = Engine::new(&budget, options(o)).unwrap();
    (budget, engine)
}

#[track_caller]
pub(super) fn cases(list: &[(&str, &str)]) {
    for &(src, want) in list {
        for stress in [false, true] {
            let (_, mut e) = engine(Opts {
                stress,
                verify: stress,
                ..Opts::default()
            });
            let mut host = TestHost::default();
            let fuel = if stress { 1 } else { u64::MAX / 4 };
            let mut out = e.run_script(&mut host, src.as_bytes(), fuel).unwrap();
            while out == Outcome::Suspended {
                out = e.resume(&mut host, fuel).unwrap()
            }
            assert_eq!(
                (out, host.out.as_str()),
                (Outcome::Normal, want),
                "{src}: {}",
                display(&e, e.result().unwrap())
            );
        }
    }
}

pub(crate) fn run(src: &str) -> Run {
    run_opts(src, Opts::default())
}

pub(crate) fn run_opts(src: &str, o: Opts) -> Run {
    let (_budget, mut e) = engine(o);
    let mut host = TestHost::default();
    let outcome = e.run_script(&mut host, src.as_bytes(), o.fuel).unwrap();
    let result = display(&e, e.result().unwrap());
    Run {
        out: host.out,
        outcome,
        result,
    }
}

fn units_of(e: &Engine, v: Value) -> Option<String> {
    let s = v.string()?;
    let view = e.heap().string(s).ok()?;
    Some(
        char::decode_utf16(view.units())
            .map(|c| c.unwrap_or('\u{FFFD}'))
            .collect(),
    )
}

/// A value as the tests compare it, read without running script: an
/// error as `Name: message`.
pub(crate) fn display(e: &Engine, v: Value) -> String {
    match v.kind() {
        ValueKind::Undefined => "undefined".into(),
        ValueKind::Null => "null".into(),
        ValueKind::Boolean => (v == Value::TRUE).to_string(),
        ValueKind::Number => number_text(v.as_number().unwrap()),
        ValueKind::BigInt => "<bigint>".into(),
        ValueKind::String => units_of(e, v).unwrap_or_else(|| "<rope>".into()),
        ValueKind::Symbol => "Symbol()".into(),
        ValueKind::Object => {
            let h = e.heap();
            let o = v.object().unwrap();
            let find = |name: &str| -> Option<String> {
                let mut at = Some(o);
                while let Some(x) = at {
                    for (k, val, _) in own_props(e, x) {
                        if k == name {
                            return units_of(e, val);
                        }
                    }
                    at = h.proto(x).unwrap();
                }
                None
            };
            if let (Some(n), Some(m)) = (find("name"), find("message")) {
                return format!("{n}: {m}");
            }
            match h.class(o).unwrap() {
                Class::Array { .. } => "[array]".into(),
                Class::Closure { .. } | Class::Native(_) => "[function]".into(),
                _ => "[object]".into(),
            }
        }
    }
}

pub(crate) fn own_props(e: &Engine, o: crate::ObjRef) -> Vec<(String, Value, u8)> {
    let h = e.heap();
    let mut keys = td_alloc::BudgetVec::new(h.budget()).unwrap();
    h.own_keys(o, &mut keys).unwrap();
    keys.iter()
        .filter_map(|&k| match k {
            PropertyKey::String(s) => {
                let name = units_of(e, s.into())?;
                let (val, attrs) = h.get_own(o, k).ok()??;
                Some((name, val, attrs.bits()))
            }
            PropertyKey::Symbol(_) => None,
        })
        .collect()
}
