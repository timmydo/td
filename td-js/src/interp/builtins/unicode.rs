//! Unicode string methods over a rooted, flat UTF-16 receiver (§22.1.3).
use super::text::Text;
use super::{fault, Abrupt, Engine, ErrorKind, Host, Piece, X};
use crate::{StrRef, Value};
use td_nfc::{Admission, Cell, Cursor, Read, Reader, Scratch, Source, Status};
use td_unicode as unicode;

impl Engine {
    fn append_scalar(&mut self, out: &mut Text, c: char) -> X<()> {
        for &unit in c.encode_utf16(&mut [0; 2]).iter() {
            self.push_unit(out, unit)?;
        }
        Ok(())
    }

    // Only sigma requires context. Consecutive probes see disjoint runs
    // of case-ignorable characters because sigma itself ends such a run.
    fn cased_after(&mut self, host: &mut dyn Host, s: StrRef, mut at: usize) -> X<bool> {
        while let Some(code) = self.next_code_point(s, &mut at)? {
            self.charge(host, 1)?;
            let Some(c) = char::from_u32(code) else {
                return Ok(false);
            };
            if !unicode::is_case_ignorable(c) {
                return Ok(unicode::is_cased(c));
            }
        }
        Ok(false)
    }

    pub(super) fn change_case(
        &mut self,
        host: &mut dyn Host,
        s: StrRef,
        upper: bool,
        out: &mut Text,
    ) -> X<Value> {
        let mut before = false;
        let mut at = 0;
        while let Some(code) = self.next_code_point(s, &mut at)? {
            self.charge(host, 1)?;
            let Some(c) = char::from_u32(code) else {
                self.push_unit(out, code as u16)?;
                before = false;
                continue;
            };
            if upper {
                for mapped in unicode::full_uppercase(c).map_err(|_| fault())?.iter() {
                    self.append_scalar(out, mapped)?;
                }
            } else {
                if c == 'Σ' && before && !self.cased_after(host, s, at)? {
                    self.append_scalar(out, 'ς')?;
                } else {
                    for mapped in unicode::full_lowercase(c).map_err(|_| fault())?.iter() {
                        self.append_scalar(out, mapped)?;
                    }
                }
                if !unicode::is_case_ignorable(c) {
                    before = unicode::is_cased(c);
                }
            }
        }
        self.text_value(out)
    }

    pub(super) fn normalize_string(
        &mut self,
        host: &mut dyn Host,
        s: StrRef,
        form: Value,
        out: &mut Text,
    ) -> X<Value> {
        let (compatibility, compose) = if form.is_undefined() {
            (false, true)
        } else {
            let form = self.flat_string(host, form)?;
            let text = self.heap.string(form)?;
            let matches = |name: &str| text.units().eq(name.encode_utf16());
            if matches("NFC") {
                (false, true)
            } else if matches("NFD") {
                (false, false)
            } else if matches("NFKC") {
                (true, true)
            } else if matches("NFKD") {
                (true, false)
            } else {
                return Err(self.throw(ErrorKind::Range, &[Piece::S("Invalid normalization form")]));
            }
        };
        if compose {
            self.normalize_runs::<true>(host, s, compatibility, out)?;
        } else {
            self.normalize_runs::<false>(host, s, compatibility, out)?;
        }
        self.text_value(out)
    }

    // Keep the shared scratch off the path that can call into script.
    // Lone surrogates pass through unchanged and separate scalar runs.
    #[inline(never)]
    fn normalize_runs<const COMPOSE: bool>(
        &mut self,
        host: &mut dyn Host,
        s: StrRef,
        compatibility: bool,
        out: &mut Text,
    ) -> X<()> {
        let mut scratch = Scratch::new();
        let mut live = Live { engine: self, host };
        let mut start = 0;
        let mut at = 0;
        loop {
            let end = at;
            live.step()?;
            let code = live.engine.next_code_point(s, &mut at)?;
            if code.and_then(char::from_u32).is_some() {
                continue;
            }
            if start < end {
                let mut cursor = Cursor::new(
                    Run::<COMPOSE> {
                        s,
                        at: start,
                        end,
                        compatibility,
                        pending: None,
                        index: 0,
                    },
                    &mut scratch,
                );
                loop {
                    match cursor.poll(&mut live).map_err(|e| match e {
                        td_nfc::Error::Source(e) => e,
                        td_nfc::Error::InvalidState => fault(),
                    })? {
                        Status::Scalar(c) => {
                            live.step()?;
                            live.engine.append_scalar(out, c)?;
                        }
                        Status::Yield => {}
                        Status::Complete => break,
                    }
                }
            }
            let Some(lone) = code else {
                return live.engine.check_host(live.host);
            };
            live.engine.push_unit(out, lone as u16)?;
            start = at;
        }
    }
}

