//! Joint iteration. Each private list entry contains an iterator,
//! its cached next method, result key, padding and current value.
use super::{fault, Abrupt, Args, Engine, Host, ObjRef, Own, Record, Transform, Value, U, X};
use crate::heap::iterator::ZipMode;
use crate::heap::{Attrs, PropertyKey};
use crate::interp::props::{Key, Keys};

const NEXT: u32 = 1;
const NAME: u32 = 2;
const PAD: u32 = 3;
const ITEM: u32 = 4;
const WIDTH: usize = 5;

impl Engine {
    fn zip_option(&mut self, h: &mut dyn Host, options: Value, name: &str) -> X<Value> {
        let key = self.heap.intern_str(name)?;
        self.tpush(key.into())?;
        self.get(h, options, Key::Prop(PropertyKey::String(key)))
    }

    fn zip_options(&mut self, h: &mut dyn Host, options: Value) -> X<(ZipMode, Value)> {
        if options.is_undefined() {
            return Ok((ZipMode::Shortest, U));
        }
        if options.object().is_none() {
            return Err(self.type_error("Expected zip options object"));
        }
        let mode = self.zip_option(h, options, "mode")?;
        if mode.is_undefined() {
            return Ok((ZipMode::Shortest, U));
        }
        if let Some(s) = mode.string() {
            if self.heap.string_len(s)? <= "shortest".len() {
                self.tpush(mode)?;
                self.heap.flatten(s)?;
                let text = self.heap.string(s)?;
                if text.units().eq("shortest".encode_utf16()) {
                    return Ok((ZipMode::Shortest, U));
                }
                if text.units().eq("strict".encode_utf16()) {
                    return Ok((ZipMode::Strict, U));
                }
                if text.units().eq("longest".encode_utf16()) {
                    let padding = self.zip_option(h, options, "padding")?;
                    if !padding.is_undefined() && padding.object().is_none() {
                        return Err(self.type_error("Expected zip padding object"));
                    }
                    self.tpush(padding)?;
                    return Ok((ZipMode::Longest, padding));
                }
            }
        }
        Err(self.type_error("Invalid zip mode"))
    }

    pub(super) fn iterator_zip(&mut self, h: &mut dyn Host, a: &Args, keyed: bool) -> X<Value> {
        let src = self.arg(a, 0)?;
        let Some(obj) = src.object() else {
            return Err(self.type_error("Expected zip input object"));
        };
        let (mode, padding) = self.zip_options(h, self.arg(a, 1)?)?;
        let list = self.new_array()?;
        self.tpush(list.into())?;
        let acquire = if keyed {
            self.zip_keyed_inputs(h, obj, list)
        } else {
            let method = self.iterator_method(h, src)?;
            self.consume_iterable(h, src, method, |e, h, v, _| {
                // Close the accumulated inputs before the outer iterator.
                match e.zip_input(h, list, U, v) {
                    Err(Abrupt::Throw) => e.zip_close(h, list, true),
                    r => r,
                }
            })
            .map(|_| ())
        };
        let result = acquire.and_then(|()| self.zip_padding(h, list, keyed, padding));
        if result == Err(Abrupt::Throw) {
            self.zip_close(h, list, true)?;
        }
        result?;
        self.new_iterator_helper(
            Record {
                iterator: list,
                next: U,
            },
            Transform::Zip { keyed, mode },
            0,
        )
    }

    fn zip_input(&mut self, h: &mut dyn Host, list: ObjRef, name: Value, v: Value) -> X<()> {
        let record = self.flattenable(h, v, false)?;
        for item in [record.iterator.into(), record.next, name, U, U] {
            self.array_append(list, item)?;
        }
        Ok(())
    }

    fn zip_keyed_inputs(&mut self, h: &mut dyn Host, obj: ObjRef, list: ObjRef) -> X<()> {
        let keys = self.own_keys_list(h, obj, Keys::All)?;
        self.tpush(keys.into())?;
        for i in 0..self.elements_len(keys)? {
            self.charge(h, 1)?;
            let name = self.element(keys, i)?;
            let key = Self::key_from_list(name)?;
            match self.get_own_property(h, obj, key)? {
                Own::Data(_, a) | Own::Accessor(_, _, a) if a.has(Attrs::ENUMERABLE) => {}
                _ => continue,
            }
            self.rooted(|e| {
                let v = e.get(h, obj.into(), key)?;
                if v.is_undefined() {
                    return Ok(());
                }
                e.tpush(v)?;
                e.zip_input(h, list, name, v)
            })?;
        }
        Ok(())
    }

