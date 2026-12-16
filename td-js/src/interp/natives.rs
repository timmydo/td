//! Built-in functions (td-js/DESIGN.md, "Interpreter", "Built-ins"): one
//! table naming each, with the `name` and `length` its function object
//! carries and whether it is a constructor, and the dispatch from a
//! function object's number to the Rust that runs it. A built-in gets its
//! `this`, its arguments in registers and `new.target`; what it holds
//! across an allocation or a call into script it roots on the register
//! stack past the frames (`Engine::tpush`) until it returns.

use super::{fault, Engine, Host, X};
use crate::heap::object::Class;
use crate::heap::{Attrs, PropertyKey};
use crate::value::{ObjRef, Value};

macro_rules! natives {
    ($($variant:ident = $name:literal, $length:literal, $ctor:literal;)*) => {
        /// A built-in function, by its number in `TABLE`.
        #[derive(Clone, Copy, Debug, PartialEq, Eq)]
        #[repr(u32)]
        pub(crate) enum Native {
            $($variant,)*
            #[cfg(test)] TestGc,
            #[cfg(test)] TestScript,
            #[cfg(test)] TestDetach,
        }

        /// Each built-in's function `name`, `length` and whether it has
        /// [[Construct]], in `Native`'s order.
        pub(crate) const TABLE: &[(Native, &str, u8, bool)] = &[
            $((Native::$variant, $name, $length, $ctor),)*
            #[cfg(test)] (Native::TestGc, "gc", 0, false),
            #[cfg(test)] (Native::TestScript, "evalScript", 1, false),
            #[cfg(test)] (Native::TestDetach, "detachArrayBuffer", 1, false),
        ];
    };
}