struct Live<'a> {
    engine: &'a mut Engine,
    host: &'a mut dyn Host,
}
impl Admission for Live<'_> {
    type Error = Abrupt;
    fn step(&mut self) -> X<()> {
        self.engine.charge(self.host, 1)
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct Run<const COMPOSE: bool> {
    s: StrRef,
    at: usize,
    end: usize,
    compatibility: bool,
    pending: Option<unicode::Decomposition<18>>,
    index: usize,
}
impl<const COMPOSE: bool> Source for Run<COMPOSE> {
    type Error = Abrupt;
    fn at(&self, other: &Self) -> bool {
        self == other
    }
    fn compose(left: char, right: char) -> X<Option<char>> {
        if COMPOSE {
            unicode::compose(left, right).map_err(|_| fault())
        } else {
            Ok(None)
        }
    }
    fn is_encoding_problem(&self) -> bool {
        false
    }
    fn turns(&self) -> u8 {
        32
    }
}
impl<const COMPOSE: bool> Reader<Live<'_>> for Run<COMPOSE> {
    fn read(&mut self, live: &mut Live<'_>) -> X<Read> {
        live.step()?;
        if self.pending.is_none() {
            if self.at == self.end {
                return Ok(Read::End);
            }
            let c = live
                .engine
                .next_code_point(self.s, &mut self.at)?
                .and_then(char::from_u32)
                .ok_or_else(fault)?;
            self.pending = Some(
                unicode::normalization_decomposition(c, self.compatibility).map_err(|_| fault())?,
            );
            self.index = 0;
        }
        let pending = self.pending.as_ref().ok_or_else(fault)?;
        let value = pending.iter().nth(self.index).ok_or_else(fault)?;
        self.index += 1;
        if self.index == pending.iter().len() {
            self.pending = None;
            self.index = 0;
        }
        let class = unicode::combining_class(value).map_err(|_| fault())?;
        Ok(Read::Cell(Cell { value, class }))
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::panic, clippy::indexing_slicing)]
    use crate::tests::run::{engine, Opts, TestHost};

    #[test]
    fn cursor_storage_and_cancellation() {
        use super::{Cursor, Run, Scratch};
        assert_eq!(core::mem::size_of::<Scratch>(), 3072);
        assert!(core::mem::size_of::<Run<true>>() <= 128);
        assert!(core::mem::size_of::<Cursor<'_, Run<true>>>() <= 768);
        let (_budget, mut e) = engine(Opts::default());
        let mut host = TestHost {
            cancel: true,
            ..TestHost::default()
        };
        let mut out = e.text_buffer().unwrap();
        let source = e.heap.alloc_str("é").unwrap();
        e.tpush(source.into()).unwrap();
        assert_eq!(
            e.normalize_runs::<true>(&mut host, source, false, &mut out),
            Err(super::Abrupt::Term(crate::Termination::Cancelled))
        );
    }

    // UAX #15 NormalizationTest invariants for every row and column.
    #[test]
    fn official_unicode_17_normalization_equations() {
        let corpus = crate::tests::unicode_inputs::load(
            &std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../td-unicode/unicode/17.0.0"),
        )
        .unwrap();
        let tests = corpus
            .iter()
            .find(|i| i.pin.name == "NormalizationTest.txt")
            .unwrap();
        let (_budget, mut e) = engine(Opts::default());
        let mut host = TestHost::default();
        let mut out = e.text_buffer().unwrap();
        let mut rows = 0;
        let mut part_one = false;
        let mut listed = std::collections::BTreeSet::new();
        for (n, line) in tests.text.lines().enumerate() {
            let data = line.split('#').next().unwrap().trim();
            if data.starts_with('@') {
                part_one = data == "@Part1";
                continue;
            }
            if data.is_empty() {
                continue;
            }
            let cols: Vec<String> = data
                .split(';')
                .take(5)
                .map(|s| {
                    s.split_ascii_whitespace()
                        .map(|hex| char::from_u32(u32::from_str_radix(hex, 16).unwrap()).unwrap())
                        .collect()
                })
                .collect();
            assert_eq!(cols.len(), 5);
            if part_one {
                let mut chars = cols[0].chars();
                assert!(listed.insert(chars.next().unwrap()));
                assert!(chars.next().is_none());
            }
            for (i, text) in cols.iter().enumerate() {
                e.rooted(|e| {
                    let s = e.heap.alloc_str(text)?;
                    e.tpush(s.into())?;
                    for (compat, compose, want) in [
                        (false, true, if i < 3 { 1 } else { 3 }),
                        (false, false, if i < 3 { 2 } else { 4 }),
                        (true, true, 3),
                        (true, false, 4),
                    ] {
                        out.clear();
                        if compose {
                            e.normalize_runs::<true>(&mut host, s, compat, &mut out)?;
                        } else {
                            e.normalize_runs::<false>(&mut host, s, compat, &mut out)?;
                        }
                        assert!(
                            out.iter().copied().eq(cols[want].encode_utf16()),
                            "line {}, col {i}, expected {want}",
                            n + 1
                        );
                    }
                    Ok(())
                })
                .unwrap();
            }
            rows += 1;
        }
        assert_eq!(rows, 20034);
        // A lone scalar with identity decomposition has nothing to
        // reorder or compose in any form.
        for c in (0..=0x10ffff).filter_map(char::from_u32) {
            if !listed.contains(&c) {
                for compatibility in [false, true] {
                    assert!(
                        td_unicode::normalization_decomposition(c, compatibility)
                            .unwrap()
                            .iter()
                            .eq([c]),
                        "{c:?}"
                    );
                }
            }
        }
    }
}