    fn zip_padding(
        &mut self,
        h: &mut dyn Host,
        list: ObjRef,
        keyed: bool,
        padding: Value,
    ) -> X<()> {
        if padding.is_undefined() {
            return Ok(());
        }
        let offsets = (0..self.elements_len(list)?).step_by(WIDTH);
        if keyed {
            for i in offsets {
                self.charge(h, 1)?;
                let key = Self::key_from_list(self.element(list, i + NAME)?)?;
                let v = self.get(h, padding, key)?;
                self.array_put(list, i + PAD, v)?;
            }
            return Ok(());
        }
        let method = self.iterator_method(h, padding)?;
        let (it, next) = self.iterator_record(h, padding, method)?;
        for i in offsets {
            let Some(v) = self.iterator_step(h, it, next, true)? else {
                return Ok(());
            };
            self.array_put(list, i + PAD, v)?;
        }
        self.iterator_close(h, it, false)
    }

    fn zip_forget(&mut self, list: ObjRef, i: u32) -> X<()> {
        self.array_put(list, i, U)?;
        self.array_put(list, i + NEXT, U)?;
        Ok(())
    }

    pub(super) fn zip_close(
        &mut self,
        h: &mut dyn Host,
        list: ObjRef,
        mut throwing: bool,
    ) -> X<()> {
        for i in (0..self.elements_len(list)?).step_by(WIDTH).rev() {
            self.charge(h, 1)?;
            let it = self.element(list, i)?;
            if !it.is_undefined() {
                match self.iterator_close(h, it, throwing) {
                    Err(Abrupt::Throw) => throwing = true,
                    r => r?,
                }
                self.zip_forget(list, i)?;
            }
        }
        if throwing {
            Err(Abrupt::Throw)
        } else {
            Ok(())
        }
    }

    pub(super) fn zip_step(
        &mut self,
        h: &mut dyn Host,
        list: ObjRef,
        keyed: bool,
        mode: ZipMode,
    ) -> X<Option<Value>> {
        let mut any = false;
        let mut checking_done = false;
        for i in (0..self.elements_len(list)?).step_by(WIDTH) {
            self.charge(h, 1)?;
            let it = self.element(list, i)?;
            let value = if it.is_undefined() {
                None
            } else {
                let next = self.element(list, i + NEXT)?;
                let result = self.iterator_step(h, it, next, !checking_done);
                if !matches!(result, Ok(Some(_))) {
                    self.zip_forget(list, i)?;
                }
                if result == Err(Abrupt::Throw) {
                    self.zip_close(h, list, true)?;
                }
                result?
            };
            if matches!(mode, ZipMode::Strict) {
                if i == 0 && value.is_none() {
                    checking_done = true;
                }
                if checking_done != value.is_none() {
                    let err = self.type_error("Zip inputs have different lengths");
                    if err == Abrupt::Throw {
                        self.zip_close(h, list, true)?;
                    }
                    return Err(err);
                }
                if checking_done {
                    continue;
                }
            }
            let v = if let Some(v) = value {
                any = true;
                v
            } else if matches!(mode, ZipMode::Longest) {
                self.element(list, i + PAD)?
            } else {
                self.zip_close(h, list, false)?;
                return Ok(None);
            };
            self.array_put(list, i + ITEM, v)?;
        }
        if !any {
            return Ok(None);
        }
        let out = if keyed {
            self.heap.alloc_object(None)?
        } else {
            self.new_array()?
        };
        self.tpush(out.into())?;
        for i in (0..self.elements_len(list)?).step_by(WIDTH) {
            self.charge(h, 1)?;
            let v = self.element(list, i + ITEM)?;
            if keyed {
                let key = Self::key_from_list(self.element(list, i + NAME)?)?;
                if !self.define_data(h, out.into(), key, v)? {
                    return Err(fault());
                }
            } else {
                self.array_append(out, v)?;
            }
            self.array_put(list, i + ITEM, U)?;
        }
        Ok(Some(out.into()))
    }
}