natives! {
    RegExpCtor = "RegExp", 2, true;
    RegExpEscape = "escape", 1, false;
    RegExpExec = "exec", 1, false;
    RegExpTest = "test", 1, false;
    RegExpCompile = "compile", 2, false;
    RegExpToString = "toString", 0, false;
    RegExpNext = "next", 0, false;
    RegExpHasIndices = "get hasIndices", 0, false;
    RegExpGlobal = "get global", 0, false;
    RegExpIgnoreCase = "get ignoreCase", 0, false;
    RegExpMultiline = "get multiline", 0, false;
    RegExpDotAll = "get dotAll", 0, false;
    RegExpUnicode = "get unicode", 0, false;
    RegExpUnicodeSets = "get unicodeSets", 0, false;
    RegExpSticky = "get sticky", 0, false;
    RegExpFlags = "get flags", 0, false;
    RegExpSource = "get source", 0, false;
    RegExpMatch = "[Symbol.match]", 1, false;
    RegExpMatchAll = "[Symbol.matchAll]", 1, false;
    RegExpSearch = "[Symbol.search]", 1, false;
    RegExpReplace = "[Symbol.replace]", 2, false;
    RegExpSplit = "[Symbol.split]", 2, false;
    StringMatch = "match", 1, false;
    StringMatchAll = "matchAll", 1, false;
    StringSearch = "search", 1, false;
    AggregateErrorCtor = "AggregateError", 2, true;
    SuppressedErrorCtor = "SuppressedError", 3, true;
    ErrorIsError = "isError", 1, false;
    PromiseCtor = "Promise", 1, true;
    PromiseThen = "then", 2, false;
    PromiseCatch = "catch", 1, false;
    PromiseFinally = "finally", 1, false;
    PromiseResolve = "resolve", 1, false;
    PromiseReject = "reject", 1, false;
    PromiseRace = "race", 1, false;
    PromiseAllKeyed = "allKeyed", 1, false;
    PromiseAllSettledKeyed = "allSettledKeyed", 1, false;
    PromiseTry = "try", 1, false;
    PromiseAll = "all", 1, false;
    PromiseAllSettled = "allSettled", 1, false;
    PromiseAny = "any", 1, false;
    PromiseWithResolvers = "withResolvers", 0, false;
    PromiseFulfill = "", 1, false;
    PromiseFail = "", 1, false;
    PromiseExecutor = "", 2, false;
    PromiseThenFinally = "", 1, false;
    PromiseCatchFinally = "", 1, false;
    PromiseValueThunk = "", 0, false;
    PromiseThrower = "", 0, false;
    PromiseOnValue = "", 1, false;
    PromiseOnReason = "", 1, false;
    AsyncIteratorIdentity = "[Symbol.asyncIterator]", 0, false;
    AsyncFromSyncNext = "next", 0, false;
    AsyncFromSyncReturn = "return", 0, false;
    AsyncFromSyncThrow = "throw", 0, false;
    IteratorCtor = "Iterator", 0, true;
    IteratorConcat = "concat", 0, false;
    IteratorZip = "zip", 1, false;
    IteratorZipKeyed = "zipKeyed", 1, false;
    IteratorIncludes = "includes", 1, false;
    IteratorChunks = "chunks", 1, false;
    IteratorWindows = "windows", 1, false;
    IteratorJoin = "join", 1, false;
    IteratorFrom = "from", 1, false;
    IteratorGetConstructor = "get constructor", 0, false;
    IteratorSetConstructor = "set constructor", 1, false;
    IteratorGetTag = "get [Symbol.toStringTag]", 0, false;
    IteratorSetTag = "set [Symbol.toStringTag]", 1, false;
    IteratorHelperNext = "next", 0, false;
    IteratorHelperReturn = "return", 0, false;
    IteratorWrapperNext = "next", 0, false;
    IteratorWrapperReturn = "return", 0, false;
    IteratorDrop = "drop", 1, false;
    IteratorEvery = "every", 1, false;
    IteratorFilter = "filter", 1, false;
    IteratorFind = "find", 1, false;
    IteratorFlatMap = "flatMap", 1, false;
    IteratorForEach = "forEach", 1, false;
    IteratorMap = "map", 1, false;
    IteratorReduce = "reduce", 1, false;
    IteratorSome = "some", 1, false;
    IteratorTake = "take", 1, false;
    IteratorToArray = "toArray", 0, false;
    IteratorIdentity = "[Symbol.iterator]", 0, false;
    ArrayKeys = "keys", 0, false;
    ArrayValues = "values", 0, false;
    ArrayEntries = "entries", 0, false;
    ArrayNext = "next", 0, false;
    StringIterator = "[Symbol.iterator]", 0, false;
    StringNext = "next", 0, false;
    ObjectFromEntries = "fromEntries", 1, false;
    ObjectGroupBy = "groupBy", 2, false;
    ArrayAt = "at", 1, false;
    ArrayConcat = "concat", 1, false;
    ArrayCopyWithin = "copyWithin", 2, false;
    ArrayEvery = "every", 1, false;
    ArrayFill = "fill", 1, false;
    ArrayFilter = "filter", 1, false;
    ArrayFind = "find", 1, false;
    ArrayFindIndex = "findIndex", 1, false;
    ArrayFindLast = "findLast", 1, false;
    ArrayFindLastIndex = "findLastIndex", 1, false;
    ArrayFlat = "flat", 0, false;
    ArrayFlatMap = "flatMap", 1, false;
    ArrayForEach = "forEach", 1, false;
    ArrayIncludes = "includes", 1, false;
    ArrayIndexOf = "indexOf", 1, false;
    ArrayJoin = "join", 1, false;
    ArrayLastIndexOf = "lastIndexOf", 1, false;
    ArrayMap = "map", 1, false;
    ArrayPop = "pop", 0, false;
    ArrayPush = "push", 1, false;
    ArrayReduce = "reduce", 1, false;
    ArrayReduceRight = "reduceRight", 1, false;
    ArrayReverse = "reverse", 0, false;
    ArrayShift = "shift", 0, false;
    ArraySlice = "slice", 2, false;
    ArraySome = "some", 1, false;
    ArraySort = "sort", 1, false;
    ArraySplice = "splice", 2, false;
    ArrayToLocaleString = "toLocaleString", 0, false;
    ArrayToReversed = "toReversed", 0, false;
    ArrayToSorted = "toSorted", 1, false;
    ArrayToSpliced = "toSpliced", 2, false;
    ArrayUnshift = "unshift", 1, false;
    ArrayWith = "with", 2, false;
    ArrayFrom = "from", 1, false;
    ArrayFromAsync = "fromAsync", 1, false;
    ArrayIsArray = "isArray", 1, false;
    ArrayOf = "of", 0, false;
    WeakRefCtor = "WeakRef", 1, true;
    Deref = "deref", 0, false;
    RegistryCtor = "FinalizationRegistry", 1, true;
    Register = "register", 2, false;
    Unregister = "unregister", 1, false;
    WeakMapCtor = "WeakMap", 0, true;
    WeakMapDelete = "delete", 1, false;
    WeakMapGet = "get", 1, false;
    WeakMapGetOrInsert = "getOrInsert", 2, false;
    WeakMapGetOrInsertComputed = "getOrInsertComputed", 2, false;
    WeakMapHas = "has", 1, false;
    WeakMapSet = "set", 2, false;
    WeakSetCtor = "WeakSet", 0, true;
    WeakSetAdd = "add", 1, false;
    WeakSetDelete = "delete", 1, false;
    WeakSetHas = "has", 1, false;
    ProxyCtor = "Proxy", 2, true;
    ProxyRevocable = "revocable", 2, false;
    ProxyRevoke = "", 0, false;
    TypedArrayCtor = "TypedArray", 0, true;
    Int8ArrayCtor = "Int8Array", 3, true;
    Uint8ArrayCtor = "Uint8Array", 3, true;
    Int16ArrayCtor = "Int16Array", 3, true;
    Uint16ArrayCtor = "Uint16Array", 3, true;
    Int32ArrayCtor = "Int32Array", 3, true;
    Uint32ArrayCtor = "Uint32Array", 3, true;
    Float16ArrayCtor = "Float16Array", 3, true;
    Float32ArrayCtor = "Float32Array", 3, true;
    BigInt64ArrayCtor = "BigInt64Array", 3, true;
    BigUint64ArrayCtor = "BigUint64Array", 3, true;
    Float64ArrayCtor = "Float64Array", 3, true;
    Uint8ClampedArrayCtor = "Uint8ClampedArray", 3, true;
    TypedFrom = "from", 1, false;
    Uint8FromHex = "fromHex", 1, false;
    Uint8FromBase64 = "fromBase64", 1, false;
    Uint8SetFromHex = "setFromHex", 1, false;
    Uint8SetFromBase64 = "setFromBase64", 1, false;
    Uint8ToHex = "toHex", 0, false;
    Uint8ToBase64 = "toBase64", 0, false;
    TypedOf = "of", 0, false;
    TypedTag = "get [Symbol.toStringTag]", 0, false;
    TypedBuffer = "get buffer", 0, false;
    TypedByteLength = "get byteLength", 0, false;
    TypedByteOffset = "get byteOffset", 0, false;
    TypedLength = "get length", 0, false;
    TypedAt = "at", 1, false;
    TypedCopyWithin = "copyWithin", 2, false;
    TypedEntries = "entries", 0, false;
    TypedEvery = "every", 1, false;
    TypedFill = "fill", 1, false;
    TypedFilter = "filter", 1, false;
    TypedFind = "find", 1, false;
    TypedFindIndex = "findIndex", 1, false;
    TypedFindLast = "findLast", 1, false;
    TypedFindLastIndex = "findLastIndex", 1, false;
    TypedForEach = "forEach", 1, false;
    TypedIncludes = "includes", 1, false;
    TypedIndexOf = "indexOf", 1, false;
    TypedJoin = "join", 1, false;
    TypedKeys = "keys", 0, false;
    TypedLastIndexOf = "lastIndexOf", 1, false;
    TypedMap = "map", 1, false;
    TypedReduce = "reduce", 1, false;
    TypedReduceRight = "reduceRight", 1, false;
    TypedReverse = "reverse", 0, false;
    TypedSet = "set", 1, false;
    TypedSlice = "slice", 2, false;
    TypedSome = "some", 1, false;
    TypedSort = "sort", 1, false;
    TypedSubarray = "subarray", 2, false;
    TypedToLocaleString = "toLocaleString", 0, false;
    TypedToReversed = "toReversed", 0, false;
    TypedToSorted = "toSorted", 1, false;
    TypedValues = "values", 0, false;
    TypedWith = "with", 2, false;
    ArrayBufferCtor = "ArrayBuffer", 1, true;
    DataViewCtor = "DataView", 1, true;
    BufferIsView = "isView", 1, false;
    BufferResize = "resize", 1, false;
    BufferSlice = "slice", 2, false;
    BufferSliceImmutable = "sliceToImmutable", 2, false;
    BufferTransfer = "transfer", 0, false;
    BufferTransferFixed = "transferToFixedLength", 0, false;
    BufferTransferImmutable = "transferToImmutable", 0, false;
    BufferByteLength = "get byteLength", 0, false;
    BufferDetached = "get detached", 0, false;
    BufferImmutable = "get immutable", 0, false;
    BufferMaxByteLength = "get maxByteLength", 0, false;
    BufferResizable = "get resizable", 0, false;
    ViewBuffer = "get buffer", 0, false;
    ViewByteLength = "get byteLength", 0, false;
    ViewByteOffset = "get byteOffset", 0, false;
    ViewGetInt8 = "getInt8", 1, false;
    ViewSetInt8 = "setInt8", 2, false;
    ViewGetUint8 = "getUint8", 1, false;
    ViewSetUint8 = "setUint8", 2, false;
    ViewGetInt16 = "getInt16", 1, false;
    ViewSetInt16 = "setInt16", 2, false;
    ViewGetUint16 = "getUint16", 1, false;
    ViewSetUint16 = "setUint16", 2, false;
    ViewGetInt32 = "getInt32", 1, false;
    ViewSetInt32 = "setInt32", 2, false;
    ViewGetUint32 = "getUint32", 1, false;
    ViewSetUint32 = "setUint32", 2, false;
    ViewGetFloat16 = "getFloat16", 1, false;
    ViewSetFloat16 = "setFloat16", 2, false;
    ViewGetFloat32 = "getFloat32", 1, false;
    ViewSetFloat32 = "setFloat32", 2, false;
    ViewGetBigInt64 = "getBigInt64", 1, false;
    ViewSetBigInt64 = "setBigInt64", 2, false;
    ViewGetBigUint64 = "getBigUint64", 1, false;
    ViewSetBigUint64 = "setBigUint64", 2, false;
    ViewGetFloat64 = "getFloat64", 1, false;
    ViewSetFloat64 = "setFloat64", 2, false;
    MapCtor = "Map", 0, true;
    MapNext = "next", 0, false;
    MapSize = "get size", 0, false;
    MapClear = "clear", 0, false;
    MapDelete = "delete", 1, false;
    MapEntries = "entries", 0, false;
    MapForEach = "forEach", 1, false;
    MapGet = "get", 1, false;
    MapGetOrInsert = "getOrInsert", 2, false;
    MapGetOrInsertComputed = "getOrInsertComputed", 2, false;
    MapHas = "has", 1, false;
    MapKeys = "keys", 0, false;
    MapSet = "set", 2, false;
    MapValues = "values", 0, false;
    SetCtor = "Set", 0, true;
    SetNext = "next", 0, false;
    SetSize = "get size", 0, false;
    SetAdd = "add", 1, false;
    SetClear = "clear", 0, false;
    SetDelete = "delete", 1, false;
    SetEntries = "entries", 0, false;
    SetForEach = "forEach", 1, false;
    SetHas = "has", 1, false;
    SetValues = "values", 0, false;
    SetDifference = "difference", 1, false;
    SetIntersection = "intersection", 1, false;
    SetIsDisjointFrom = "isDisjointFrom", 1, false;
    SetIsSubsetOf = "isSubsetOf", 1, false;
    SetIsSupersetOf = "isSupersetOf", 1, false;
    SetSymmetricDifference = "symmetricDifference", 1, false;
    SetUnion = "union", 1, false;
    MapGroupBy = "groupBy", 2, false;
    ArrayCtor = "Array", 1, true;
    ArraySpecies = "get [Symbol.species]", 0, false;
    StringAnchor = "anchor", 1, false;
    StringBig = "big", 0, false;
    StringBlink = "blink", 0, false;
    StringBold = "bold", 0, false;
    StringFixed = "fixed", 0, false;
    StringFontcolor = "fontcolor", 1, false;
    StringFontsize = "fontsize", 1, false;
    StringItalics = "italics", 0, false;
    StringLink = "link", 1, false;
    StringSmall = "small", 0, false;
    StringStrike = "strike", 0, false;
    StringSub = "sub", 0, false;
    StringSup = "sup", 0, false;
    StringAt = "at", 1, false;
    StringLocaleCompare = "localeCompare", 1, false;
    StringCharAt = "charAt", 1, false;
    StringCharCodeAt = "charCodeAt", 1, false;
    StringCodePointAt = "codePointAt", 1, false;
    StringConcat = "concat", 1, false;
    StringEndsWith = "endsWith", 1, false;
    StringIncludes = "includes", 1, false;
    StringIndexOf = "indexOf", 1, false;
    StringLastIndexOf = "lastIndexOf", 1, false;
    StringPadEnd = "padEnd", 1, false;
    StringPadStart = "padStart", 1, false;
    StringRepeat = "repeat", 1, false;
    StringReplace = "replace", 2, false;
    StringReplaceAll = "replaceAll", 2, false;
    StringSlice = "slice", 2, false;
    StringSplit = "split", 2, false;
    StringStartsWith = "startsWith", 1, false;
    StringSubstr = "substr", 2, false;
    StringSubstring = "substring", 2, false;
    StringNormalize = "normalize", 0, false;
    StringToLowerCase = "toLowerCase", 0, false;
    StringToUpperCase = "toUpperCase", 0, false;
    StringToLocaleLowerCase = "toLocaleLowerCase", 0, false;
    StringToLocaleUpperCase = "toLocaleUpperCase", 0, false;
    StringTrim = "trim", 0, false;
    StringTrimEnd = "trimEnd", 0, false;
    StringTrimStart = "trimStart", 0, false;
    StringIsWellFormed = "isWellFormed", 0, false;
    StringToWellFormed = "toWellFormed", 0, false;
    StringFromCharCode = "fromCharCode", 1, false;
    StringFromCodePoint = "fromCodePoint", 1, false;
    StringRaw = "raw", 1, false;
    NumberLocale = "toLocaleString", 0, false;
    NumberToFixed = "toFixed", 1, false;
    NumberToPrecision = "toPrecision", 1, false;
    NumberToExponential = "toExponential", 1, false;
    NumberIsFinite = "isFinite", 1, false;
    NumberIsInteger = "isInteger", 1, false;
    NumberIsNaN = "isNaN", 1, false;
    NumberIsSafeInteger = "isSafeInteger", 1, false;
    NumberParseFloat = "parseFloat", 1, false;
    NumberParseInt = "parseInt", 2, false;
    MathAbs = "abs", 1, false;
    MathAcos = "acos", 1, false;
    MathAcosh = "acosh", 1, false;
    MathAsin = "asin", 1, false;
    MathAsinh = "asinh", 1, false;
    MathAtan = "atan", 1, false;
    MathAtanh = "atanh", 1, false;
    MathAtan2 = "atan2", 2, false;
    MathCbrt = "cbrt", 1, false;
    MathCeil = "ceil", 1, false;
    MathClz32 = "clz32", 1, false;
    MathCos = "cos", 1, false;
    MathCosh = "cosh", 1, false;
    MathExp = "exp", 1, false;
    MathExpm1 = "expm1", 1, false;
    MathFloor = "floor", 1, false;
    MathF16round = "f16round", 1, false;
    MathFround = "fround", 1, false;
    MathHypot = "hypot", 2, false;
    MathImul = "imul", 2, false;
    MathLog = "log", 1, false;
    MathLog1p = "log1p", 1, false;
    MathLog10 = "log10", 1, false;
    MathLog2 = "log2", 1, false;
    MathMax = "max", 2, false;
    MathMin = "min", 2, false;
    MathPow = "pow", 2, false;
    MathRandom = "random", 0, false;
    MathRound = "round", 1, false;
    MathSign = "sign", 1, false;
    MathSin = "sin", 1, false;
    MathSinh = "sinh", 1, false;
    MathSqrt = "sqrt", 1, false;
    MathTan = "tan", 1, false;
    MathTanh = "tanh", 1, false;
    MathTrunc = "trunc", 1, false;
    EncodeURI = "encodeURI", 1, false;
    EncodeComponent = "encodeURIComponent", 1, false;
    DecodeURI = "decodeURI", 1, false;
    DecodeComponent = "decodeURIComponent", 1, false;
    Escape = "escape", 1, false;
    Unescape = "unescape", 1, false;
    GlobalIsNaN = "isNaN", 1, false;
    GlobalIsFinite = "isFinite", 1, false;
    ReflectApply = "apply", 3, false;
    ReflectConstruct = "construct", 2, false;
    ReflectDefineProperty = "defineProperty", 3, false;
    ReflectDeleteProperty = "deleteProperty", 2, false;
    ReflectGet = "get", 2, false;
    ReflectGetOwnPropertyDescriptor = "getOwnPropertyDescriptor", 2, false;
    ReflectGetPrototypeOf = "getPrototypeOf", 1, false;
    ReflectHas = "has", 2, false;
    ReflectIsExtensible = "isExtensible", 1, false;
    ReflectOwnKeys = "ownKeys", 1, false;
    ReflectPreventExtensions = "preventExtensions", 1, false;
    ReflectSet = "set", 3, false;
    ReflectSetPrototypeOf = "setPrototypeOf", 2, false;
    JsonParse = "parse", 2, false;
    JsonStringify = "stringify", 3, false;
    HostBinding = "", 0, false;
    Noop = "", 0, false;
    Print = "print", 0, false;
    ThrowTypeError = "", 0, false;
    // Object (§20.1).
    ObjectCtor = "Object", 1, true;
    ObjectAssign = "assign", 2, false;
    ObjectCreate = "create", 2, false;
    ObjectDefineProperty = "defineProperty", 3, false;
    ObjectDefineProperties = "defineProperties", 2, false;
    ObjectEntries = "entries", 1, false;
    ObjectFreeze = "freeze", 1, false;
    ObjectGetOwnPropertyDescriptor = "getOwnPropertyDescriptor", 2, false;
    ObjectGetOwnPropertyDescriptors = "getOwnPropertyDescriptors", 1, false;
    ObjectGetOwnPropertyNames = "getOwnPropertyNames", 1, false;
    ObjectGetOwnPropertySymbols = "getOwnPropertySymbols", 1, false;
    ObjectGetPrototypeOf = "getPrototypeOf", 1, false;
    ObjectHasOwn = "hasOwn", 2, false;
    ObjectIs = "is", 2, false;
    ObjectIsExtensible = "isExtensible", 1, false;
    ObjectIsFrozen = "isFrozen", 1, false;
    ObjectIsSealed = "isSealed", 1, false;
    ObjectKeys = "keys", 1, false;
    ObjectPreventExtensions = "preventExtensions", 1, false;
    ObjectSeal = "seal", 1, false;
    ObjectSetPrototypeOf = "setPrototypeOf", 2, false;
    ObjectValues = "values", 1, false;
    ObjectHasOwnProperty = "hasOwnProperty", 1, false;
    ObjectIsPrototypeOf = "isPrototypeOf", 1, false;
    ObjectPropertyIsEnumerable = "propertyIsEnumerable", 1, false;
    ObjectToLocaleString = "toLocaleString", 0, false;
    ObjectToString = "toString", 0, false;
    ObjectValueOf = "valueOf", 0, false;
    ObjectProtoGet = "get __proto__", 0, false;
    ObjectProtoSet = "set __proto__", 1, false;
    ObjectDefineGetter = "__defineGetter__", 2, false;
    ObjectDefineSetter = "__defineSetter__", 2, false;
    ObjectLookupGetter = "__lookupGetter__", 1, false;
    ObjectLookupSetter = "__lookupSetter__", 1, false;
    // Function (§20.2).
    Eval = "eval", 1, false;
    FunctionCtor = "Function", 1, true;
    AsyncFunctionCtor = "AsyncFunction", 1, true;
    AsyncGeneratorFunctionCtor = "AsyncGeneratorFunction", 1, true;
    AsyncGeneratorNext = "next", 1, false;
    AsyncGeneratorReturn = "return", 1, false;
    AsyncGeneratorThrow = "throw", 1, false;
    GeneratorFunctionCtor = "GeneratorFunction", 1, true;
    GeneratorNext = "next", 1, false;
    GeneratorReturn = "return", 1, false;
    GeneratorThrow = "throw", 1, false;
    FunctionApply = "apply", 2, false;
    FunctionBind = "bind", 1, false;
    FunctionCall = "call", 1, false;
    FunctionToString = "toString", 0, false;
    FunctionHasInstance = "[Symbol.hasInstance]", 1, false;
    // Boolean (§20.3).
    DateCtor = "Date", 7, true;
    DateNow = "now", 0, false;
    DateParse = "parse", 1, false;
    DateUTC = "UTC", 7, false;
    DateGetTime = "getTime", 0, false;
    DateValueOf = "valueOf", 0, false;
    DateGetYear = "getYear", 0, false;
    DateGetTimezoneOffset = "getTimezoneOffset", 0, false;
    DateSetYear = "setYear", 1, false;
    DateSetTime = "setTime", 1, false;
    DateToString = "toString", 0, false;
    DateToUTCString = "toUTCString", 0, false;
    DateToISOString = "toISOString", 0, false;
    DateToJSON = "toJSON", 1, false;
    DateToDateString = "toDateString", 0, false;
    DateToTimeString = "toTimeString", 0, false;
    DateToLocaleString = "toLocaleString", 0, false;
    DateToLocaleDateString = "toLocaleDateString", 0, false;
    DateToLocaleTimeString = "toLocaleTimeString", 0, false;
    DateToPrimitive = "[Symbol.toPrimitive]", 1, false;
    DateGetFullYear = "getFullYear", 0, false;
    DateSetFullYear = "setFullYear", 3, false;
    DateGetUTCFullYear = "getUTCFullYear", 0, false;
    DateSetUTCFullYear = "setUTCFullYear", 3, false;
    DateGetMonth = "getMonth", 0, false;
    DateSetMonth = "setMonth", 2, false;
    DateGetUTCMonth = "getUTCMonth", 0, false;
    DateSetUTCMonth = "setUTCMonth", 2, false;
    DateGetDate = "getDate", 0, false;
    DateSetDate = "setDate", 1, false;
    DateGetUTCDate = "getUTCDate", 0, false;
    DateSetUTCDate = "setUTCDate", 1, false;
    DateGetDay = "getDay", 0, false;
    DateGetUTCDay = "getUTCDay", 0, false;
    DateGetHours = "getHours", 0, false;
    DateSetHours = "setHours", 4, false;
    DateGetUTCHours = "getUTCHours", 0, false;
    DateSetUTCHours = "setUTCHours", 4, false;
    DateGetMinutes = "getMinutes", 0, false;
    DateSetMinutes = "setMinutes", 3, false;
    DateGetUTCMinutes = "getUTCMinutes", 0, false;
    DateSetUTCMinutes = "setUTCMinutes", 3, false;
    DateGetSeconds = "getSeconds", 0, false;
    DateSetSeconds = "setSeconds", 2, false;
    DateGetUTCSeconds = "getUTCSeconds", 0, false;
    DateSetUTCSeconds = "setUTCSeconds", 2, false;
    DateGetMilliseconds = "getMilliseconds", 0, false;
    DateSetMilliseconds = "setMilliseconds", 1, false;
    DateGetUTCMilliseconds = "getUTCMilliseconds", 0, false;
    DateSetUTCMilliseconds = "setUTCMilliseconds", 1, false;
    BooleanCtor = "Boolean", 1, true;
    BooleanToString = "toString", 0, false;
    BooleanValueOf = "valueOf", 0, false;
    // Number (§21.1) and String (§22.1): the constructors and the
    // wrappers' own conversions.
    BigIntCtor = "BigInt", 1, true;
    BigAsInt = "asIntN", 2, false;
    BigAsUint = "asUintN", 2, false;
    BigToString = "toString", 0, false;
    BigValueOf = "valueOf", 0, false;
    BigLocale = "toLocaleString", 0, false;
    NumberCtor = "Number", 1, true;
    NumberToString = "toString", 1, false;
    NumberValueOf = "valueOf", 0, false;
    StringCtor = "String", 1, true;
    StringToString = "toString", 0, false;
    StringValueOf = "valueOf", 0, false;
    // Symbol (§20.4).
    SymbolCtor = "Symbol", 0, true;
    SymbolFor = "for", 1, false;
    SymbolKeyFor = "keyFor", 1, false;
    SymbolToString = "toString", 0, false;
    SymbolValueOf = "valueOf", 0, false;
    SymbolDescription = "get description", 0, false;
    SymbolToPrimitive = "[Symbol.toPrimitive]", 1, false;
    // Error (§20.5).
    ErrorCtor = "Error", 1, true;
    EvalErrorCtor = "EvalError", 1, true;
    RangeErrorCtor = "RangeError", 1, true;
    ReferenceErrorCtor = "ReferenceError", 1, true;
    SyntaxErrorCtor = "SyntaxError", 1, true;
    TypeErrorCtor = "TypeError", 1, true;
    UriErrorCtor = "URIError", 1, true;
    ErrorToString = "toString", 0, false;
    // Array (§23.1), as far as the interpreter itself reaches.
    ArrayToString = "toString", 0, false;
}

