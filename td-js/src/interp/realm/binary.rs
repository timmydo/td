//! Binary data intrinsics (§25).
use super::{Attrs, Engine, Native as N, I, K, METHOD, X};

impl Engine {
    pub(super) fn make_binary(&mut self) -> X<()> {
        let ctor = self.intr_obj(I::ArrayBufferCtor)?;
        let key = self.key(K::Str("isView"))?;
        self.put_native(ctor, key, N::BufferIsView, METHOD)?;
        let species = self.key(K::Sym(I::SymSpecies))?;
        self.put_accessor(ctor, species, Some(N::ArraySpecies), None)?;
        let buffer = self.intr_obj(I::ArrayBufferProto)?;
        let view = self.intr_obj(I::DataViewProto)?;
        for (target, name, getter) in [
            (buffer, "byteLength", N::BufferByteLength),
            (buffer, "detached", N::BufferDetached),
            (buffer, "immutable", N::BufferImmutable),
            (buffer, "maxByteLength", N::BufferMaxByteLength),
            (buffer, "resizable", N::BufferResizable),
            (view, "buffer", N::ViewBuffer),
            (view, "byteLength", N::ViewByteLength),
            (view, "byteOffset", N::ViewByteOffset),
        ] {
            let key = self.key(K::Str(name))?;
            self.put_accessor(target, key, Some(getter), None)?;
        }
        for (target, name, method) in [
            (buffer, "resize", N::BufferResize),
            (buffer, "slice", N::BufferSlice),
            (buffer, "sliceToImmutable", N::BufferSliceImmutable),
            (buffer, "transfer", N::BufferTransfer),
            (buffer, "transferToFixedLength", N::BufferTransferFixed),
            (buffer, "transferToImmutable", N::BufferTransferImmutable),
            (view, "getInt8", N::ViewGetInt8),
            (view, "setInt8", N::ViewSetInt8),
            (view, "getUint8", N::ViewGetUint8),
            (view, "setUint8", N::ViewSetUint8),
            (view, "getInt16", N::ViewGetInt16),
            (view, "setInt16", N::ViewSetInt16),
            (view, "getUint16", N::ViewGetUint16),
            (view, "setUint16", N::ViewSetUint16),
            (view, "getInt32", N::ViewGetInt32),
            (view, "setInt32", N::ViewSetInt32),
            (view, "getUint32", N::ViewGetUint32),
            (view, "setUint32", N::ViewSetUint32),
            (view, "getFloat16", N::ViewGetFloat16),
            (view, "setFloat16", N::ViewSetFloat16),
            (view, "getFloat32", N::ViewGetFloat32),
            (view, "setFloat32", N::ViewSetFloat32),
            (view, "getBigInt64", N::ViewGetBigInt64),
            (view, "setBigInt64", N::ViewSetBigInt64),
            (view, "getBigUint64", N::ViewGetBigUint64),
            (view, "setBigUint64", N::ViewSetBigUint64),
            (view, "getFloat64", N::ViewGetFloat64),
            (view, "setFloat64", N::ViewSetFloat64),
        ] {
            let key = self.key(K::Str(name))?;
            self.put_native(target, key, method, METHOD)?;
        }
        for (target, name) in [(buffer, "ArrayBuffer"), (view, "DataView")] {
            let key = self.key(K::Sym(I::SymToStringTag))?;
            let tag = self.heap.intern_str(name)?;
            self.heap
                .define_own(target, key, tag.into(), Attrs::new(Attrs::CONFIGURABLE))?;
        }
        Ok(())
    }
}
