//! Date.parse (§21.4.3.2). Accept the Date Time String Format and the
//! engine's English toString and toUTCString results.

use super::format::{DAYS, MONTHS};
use super::{make, Engine, Host, Value, X};

impl Engine {
    pub(super) fn date_parse(&mut self, h: &mut dyn Host, v: Value) -> X<Option<i64>> {
        self.rooted(|e| {
            let s = e.string_of(h, v)?;
            let mut text = [0_u8; 96];
            let len = e.heap.string_len(s)?;
            let Some(buf) = text.get_mut(..len) else {
                return Ok(None);
            };
            e.tpush(s.into())?;
            e.charge_date(h, len as u32)?;
            e.heap.flatten(s)?;
            for (b, unit) in buf.iter_mut().zip(e.heap.string(s)?.units()) {
                if unit > 127 {
                    return Ok(None);
                }
                *b = unit as u8;
            }
            let input = core::str::from_utf8(buf).map_err(|_| super::fault())?;
            let mut parser = Parser(input.trim_ascii());
            Ok(if parser.0.starts_with(|c: char| c.is_ascii_alphabetic()) {
                parser.english(h)
            } else {
                parser.iso(h)
            })
        })
    }
}

struct Parser<'a>(&'a str);

impl Parser<'_> {
    fn eat(&mut self, token: &str) -> bool {
        if let Some(rest) = self.0.strip_prefix(token) {
            self.0 = rest;
            true
        } else {
            false
        }
    }

    fn require(&mut self, token: &str) -> Option<()> {
        self.eat(token).then_some(())
    }

    fn digits(&mut self, n: usize) -> Option<i32> {
        let s = self.0.get(..n)?;
        if !s.bytes().all(|c| c.is_ascii_digit()) {
            return None;
        }
        self.0 = self.0.get(n..)?;
        s.parse().ok()
    }

    fn sign(&mut self) -> Option<i32> {
        if self.eat("-") {
            Some(-1)
        } else if self.eat("+") {
            Some(1)
        } else {
            None
        }
    }

    fn iso(&mut self, host: &dyn Host) -> Option<i64> {
        let year = if let Some(sign) = self.sign() {
            let y = self.digits(6)?;
            if sign < 0 && y == 0 {
                return None;
            }
            y * sign
        } else {
            self.digits(4)?
        };
        let (mut month, mut date) = (1, 1);
        if self.eat("-") {
            month = self.digits(2)?;
            if self.eat("-") {
                date = self.digits(2)?;
            }
        }
        let time = self.eat("T") || self.eat("t") || self.eat(" ");
        let clock = if time { self.clock(true)? } else { [0; 4] };
        let offset = if !time || self.eat("Z") || self.eat("z") {
            Some(0)
        } else if let Some(sign) = self.sign() {
            Some(self.zone(sign, true)?)
        } else {
            None
        };
        self.finish(host, year, month, date, clock, offset)
    }

    fn english(&mut self, host: &dyn Host) -> Option<i64> {
        DAYS.iter().find(|day| self.eat(day))?;
        let utc = self.eat(",");
        self.require(" ")?;
        let date = if utc {
            let date = self.digits(2)?;
            self.require(" ")?;
            Some(date)
        } else {
            None
        };
        let month = MONTHS.iter().position(|name| self.eat(name))? as i32 + 1;
        self.require(" ")?;
        let date = if let Some(date) = date {
            date
        } else {
            let date = self.digits(2)?;
            self.require(" ")?;
            date
        };
        let negative = self.eat("-");
        let len = self.0.bytes().take_while(u8::is_ascii_digit).count();
        if !(4..=6).contains(&len) {
            return None;
        }
        let year = self.digits(len)? * if negative { -1 } else { 1 };
        self.require(" ")?;
        let clock = self.clock(false)?;
        self.require(" GMT")?;
        let offset = if utc {
            0
        } else {
            let sign = self.sign()?;
            self.zone(sign, false)?
        };
        self.finish(host, year, month, date, clock, Some(offset))
    }

    fn clock(&mut self, iso: bool) -> Option<[i32; 4]> {
        let hour = self.digits(2)?;
        self.require(":")?;
        let minute = self.digits(2)?;
        let (mut second, mut ms) = (0, 0);
        if self.eat(":") {
            second = self.digits(2)?;
            if iso && self.eat(".") {
                let n = self.0.bytes().take_while(u8::is_ascii_digit).count();
                if n == 0 || (hour == 24 && self.0.get(..n)?.bytes().any(|c| c != b'0')) {
                    return None;
                }
                let digits = n.min(3);
                ms = self.digits(digits)? * 10_i32.pow((3 - digits) as u32);
                self.0 = self.0.get(n - digits..)?;
            }
        } else if !iso {
            return None;
        }
        if hour > 24
            || minute >= 60
            || second >= 60
            || (hour == 24 && (!iso || minute != 0 || second != 0))
        {
            return None;
        }
        Some([hour, minute, second, ms])
    }

    fn zone(&mut self, sign: i32, iso: bool) -> Option<i32> {
        let hour = self.digits(2)?;
        if iso {
            self.eat(":");
        }
        let minute = self.digits(2)?;
        if minute >= 60 || hour > if iso { 23 } else { 25 } {
            return None;
        }
        Some(sign * (hour * 60 + minute))
    }

    fn finish(
        &self,
        host: &dyn Host,
        year: i32,
        month: i32,
        date: i32,
        clock: [i32; 4],
        offset: Option<i32>,
    ) -> Option<i64> {
        if !self.0.is_empty() || !(1..=12).contains(&month) || !(1..=31).contains(&date) {
            return None;
        }
        let [hour, minute, second, ms] = clock;
        let fields = [
            year,
            month - 1,
            date,
            hour,
            minute - offset.unwrap_or(0),
            second,
            ms,
        ];
        make(host, fields.map(f64::from), offset.is_none())
    }
}