/// What a built-in is called with: `this`, where its arguments begin in
/// the registers and how many there are, and `new.target`, `undefined`
/// for a call. Every value is in a register, so rooted.
#[derive(Clone, Copy)]
pub(crate) struct Args {
    pub(crate) callee: Value,
    pub(crate) this: Value,
    pub(crate) at: u32,
    pub(crate) argc: u32,
    pub(crate) new_target: Value,
}

pub(crate) fn native(id: u32) -> X<Native> {
    TABLE.get(id as usize).map(|&(n, ..)| n).ok_or_else(fault)
}

pub(crate) fn is_constructor(id: u32) -> bool {
    TABLE.get(id as usize).is_some_and(|&(.., c)| c)
}

impl Engine {
    /// Argument `i`, `undefined` past those given.
    pub(crate) fn arg(&self, a: &Args, i: u32) -> X<Value> {
        if i < a.argc {
            self.abs(a.at.checked_add(i).ok_or_else(fault)?)
        } else {
            Ok(Value::UNDEFINED)
        }
    }

    /// Runs built-in `id`.
    pub(crate) fn call_native(&mut self, host: &mut dyn Host, id: u32, a: Args) -> X<Value> {
        use Native as N;
        let n = native(id)?;
        match n {
            N::TypedArrayCtor
            | N::Int8ArrayCtor
            | N::Uint8ArrayCtor
            | N::Int16ArrayCtor
            | N::Uint16ArrayCtor
            | N::Int32ArrayCtor
            | N::Uint32ArrayCtor
            | N::Float16ArrayCtor
            | N::Float32ArrayCtor
            | N::BigInt64ArrayCtor
            | N::BigUint64ArrayCtor
            | N::Float64ArrayCtor
            | N::Uint8ClampedArrayCtor
            | N::TypedFrom
            | N::Uint8FromHex
            | N::Uint8FromBase64
            | N::Uint8SetFromHex
            | N::Uint8SetFromBase64
            | N::Uint8ToHex
            | N::Uint8ToBase64
            | N::TypedOf
            | N::TypedTag
            | N::TypedBuffer
            | N::TypedByteLength
            | N::TypedByteOffset
            | N::TypedLength
            | N::TypedAt
            | N::TypedCopyWithin
            | N::TypedEntries
            | N::TypedEvery
            | N::TypedFill
            | N::TypedFilter
            | N::TypedFind
            | N::TypedFindIndex
            | N::TypedFindLast
            | N::TypedFindLastIndex
            | N::TypedForEach
            | N::TypedIncludes
            | N::TypedIndexOf
            | N::TypedJoin
            | N::TypedKeys
            | N::TypedLastIndexOf
            | N::TypedMap
            | N::TypedReduce
            | N::TypedReduceRight
            | N::TypedReverse
            | N::TypedSet
            | N::TypedSlice
            | N::TypedSome
            | N::TypedSort
            | N::TypedSubarray
            | N::TypedToLocaleString
            | N::TypedToReversed
            | N::TypedToSorted
            | N::TypedValues
            | N::TypedWith => self.typed_builtin(host, n, &a),
            N::ArrayBufferCtor
            | N::DataViewCtor
            | N::BufferIsView
            | N::BufferResize
            | N::BufferSlice
            | N::BufferSliceImmutable
            | N::BufferTransfer
            | N::BufferTransferFixed
            | N::BufferTransferImmutable
            | N::BufferByteLength
            | N::BufferDetached
            | N::BufferImmutable
            | N::BufferMaxByteLength
            | N::BufferResizable
            | N::ViewBuffer
            | N::ViewByteLength
            | N::ViewByteOffset
            | N::ViewGetInt8
            | N::ViewSetInt8
            | N::ViewGetUint8
            | N::ViewSetUint8
            | N::ViewGetInt16
            | N::ViewSetInt16
            | N::ViewGetUint16
            | N::ViewSetUint16
            | N::ViewGetInt32
            | N::ViewSetInt32
            | N::ViewGetUint32
            | N::ViewSetUint32
            | N::ViewGetFloat16
            | N::ViewSetFloat16
            | N::ViewGetFloat32
            | N::ViewSetFloat32
            | N::ViewGetBigInt64
            | N::ViewSetBigInt64
            | N::ViewGetBigUint64
            | N::ViewSetBigUint64
            | N::ViewGetFloat64
            | N::ViewSetFloat64 => self.binary_builtin(host, n, &a),
            N::RegExpCtor
            | N::RegExpEscape
            | N::RegExpExec
            | N::RegExpTest
            | N::RegExpCompile
            | N::RegExpToString
            | N::RegExpNext
            | N::RegExpHasIndices
            | N::RegExpGlobal
            | N::RegExpIgnoreCase
            | N::RegExpMultiline
            | N::RegExpDotAll
            | N::RegExpUnicode
            | N::RegExpUnicodeSets
            | N::RegExpSticky
            | N::RegExpFlags
            | N::RegExpSource
            | N::RegExpMatch
            | N::RegExpMatchAll
            | N::RegExpSearch
            | N::RegExpReplace
            | N::RegExpSplit
            | N::StringMatch
            | N::StringMatchAll
            | N::StringSearch => self.regexp_builtin(host, n, &a),
            N::SetDifference
            | N::SetIntersection
            | N::SetIsDisjointFrom
            | N::SetIsSubsetOf
            | N::SetIsSupersetOf
            | N::SetSymmetricDifference
            | N::SetUnion => self.set_method(host, n, &a),
            N::ProxyCtor | N::ProxyRevocable | N::ProxyRevoke => self.proxy_builtin(host, n, &a),
            N::WeakRefCtor | N::Deref | N::RegistryCtor | N::Register | N::Unregister => self.weak_builtin(host, n, &a),
            N::WeakMapCtor
            | N::WeakMapDelete
            | N::WeakMapGet
            | N::WeakMapGetOrInsert
            | N::WeakMapGetOrInsertComputed
            | N::WeakMapHas
            | N::WeakMapSet
            | N::WeakSetCtor
            | N::WeakSetAdd
            | N::WeakSetDelete
            | N::WeakSetHas
            | N::MapCtor
            | N::MapNext
            | N::MapSize
            | N::MapClear
            | N::MapDelete
            | N::MapEntries
            | N::MapForEach
            | N::MapGet
            | N::MapGetOrInsert
            | N::MapGetOrInsertComputed
            | N::MapHas
            | N::MapKeys
            | N::MapSet
            | N::MapValues
            | N::SetCtor
            | N::SetNext
            | N::SetSize
            | N::SetAdd
            | N::SetClear
            | N::SetDelete
            | N::SetEntries
            | N::SetForEach
            | N::SetHas
            | N::SetValues
            | N::MapGroupBy => self.collection_builtin(host, n, &a),
            N::PromiseCtor
            | N::PromiseThen
            | N::PromiseCatch
            | N::PromiseFinally
            | N::PromiseResolve
            | N::PromiseReject
            | N::PromiseRace
            | N::PromiseAllKeyed
            | N::PromiseAllSettledKeyed
            | N::PromiseTry
            | N::PromiseAll
            | N::PromiseAllSettled
            | N::PromiseAny
            | N::PromiseWithResolvers
            | N::PromiseFulfill
            | N::PromiseFail
            | N::PromiseExecutor
            | N::PromiseThenFinally
            | N::PromiseCatchFinally
            | N::PromiseValueThunk
            | N::PromiseThrower
            | N::PromiseOnValue
            | N::PromiseOnReason => self.promise_builtin(host, n, &a),
            N::IteratorCtor
            | N::IteratorConcat
            | N::IteratorZip
            | N::IteratorZipKeyed
            | N::IteratorIncludes
            | N::IteratorChunks
            | N::IteratorWindows
            | N::IteratorJoin
            | N::IteratorFrom
            | N::IteratorGetConstructor
            | N::IteratorSetConstructor
            | N::IteratorGetTag
            | N::IteratorSetTag
            | N::IteratorHelperNext
            | N::IteratorHelperReturn
            | N::IteratorWrapperNext
            | N::IteratorWrapperReturn
            | N::IteratorDrop
            | N::IteratorEvery
            | N::IteratorFilter
            | N::IteratorFind
            | N::IteratorFlatMap
            | N::IteratorForEach
            | N::IteratorMap
            | N::IteratorReduce
            | N::IteratorSome
            | N::IteratorTake
            | N::IteratorToArray => self.iterator_helper_builtin(host, n, &a),
            N::IteratorIdentity | N::AsyncIteratorIdentity => Ok(a.this),
            N::AsyncFromSyncNext | N::AsyncFromSyncReturn | N::AsyncFromSyncThrow => {
                self.async_from_sync(host, n, &a)
            }
            N::ArrayKeys
            | N::ArrayValues
            | N::ArrayEntries
            | N::ArrayNext
            | N::StringIterator
            | N::StringNext
            | N::ObjectFromEntries
            | N::ObjectGroupBy => self.iterator_builtin(host, n, &a),
            N::ArrayAt
            | N::ArrayConcat
            | N::ArrayCopyWithin
            | N::ArrayEvery
            | N::ArrayFill
            | N::ArrayFilter
            | N::ArrayFind
            | N::ArrayFindIndex
            | N::ArrayFindLast
            | N::ArrayFindLastIndex
            | N::ArrayFlat
            | N::ArrayFlatMap
            | N::ArrayForEach
            | N::ArrayIncludes
            | N::ArrayIndexOf
            | N::ArrayJoin
            | N::ArrayLastIndexOf
            | N::ArrayMap
            | N::ArrayPop
            | N::ArrayPush
            | N::ArrayReduce
            | N::ArrayReduceRight
            | N::ArrayReverse
            | N::ArrayShift
            | N::ArraySlice
            | N::ArraySome
            | N::ArraySort
            | N::ArraySplice
            | N::ArrayToLocaleString
            | N::ArrayToReversed
            | N::ArrayToSorted
            | N::ArrayToSpliced
            | N::ArrayUnshift
            | N::ArrayWith
            | N::ArrayFrom
            | N::ArrayFromAsync
            | N::ArrayIsArray
            | N::ArrayOf
            | N::ArrayCtor
            | N::ArraySpecies => self.array_builtin(host, n, &a),
            N::StringAt
            | N::StringAnchor
            | N::StringBig
            | N::StringBlink
            | N::StringBold
            | N::StringFixed
            | N::StringFontcolor
            | N::StringFontsize
            | N::StringItalics
            | N::StringLink
            | N::StringSmall
            | N::StringStrike
            | N::StringSub
            | N::StringSup
            | N::StringLocaleCompare
            | N::StringCharAt
            | N::StringCharCodeAt
            | N::StringCodePointAt
            | N::StringConcat
            | N::StringEndsWith
            | N::StringIncludes
            | N::StringIndexOf
            | N::StringLastIndexOf
            | N::StringPadEnd
            | N::StringPadStart
            | N::StringRepeat
            | N::StringReplace
            | N::StringReplaceAll
            | N::StringSlice
            | N::StringSplit
            | N::StringStartsWith
            | N::StringSubstr
            | N::StringSubstring
            | N::StringNormalize
            | N::StringToLowerCase
            | N::StringToUpperCase
            | N::StringToLocaleLowerCase
            | N::StringToLocaleUpperCase
            | N::StringTrim
            | N::StringTrimEnd
            | N::StringTrimStart
            | N::StringIsWellFormed
            | N::StringToWellFormed
            | N::StringFromCharCode
            | N::StringFromCodePoint
            | N::StringRaw => self.string_builtin(host, n, &a),
            N::EncodeURI
            | N::EncodeComponent
            | N::DecodeURI
            | N::DecodeComponent
            | N::Escape
            | N::Unescape => self.uri(host, n, self.arg(&a, 0)?),
            N::NumberLocale
            | N::NumberToFixed
            | N::NumberToPrecision
            | N::NumberToExponential
            | N::NumberIsFinite
            | N::NumberIsInteger
            | N::NumberIsNaN
            | N::NumberIsSafeInteger
            | N::NumberParseFloat
            | N::NumberParseInt
            | N::MathAbs
            | N::MathAcos
            | N::MathAcosh
            | N::MathAsin
            | N::MathAsinh
            | N::MathAtan
            | N::MathAtanh
            | N::MathAtan2
            | N::MathCbrt
            | N::MathCeil
            | N::MathClz32
            | N::MathCos
            | N::MathCosh
            | N::MathExp
            | N::MathExpm1
            | N::MathFloor
            | N::MathF16round
            | N::MathFround
            | N::MathHypot
            | N::MathImul
            | N::MathLog
            | N::MathLog1p
            | N::MathLog10
            | N::MathLog2
            | N::MathMax
            | N::MathMin
            | N::MathPow
            | N::MathRandom
            | N::MathRound
            | N::MathSign
            | N::MathSin
            | N::MathSinh
            | N::MathSqrt
            | N::MathTan
            | N::MathTanh
            | N::MathTrunc
            | N::GlobalIsNaN
            | N::GlobalIsFinite => self.numeric_builtin(host, n, &a),
            // Apply and construct enter directly on the frame stack.
            N::ReflectApply | N::ReflectConstruct => Err(fault()),
            N::ReflectDefineProperty
            | N::ReflectDeleteProperty
            | N::ReflectGet
            | N::ReflectGetOwnPropertyDescriptor
            | N::ReflectGetPrototypeOf
            | N::ReflectHas
            | N::ReflectIsExtensible
            | N::ReflectOwnKeys
            | N::ReflectPreventExtensions
            | N::ReflectSet
            | N::ReflectSetPrototypeOf => self.reflect_builtin(host, n, &a),
            N::JsonParse
            | N::JsonStringify => self.json_builtin(host, n, &a),
            #[cfg(test)]
            N::TestGc => {
                self.heap.collect()?;
                Ok(Value::UNDEFINED)
            }
            #[cfg(test)]
            N::TestScript => self.test_script(host, self.arg(&a, 0)?),
            #[cfg(test)]
            N::TestDetach => self.test_detach(self.arg(&a, 0)?),
            N::Eval => self.perform_eval(host, self.arg(&a, 0)?, false),
            N::HostBinding => self.binding(host, &a),
            N::Noop => Ok(Value::UNDEFINED),

            N::Print => self.print(host, &a),
            N::ThrowTypeError => Err(self.type_error(
                "'caller', 'callee', and 'arguments' properties may not be accessed on strict mode functions or the arguments objects for calls to them",
            )),
            N::ObjectCtor
            | N::ObjectAssign
            | N::ObjectCreate
            | N::ObjectDefineProperty
            | N::ObjectDefineProperties
            | N::ObjectEntries
            | N::ObjectFreeze
            | N::ObjectGetOwnPropertyDescriptor
            | N::ObjectGetOwnPropertyDescriptors
            | N::ObjectGetOwnPropertyNames
            | N::ObjectGetOwnPropertySymbols
            | N::ObjectGetPrototypeOf
            | N::ObjectHasOwn
            | N::ObjectIs
            | N::ObjectIsExtensible
            | N::ObjectIsFrozen
            | N::ObjectIsSealed
            | N::ObjectKeys
            | N::ObjectPreventExtensions
            | N::ObjectSeal
            | N::ObjectSetPrototypeOf
            | N::ObjectValues
            | N::ObjectHasOwnProperty
            | N::ObjectIsPrototypeOf
            | N::ObjectPropertyIsEnumerable
            | N::ObjectToLocaleString
            | N::ObjectToString
            | N::ObjectValueOf
            | N::ObjectProtoGet
            | N::ObjectProtoSet
            | N::ObjectDefineGetter
            | N::ObjectDefineSetter
            | N::ObjectLookupGetter
            | N::ObjectLookupSetter => self.object_builtin(host, n, &a),
            // Entered directly on the interpreter's frame stack.
            N::GeneratorNext | N::GeneratorThrow | N::GeneratorReturn
            | N::AsyncGeneratorNext | N::AsyncGeneratorThrow | N::AsyncGeneratorReturn => Err(fault()),
            N::AsyncGeneratorFunctionCtor | N::AsyncFunctionCtor | N::GeneratorFunctionCtor | N::FunctionCtor
            | N::FunctionApply
            | N::FunctionBind
            | N::FunctionCall
            | N::FunctionToString
            | N::FunctionHasInstance => self.function_builtin(host, n, &a),
            N::DateCtor
            | N::DateNow
            | N::DateParse
            | N::DateUTC
            | N::DateGetTime
            | N::DateValueOf
            | N::DateGetYear
            | N::DateGetTimezoneOffset
            | N::DateSetYear
            | N::DateSetTime
            | N::DateToString
            | N::DateToUTCString
            | N::DateToISOString
            | N::DateToJSON
            | N::DateToDateString
            | N::DateToTimeString
            | N::DateToLocaleString
            | N::DateToLocaleDateString
            | N::DateToLocaleTimeString
            | N::DateToPrimitive
            | N::DateGetFullYear
            | N::DateSetFullYear
            | N::DateGetUTCFullYear
            | N::DateSetUTCFullYear
            | N::DateGetMonth
            | N::DateSetMonth
            | N::DateGetUTCMonth
            | N::DateSetUTCMonth
            | N::DateGetDate
            | N::DateSetDate
            | N::DateGetUTCDate
            | N::DateSetUTCDate
            | N::DateGetDay
            | N::DateGetUTCDay
            | N::DateGetHours
            | N::DateSetHours
            | N::DateGetUTCHours
            | N::DateSetUTCHours
            | N::DateGetMinutes
            | N::DateSetMinutes
            | N::DateGetUTCMinutes
            | N::DateSetUTCMinutes
            | N::DateGetSeconds
            | N::DateSetSeconds
            | N::DateGetUTCSeconds
            | N::DateSetUTCSeconds
            | N::DateGetMilliseconds
            | N::DateSetMilliseconds
            | N::DateGetUTCMilliseconds
            | N::DateSetUTCMilliseconds => self.date_builtin(host, n, &a),
            N::BigIntCtor
            | N::BigAsInt
            | N::BigAsUint
            | N::BigToString
            | N::BigValueOf
            | N::BigLocale => self.big_builtin(host, n, &a),
            N::BooleanCtor
            | N::BooleanToString
            | N::BooleanValueOf
            | N::SymbolCtor
            | N::SymbolFor
            | N::SymbolKeyFor
            | N::SymbolToString
            | N::SymbolValueOf
            | N::SymbolDescription
            | N::SymbolToPrimitive
            | N::NumberCtor
            | N::NumberToString
            | N::NumberValueOf
            | N::StringCtor
            | N::StringToString
            | N::StringValueOf => self.primitive_builtin(host, n, &a),
            N::ErrorCtor
            | N::AggregateErrorCtor
            | N::SuppressedErrorCtor
            | N::ErrorIsError
            | N::EvalErrorCtor
            | N::RangeErrorCtor
            | N::ReferenceErrorCtor
            | N::SyntaxErrorCtor
            | N::TypeErrorCtor
            | N::UriErrorCtor
            | N::ErrorToString => self.error_builtin(host, n, &a),
            N::ArrayToString => self.array_to_string(host, &a),
        }
    }

