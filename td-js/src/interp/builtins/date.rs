//! Date (§21.4). Only actual Date instances carry [[DateValue]].
//! The prototype and even proxies for instances lack the slot.

mod civil;
mod format;
mod parse;

use super::super::natives::{Args, Native as N};
use super::super::ops::Hint;
use super::super::{fault, Engine, Host, I, X};
use crate::heap::object::Class;
use crate::value::Value;
use civil::{clip, full_year, local_time, make, offset, Parts};

fn number(time: Option<i64>) -> Value {
    time.map_or(Value::NAN, |t| Value::number(t as f64))
}

impl Engine {
    pub(crate) fn date_builtin(&mut self, h: &mut dyn Host, n: N, a: &Args) -> X<Value> {
        let arg = self.arg(a, 0)?;
        match n {
            N::DateCtor if a.new_target.is_undefined() => {
                let now = clip(h.wall_time_ms() as f64);
                return self.date_string(h, N::DateToString, now);
            }
            N::DateCtor => {
                let t = match a.argc {
                    0 => clip(h.wall_time_ms() as f64),
                    1 => self.date_from_value(h, arg)?,
                    _ => self.date_from_fields(h, a, true)?,
                };
                return Ok(self
                    .construct_from(h, a.new_target, I::DateProto, Class::Date(t))?
                    .into());
            }
            N::DateNow => return Ok(Value::number(h.wall_time_ms() as f64)),
            N::DateParse => return Ok(number(self.date_parse(h, arg)?)),
            N::DateUTC => return Ok(number(self.date_from_fields(h, a, false)?)),
            N::DateToJSON => return self.date_json(h, a.this),
            N::DateToPrimitive => return self.date_primitive(h, a.this, arg),
            _ => {}
        }
        let obj = a
            .this
            .object()
            .ok_or_else(|| self.type_error("Expected Date"))?;
        let Class::Date(old) = *self.heap.class(obj)? else {
            return Err(self.type_error("Expected Date"));
        };
        let new = match n {
            N::DateToString
            | N::DateToUTCString
            | N::DateToISOString
            | N::DateToDateString
            | N::DateToTimeString
            | N::DateToLocaleString
            | N::DateToLocaleDateString
            | N::DateToLocaleTimeString => return self.date_string(h, n, old),
            N::DateGetTime | N::DateValueOf => return Ok(number(old)),
            N::DateSetTime => clip(self.number_of(h, arg)?),
            _ => {
                // The time value was captured before any argument can run
                // script. Missing trailing fields inherit that snapshot.
                let (local, start, count) = match n {
                    N::DateSetYear => (true, 0, 1),
                    N::DateSetFullYear => (true, 0, 3),
                    N::DateSetUTCFullYear => (false, 0, 3),
                    N::DateSetMonth => (true, 1, 2),
                    N::DateSetUTCMonth => (false, 1, 2),
                    N::DateSetDate => (true, 2, 1),
                    N::DateSetUTCDate => (false, 2, 1),
                    N::DateSetHours => (true, 3, 4),
                    N::DateSetUTCHours => (false, 3, 4),
                    N::DateSetMinutes => (true, 4, 3),
                    N::DateSetUTCMinutes => (false, 4, 3),
                    N::DateSetSeconds => (true, 5, 2),
                    N::DateSetUTCSeconds => (false, 5, 2),
                    N::DateSetMilliseconds => (true, 6, 1),
                    N::DateSetUTCMilliseconds => (false, 6, 1),
                    _ => return date_get(h, n, old),
                };
                let wall = old.map_or(0, |t| if local { local_time(h, t) } else { t });
                let mut fields = Parts::new(wall).fields();
                for (i, field) in fields.iter_mut().skip(start).take(count).enumerate() {
                    if i > 0 && i as u32 >= a.argc {
                        break;
                    }
                    let value = self.number_of(h, self.arg(a, i as u32)?)?;
                    *field = if n == N::DateSetYear {
                        full_year(value)
                    } else {
                        value
                    };
                }
                if old.is_none() && start != 0 {
                    return Ok(Value::NAN);
                }
                if local {
                    self.charge_date(h, 0)?;
                }
                make(h, fields, local)
            }
        };
        let Class::Date(slot) = self.heap.class_mut(obj)? else {
            return Err(fault());
        };
        *slot = new;
        Ok(number(new))
    }

