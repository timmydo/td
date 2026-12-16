//! The shared %TypedArray% intrinsic and numeric constructors (§23.2).
use super::super::typed::TYPES;
use super::{Attrs, Engine, Native as N, ObjRef, I, K, METHOD, X};
use crate::value::Value;

impl Engine {
    pub(super) fn make_typed(&mut self, global: ObjRef) -> X<()> {
        let ctor = self.new_native(N::TypedArrayCtor)?;
        self.set_intr(I::TypedArrayCtor, ctor.into())?;
        let root = self
            .heap
            .alloc_object(Some(self.intr_obj(I::ObjectProto)?))?;
        self.set_intr(I::TypedArrayProto, root.into())?;
        let prototype = self.key(K::Atom(I::Prototype))?;
        let constructor = self.key(K::Atom(I::Constructor))?;
        self.heap
            .define_own(ctor, prototype, root.into(), Attrs::new(0))?;
        self.heap
            .define_own(root, constructor, ctor.into(), Attrs::new(METHOD))?;
        for &(element, native, id, proto, name) in TYPES {
            let key = self.key(K::Str(name))?;
            let c = self.put_native(global, key, native, METHOD)?;
            self.set_intr(id, c.into())?;
            self.heap.set_proto(c, Some(ctor))?;
            let p = self.heap.alloc_object(Some(root))?;
            self.set_intr(proto, p.into())?;
            self.heap
                .define_own(c, prototype, p.into(), Attrs::new(0))?;
            self.heap
                .define_own(p, constructor, c.into(), Attrs::new(METHOD))?;
            let width = Value::int(element.width() as i32);
            let key = self.key(K::Str("BYTES_PER_ELEMENT"))?;
            for target in [c, p] {
                self.heap.define_own(target, key, width, Attrs::new(0))?;
            }
        }
        let species = self.key(K::Sym(I::SymSpecies))?;
        for (target, name, method) in [
            (I::Uint8ArrayCtor, "fromHex", N::Uint8FromHex),
            (I::Uint8ArrayCtor, "fromBase64", N::Uint8FromBase64),
            (I::Uint8ArrayProto, "setFromHex", N::Uint8SetFromHex),
            (I::Uint8ArrayProto, "setFromBase64", N::Uint8SetFromBase64),
            (I::Uint8ArrayProto, "toHex", N::Uint8ToHex),
            (I::Uint8ArrayProto, "toBase64", N::Uint8ToBase64),
        ] {
            let key = self.key(K::Str(name))?;
            self.put_native(self.intr_obj(target)?, key, method, METHOD)?;
        }
        self.put_accessor(ctor, species, Some(N::ArraySpecies), None)?;
        for (name, method) in [("from", N::TypedFrom), ("of", N::TypedOf)] {
            let key = self.key(K::Str(name))?;
            self.put_native(ctor, key, method, METHOD)?;
        }
        for (key, getter) in [
            (K::Str("buffer"), N::TypedBuffer),
            (K::Str("byteLength"), N::TypedByteLength),
            (K::Str("byteOffset"), N::TypedByteOffset),
            (K::Str("length"), N::TypedLength),
            (K::Sym(I::SymToStringTag), N::TypedTag),
        ] {
            let key = self.key(key)?;
            self.put_accessor(root, key, Some(getter), None)?;
        }
        for (name, method) in [
            ("at", N::TypedAt),
            ("copyWithin", N::TypedCopyWithin),
            ("entries", N::TypedEntries),
            ("every", N::TypedEvery),
            ("fill", N::TypedFill),
            ("filter", N::TypedFilter),
            ("find", N::TypedFind),
            ("findIndex", N::TypedFindIndex),
            ("findLast", N::TypedFindLast),
            ("findLastIndex", N::TypedFindLastIndex),
            ("forEach", N::TypedForEach),
            ("includes", N::TypedIncludes),
            ("indexOf", N::TypedIndexOf),
            ("join", N::TypedJoin),
            ("keys", N::TypedKeys),
            ("lastIndexOf", N::TypedLastIndexOf),
            ("map", N::TypedMap),
            ("reduce", N::TypedReduce),
            ("reduceRight", N::TypedReduceRight),
            ("reverse", N::TypedReverse),
            ("set", N::TypedSet),
            ("slice", N::TypedSlice),
            ("some", N::TypedSome),
            ("sort", N::TypedSort),
            ("subarray", N::TypedSubarray),
            ("toLocaleString", N::TypedToLocaleString),
            ("toReversed", N::TypedToReversed),
            ("toSorted", N::TypedToSorted),
            ("values", N::TypedValues),
            ("with", N::TypedWith),
        ] {
            let key = self.key(K::Str(name))?;
            let f = self.put_native(root, key, method, METHOD)?;
            if method == N::TypedValues {
                let it = self.key(K::Sym(I::SymIterator))?;
                self.heap
                    .define_own(root, it, f.into(), Attrs::new(METHOD))?;
            }
        }
        let key = self.key(K::Atom(I::ToString))?;
        let ap = self.intr_obj(I::ArrayProto)?;
        let method = self
            .heap
            .get_own(ap, key)?
            .ok_or_else(super::super::fault)?
            .0;
        self.heap
            .define_own(root, key, method, Attrs::new(METHOD))?;
        Ok(())
    }
}