    /// A new function object for built-in `native`, its `length` and
    /// `name` defined as §10.3.4 CreateBuiltinFunction has them.
    pub(crate) fn new_native(&mut self, native: Native) -> X<ObjRef> {
        let proto = self.intr_obj(super::I::FunctionProto)?;
        let f = self
            .heap
            .alloc_class(Some(proto), Class::Native(native as u32))?;
        let mark = self.tpush(f.into())?;
        let r = self.name_native(f, native);
        self.trunc(mark);
        r?;
        Ok(f)
    }

    pub(crate) fn name_native(&mut self, f: ObjRef, native: Native) -> X<()> {
        let &(_, name, length, _) = TABLE.get(native as usize).ok_or_else(fault)?;
        let fixed = Attrs::new(Attrs::CONFIGURABLE);
        let key = PropertyKey::String(self.intr_atom(super::I::Length)?);
        self.heap
            .define_own(f, key, Value::int(i32::from(length)), fixed)?;
        let name = self.heap.intern_str(name)?;
        let key = PropertyKey::String(self.intr_atom(super::I::Name)?);
        self.heap.define_own(f, key, name.into(), fixed)?;
        Ok(())
    }

    /// `print(...args)`: each argument's string, separated by spaces, as
    /// one line to the host.
    fn print(&mut self, host: &mut dyn Host, a: &Args) -> X<Value> {
        let mark = self.heap.registers_len();
        let r = (|| -> X<()> {
            let mut line = self.intr_atom(super::I::Empty)?;
            let at = self.tpush(line.into())?;
            let space = self.heap.intern_str(" ")?;
            self.tpush(space.into())?;
            for i in 0..a.argc {
                let v = self.arg(a, i)?;
                let s = self.string_of(host, v)?;
                let piece = self.tpush(s.into())?;
                // One for the argument itself, so an empty string costs too.
                let units = u32::try_from(self.heap.string_len(s)?).unwrap_or(u32::MAX);
                self.charge(host, units.saturating_add(1))?;
                if i > 0 {
                    line = self.concat(line, space)?;
                    self.set_abs(at, line.into())?;
                }
                line = self.concat(line, s)?;
                self.set_abs(at, line.into())?;
                self.trunc(piece);
            }
            self.heap.flatten(line)?;
            host.print(self.heap.string(line)?);
            Ok(())
        })();
        self.trunc(mark);
        r?;
        Ok(Value::UNDEFINED)
    }
}