    fn date_from_value(&mut self, h: &mut dyn Host, v: Value) -> X<Option<i64>> {
        if let Some(o) = v.object() {
            if let Class::Date(t) = self.heap.class(o)? {
                return Ok(*t);
            }
        }
        let prim = self.primitive_of(h, v, Hint::Default)?;
        if prim.string().is_some() {
            self.date_parse(h, prim)
        } else {
            Ok(clip(self.number_of(h, prim)?))
        }
    }

    fn date_from_fields(&mut self, h: &mut dyn Host, a: &Args, local: bool) -> X<Option<i64>> {
        let mut fields = [f64::NAN, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0];
        for (i, field) in fields.iter_mut().take(a.argc as usize).enumerate() {
            let value = self.number_of(h, self.arg(a, i as u32)?)?;
            *field = if i == 0 { full_year(value) } else { value };
        }
        if local {
            self.charge_date(h, 0)?;
        }
        Ok(make(h, fields, local))
    }

    // Charge the possible zone scan up front, including for parsing
    // where the presence of an explicit offset is not known yet.
    fn charge_date(&mut self, h: &mut dyn Host, units: u32) -> X<()> {
        let offsets = h.time_zone_offsets().len().min(civil::MAX_OFFSETS);
        self.charge(h, units + offsets as u32)
    }

    fn date_json(&mut self, h: &mut dyn Host, v: Value) -> X<Value> {
        self.rooted(|e| {
            let obj = e.object_of(v)?;
            e.tpush(obj.into())?;
            let prim = e.primitive_of(h, obj.into(), Hint::Number)?;
            if prim.as_number().is_some_and(|n| !n.is_finite()) {
                return Ok(Value::NULL);
            }
            let f = e.get(h, obj.into(), e.intr_key(I::ToISOString)?)?;
            e.call(h, f, obj.into(), &[])
        })
    }

    fn date_primitive(&mut self, h: &mut dyn Host, v: Value, hint: Value) -> X<Value> {
        if v.object().is_none() {
            return Err(self.type_error("Expected an object"));
        }
        let order = if self.same_value(hint, self.intr(I::String)?)?
            || self.same_value(hint, self.intr(I::Default)?)?
        {
            Hint::String
        } else if self.same_value(hint, self.intr(I::Number)?)? {
            Hint::Number
        } else {
            return Err(self.type_error("Invalid primitive hint"));
        };
        self.ordinary_primitive(h, v, order)
    }
}

fn date_get(h: &dyn Host, n: N, old: Option<i64>) -> X<Value> {
    let Some(t) = old else {
        return Ok(Value::NAN);
    };
    if n == N::DateGetTimezoneOffset {
        return Ok(Value::number((-offset(h, t)) as f64 / 60.0));
    }
    let utc = matches!(
        n,
        N::DateGetUTCFullYear
            | N::DateGetUTCMonth
            | N::DateGetUTCDate
            | N::DateGetUTCDay
            | N::DateGetUTCHours
            | N::DateGetUTCMinutes
            | N::DateGetUTCSeconds
            | N::DateGetUTCMilliseconds
    );
    let p = Parts::new(if utc { t } else { local_time(h, t) });
    Ok(Value::number(match n {
        N::DateGetYear => p.year - 1900,
        N::DateGetFullYear | N::DateGetUTCFullYear => p.year,
        N::DateGetMonth | N::DateGetUTCMonth => i64::from(p.month) - 1,
        N::DateGetDate | N::DateGetUTCDate => i64::from(p.date),
        N::DateGetDay | N::DateGetUTCDay => i64::from(p.weekday),
        N::DateGetHours | N::DateGetUTCHours => p.hour,
        N::DateGetMinutes | N::DateGetUTCMinutes => p.minute,
        N::DateGetSeconds | N::DateGetUTCSeconds => p.second,
        N::DateGetMilliseconds | N::DateGetUTCMilliseconds => p.ms,
        _ => return Err(fault()),
    } as f64))
}
