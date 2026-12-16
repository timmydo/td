//! The realm (§9.3): its intrinsics, made once when the engine is, and
//! the global object's properties (§19). Each object made here is put in
//! the intrinsics table or on an object already reachable before the next
//! allocation, or rooted on the register stack until it is.

mod binary;
mod typed;

use super::natives::Native;
use super::{Engine, I, X};
use super::{ATOMS, WELL_KNOWN};
use crate::heap::object::Class;
use crate::heap::{Attrs, PropertyKey, StrView};
use crate::value::{ObjRef, Value};
use td_alloc::BudgetVec;

/// Writable and configurable, not enumerable: a built-in method's or a
/// constructor's place (§18).
const METHOD: u8 = Attrs::WRITABLE | Attrs::CONFIGURABLE;

/// Where a key comes from: an atom of the table, a string, or a
/// well-known symbol.
#[derive(Clone, Copy)]
enum K {
    Atom(I),
    Str(&'static str),
    Sym(I),
}

/// Each constructor: its built-in, its prototype in the table (made
/// before), and its global name.
const CONSTRUCTORS: &[(Native, I, &str)] = &[
    (Native::RegExpCtor, I::RegExpProto, "RegExp"),
    (Native::PromiseCtor, I::PromiseProto, "Promise"),
    (
        Native::AggregateErrorCtor,
        I::AggregateErrorProto,
        "AggregateError",
    ),
    (Native::MapCtor, I::MapProto, "Map"),
    (Native::SetCtor, I::SetProto, "Set"),
    (Native::WeakRefCtor, I::WeakRefProto, "WeakRef"),
    (
        Native::RegistryCtor,
        I::RegistryProto,
        "FinalizationRegistry",
    ),
    (Native::WeakMapCtor, I::WeakMapProto, "WeakMap"),
    (Native::WeakSetCtor, I::WeakSetProto, "WeakSet"),
    (Native::ArrayBufferCtor, I::ArrayBufferProto, "ArrayBuffer"),
    (Native::DataViewCtor, I::DataViewProto, "DataView"),
    (Native::ArrayCtor, I::ArrayProto, "Array"),
    (Native::ObjectCtor, I::ObjectProto, "Object"),
    (Native::FunctionCtor, I::FunctionProto, "Function"),
    (Native::DateCtor, I::DateProto, "Date"),
    (Native::BooleanCtor, I::BooleanProto, "Boolean"),
    (Native::BigIntCtor, I::BigIntProto, "BigInt"),
    (Native::NumberCtor, I::NumberProto, "Number"),
    (Native::StringCtor, I::StringProto, "String"),
    (Native::SymbolCtor, I::SymbolProto, "Symbol"),
    (Native::ErrorCtor, I::ErrorProto, "Error"),
    (
        Native::SuppressedErrorCtor,
        I::SuppressedErrorProto,
        "SuppressedError",
    ),
    (Native::EvalErrorCtor, I::EvalErrorProto, "EvalError"),
    (Native::RangeErrorCtor, I::RangeErrorProto, "RangeError"),
    (
        Native::ReferenceErrorCtor,
        I::ReferenceErrorProto,
        "ReferenceError",
    ),
    (Native::SyntaxErrorCtor, I::SyntaxErrorProto, "SyntaxError"),
    (Native::TypeErrorCtor, I::TypeErrorProto, "TypeError"),
    (Native::UriErrorCtor, I::UriErrorProto, "URIError"),
];

/// Methods on prototypes (by the table) or on constructors (by global
/// name): where, the key, and the built-in.
const PROTO_METHODS: &[(I, K, Native)] = &[
    (I::PromiseProto, K::Str("then"), Native::PromiseThen),
    (I::PromiseProto, K::Str("catch"), Native::PromiseCatch),
    (I::PromiseProto, K::Str("finally"), Native::PromiseFinally),
    (
        I::StringProto,
        K::Str("localeCompare"),
        Native::StringLocaleCompare,
    ),
    (
        I::NumberProto,
        K::Str("toLocaleString"),
        Native::NumberLocale,
    ),
    (I::NumberProto, K::Str("toFixed"), Native::NumberToFixed),
    (
        I::NumberProto,
        K::Str("toPrecision"),
        Native::NumberToPrecision,
    ),
    (
        I::NumberProto,
        K::Str("toExponential"),
        Native::NumberToExponential,
    ),
    (I::RegExpProto, K::Str("exec"), Native::RegExpExec),
    (I::RegExpProto, K::Str("test"), Native::RegExpTest),
    (I::RegExpProto, K::Str("compile"), Native::RegExpCompile),
    (I::RegExpProto, K::Str("toString"), Native::RegExpToString),
    (I::RegExpProto, K::Sym(I::SymMatch), Native::RegExpMatch),
    (
        I::RegExpProto,
        K::Sym(I::SymMatchAll),
        Native::RegExpMatchAll,
    ),
    (I::RegExpProto, K::Sym(I::SymSearch), Native::RegExpSearch),
    (I::RegExpProto, K::Sym(I::SymReplace), Native::RegExpReplace),
    (I::RegExpProto, K::Sym(I::SymSplit), Native::RegExpSplit),
    (I::StringProto, K::Str("match"), Native::StringMatch),
    (I::StringProto, K::Str("matchAll"), Native::StringMatchAll),
    (I::StringProto, K::Str("search"), Native::StringSearch),
    (I::StringProto, K::Str("anchor"), Native::StringAnchor),
    (I::StringProto, K::Str("big"), Native::StringBig),
    (I::StringProto, K::Str("blink"), Native::StringBlink),
    (I::StringProto, K::Str("bold"), Native::StringBold),
    (I::StringProto, K::Str("fixed"), Native::StringFixed),
    (I::StringProto, K::Str("fontcolor"), Native::StringFontcolor),
    (I::StringProto, K::Str("fontsize"), Native::StringFontsize),
    (I::StringProto, K::Str("italics"), Native::StringItalics),
    (I::StringProto, K::Str("link"), Native::StringLink),
    (I::StringProto, K::Str("small"), Native::StringSmall),
    (I::StringProto, K::Str("strike"), Native::StringStrike),
    (I::StringProto, K::Str("sub"), Native::StringSub),
    (I::StringProto, K::Str("sup"), Native::StringSup),
    (I::StringProto, K::Str("at"), Native::StringAt),
    (I::StringProto, K::Str("charAt"), Native::StringCharAt),
    (
        I::StringProto,
        K::Str("charCodeAt"),
        Native::StringCharCodeAt,
    ),
    (
        I::StringProto,
        K::Str("codePointAt"),
        Native::StringCodePointAt,
    ),
    (I::StringProto, K::Str("concat"), Native::StringConcat),
    (I::StringProto, K::Str("endsWith"), Native::StringEndsWith),
    (I::StringProto, K::Str("includes"), Native::StringIncludes),
    (I::StringProto, K::Str("indexOf"), Native::StringIndexOf),
    (
        I::StringProto,
        K::Str("lastIndexOf"),
        Native::StringLastIndexOf,
    ),
    (I::StringProto, K::Str("padEnd"), Native::StringPadEnd),
    (I::StringProto, K::Str("padStart"), Native::StringPadStart),
    (I::StringProto, K::Str("repeat"), Native::StringRepeat),
    (I::StringProto, K::Str("replace"), Native::StringReplace),
    (
        I::StringProto,
        K::Str("replaceAll"),
        Native::StringReplaceAll,
    ),
    (I::StringProto, K::Str("slice"), Native::StringSlice),
    (I::StringProto, K::Str("split"), Native::StringSplit),
    (
        I::StringProto,
        K::Str("startsWith"),
        Native::StringStartsWith,
    ),
    (I::StringProto, K::Str("substr"), Native::StringSubstr),
    (I::StringProto, K::Str("substring"), Native::StringSubstring),
    (I::StringProto, K::Str("normalize"), Native::StringNormalize),
    (
        I::StringProto,
        K::Str("toLowerCase"),
        Native::StringToLowerCase,
    ),
    (
        I::StringProto,
        K::Str("toUpperCase"),
        Native::StringToUpperCase,
    ),
    (
        I::StringProto,
        K::Str("toLocaleLowerCase"),
        Native::StringToLocaleLowerCase,
    ),
    (
        I::StringProto,
        K::Str("toLocaleUpperCase"),
        Native::StringToLocaleUpperCase,
    ),
    (I::StringProto, K::Str("trim"), Native::StringTrim),
    (I::StringProto, K::Str("trimEnd"), Native::StringTrimEnd),
    (I::StringProto, K::Str("trimStart"), Native::StringTrimStart),
    (
        I::StringProto,
        K::Str("isWellFormed"),
        Native::StringIsWellFormed,
    ),
    (
        I::StringProto,
        K::Str("toWellFormed"),
        Native::StringToWellFormed,
    ),
    (I::WeakRefProto, K::Str("deref"), Native::Deref),
    (I::RegistryProto, K::Str("register"), Native::Register),
    (I::RegistryProto, K::Str("unregister"), Native::Unregister),
    (I::WeakMapProto, K::Str("delete"), Native::WeakMapDelete),
    (I::WeakMapProto, K::Atom(I::Get), Native::WeakMapGet),
    (
        I::WeakMapProto,
        K::Str("getOrInsert"),
        Native::WeakMapGetOrInsert,
    ),
    (
        I::WeakMapProto,
        K::Str("getOrInsertComputed"),
        Native::WeakMapGetOrInsertComputed,
    ),
    (I::WeakMapProto, K::Atom(I::Has), Native::WeakMapHas),
    (I::WeakMapProto, K::Atom(I::Set), Native::WeakMapSet),
    (I::WeakSetProto, K::Atom(I::Add), Native::WeakSetAdd),
    (I::WeakSetProto, K::Str("delete"), Native::WeakSetDelete),
    (I::WeakSetProto, K::Atom(I::Has), Native::WeakSetHas),
    (I::MapProto, K::Str("clear"), Native::MapClear),
    (I::MapProto, K::Str("delete"), Native::MapDelete),
    (I::MapProto, K::Str("entries"), Native::MapEntries),
    (I::MapProto, K::Str("forEach"), Native::MapForEach),
    (I::MapProto, K::Atom(I::Get), Native::MapGet),
    (I::MapProto, K::Str("getOrInsert"), Native::MapGetOrInsert),
    (
        I::MapProto,
        K::Str("getOrInsertComputed"),
        Native::MapGetOrInsertComputed,
    ),
    (I::MapProto, K::Atom(I::Has), Native::MapHas),
    (I::MapProto, K::Atom(I::Keys), Native::MapKeys),
    (I::MapProto, K::Atom(I::Set), Native::MapSet),
    (I::MapProto, K::Str("values"), Native::MapValues),
    (I::SetProto, K::Atom(I::Add), Native::SetAdd),
    (I::SetProto, K::Str("clear"), Native::SetClear),
    (I::SetProto, K::Str("delete"), Native::SetDelete),
    (I::SetProto, K::Str("difference"), Native::SetDifference),
    (I::SetProto, K::Str("entries"), Native::SetEntries),
    (I::SetProto, K::Str("forEach"), Native::SetForEach),
    (I::SetProto, K::Atom(I::Has), Native::SetHas),
    (I::SetProto, K::Str("intersection"), Native::SetIntersection),
    (
        I::SetProto,
        K::Str("isDisjointFrom"),
        Native::SetIsDisjointFrom,
    ),
    (I::SetProto, K::Str("isSubsetOf"), Native::SetIsSubsetOf),
    (I::SetProto, K::Str("isSupersetOf"), Native::SetIsSupersetOf),
    (
        I::SetProto,
        K::Str("symmetricDifference"),
        Native::SetSymmetricDifference,
    ),
    (I::SetProto, K::Str("union"), Native::SetUnion),
    (I::SetProto, K::Str("values"), Native::SetValues),
    (I::ArrayProto, K::Str("at"), Native::ArrayAt),
    (I::ArrayProto, K::Str("concat"), Native::ArrayConcat),
    (I::ArrayProto, K::Str("copyWithin"), Native::ArrayCopyWithin),
    (I::ArrayProto, K::Str("entries"), Native::ArrayEntries),
    (I::ArrayProto, K::Str("every"), Native::ArrayEvery),
    (I::ArrayProto, K::Str("fill"), Native::ArrayFill),
    (I::ArrayProto, K::Str("filter"), Native::ArrayFilter),
    (I::ArrayProto, K::Str("find"), Native::ArrayFind),
    (I::ArrayProto, K::Str("findIndex"), Native::ArrayFindIndex),
    (I::ArrayProto, K::Str("findLast"), Native::ArrayFindLast),
    (
        I::ArrayProto,
        K::Str("findLastIndex"),
        Native::ArrayFindLastIndex,
    ),
    (I::ArrayProto, K::Str("flat"), Native::ArrayFlat),
    (I::ArrayProto, K::Str("flatMap"), Native::ArrayFlatMap),
    (I::ArrayProto, K::Str("forEach"), Native::ArrayForEach),
    (I::ArrayProto, K::Str("includes"), Native::ArrayIncludes),
    (I::ArrayProto, K::Str("indexOf"), Native::ArrayIndexOf),
    (I::ArrayProto, K::Str("join"), Native::ArrayJoin),
    (
        I::ArrayProto,
        K::Str("lastIndexOf"),
        Native::ArrayLastIndexOf,
    ),
    (I::ArrayProto, K::Atom(I::Keys), Native::ArrayKeys),
    (I::ArrayProto, K::Str("map"), Native::ArrayMap),
    (I::ArrayProto, K::Str("pop"), Native::ArrayPop),
    (I::ArrayProto, K::Str("push"), Native::ArrayPush),
    (I::ArrayProto, K::Str("reduce"), Native::ArrayReduce),
    (
        I::ArrayProto,
        K::Str("reduceRight"),
        Native::ArrayReduceRight,
    ),
    (I::ArrayProto, K::Str("reverse"), Native::ArrayReverse),
    (I::ArrayProto, K::Str("shift"), Native::ArrayShift),
    (I::ArrayProto, K::Str("slice"), Native::ArraySlice),
    (I::ArrayProto, K::Str("some"), Native::ArraySome),
    (I::ArrayProto, K::Str("sort"), Native::ArraySort),
    (I::ArrayProto, K::Str("splice"), Native::ArraySplice),
    (
        I::ArrayProto,
        K::Str("toLocaleString"),
        Native::ArrayToLocaleString,
    ),
    (I::ArrayProto, K::Str("toReversed"), Native::ArrayToReversed),
    (I::ArrayProto, K::Str("toSorted"), Native::ArrayToSorted),
    (I::ArrayProto, K::Str("toSpliced"), Native::ArrayToSpliced),
    (I::ArrayProto, K::Str("unshift"), Native::ArrayUnshift),
    (I::ArrayProto, K::Str("values"), Native::ArrayValues),
    (I::ArrayProto, K::Str("with"), Native::ArrayWith),
    (
        I::ObjectProto,
        K::Str("hasOwnProperty"),
        Native::ObjectHasOwnProperty,
    ),
    (
        I::ObjectProto,
        K::Str("isPrototypeOf"),
        Native::ObjectIsPrototypeOf,
    ),
    (
        I::ObjectProto,
        K::Str("propertyIsEnumerable"),
        Native::ObjectPropertyIsEnumerable,
    ),
    (
        I::ObjectProto,
        K::Str("toLocaleString"),
        Native::ObjectToLocaleString,
    ),
    (I::ObjectProto, K::Str("toString"), Native::ObjectToString),
    (I::ObjectProto, K::Str("valueOf"), Native::ObjectValueOf),
    (
        I::ObjectProto,
        K::Str("__defineGetter__"),
        Native::ObjectDefineGetter,
    ),
    (
        I::ObjectProto,
        K::Str("__defineSetter__"),
        Native::ObjectDefineSetter,
    ),
    (
        I::ObjectProto,
        K::Str("__lookupGetter__"),
        Native::ObjectLookupGetter,
    ),
    (
        I::ObjectProto,
        K::Str("__lookupSetter__"),
        Native::ObjectLookupSetter,
    ),
    (I::FunctionProto, K::Str("apply"), Native::FunctionApply),
    (I::FunctionProto, K::Str("bind"), Native::FunctionBind),
    (I::FunctionProto, K::Str("call"), Native::FunctionCall),
    (
        I::FunctionProto,
        K::Str("toString"),
        Native::FunctionToString,
    ),
    (I::DateProto, K::Str("getTime"), Native::DateGetTime),
    (I::DateProto, K::Str("valueOf"), Native::DateValueOf),
    (I::DateProto, K::Str("getYear"), Native::DateGetYear),
    (
        I::DateProto,
        K::Str("getTimezoneOffset"),
        Native::DateGetTimezoneOffset,
    ),
    (I::DateProto, K::Str("setYear"), Native::DateSetYear),
    (I::DateProto, K::Str("setTime"), Native::DateSetTime),
    (I::DateProto, K::Str("toString"), Native::DateToString),
    (I::DateProto, K::Str("toUTCString"), Native::DateToUTCString),
    (I::DateProto, K::Str("toISOString"), Native::DateToISOString),
    (I::DateProto, K::Str("toJSON"), Native::DateToJSON),
    (
        I::DateProto,
        K::Str("toDateString"),
        Native::DateToDateString,
    ),
    (
        I::DateProto,
        K::Str("toTimeString"),
        Native::DateToTimeString,
    ),
    (
        I::DateProto,
        K::Str("toLocaleString"),
        Native::DateToLocaleString,
    ),
    (
        I::DateProto,
        K::Str("toLocaleDateString"),
        Native::DateToLocaleDateString,
    ),
    (
        I::DateProto,
        K::Str("toLocaleTimeString"),
        Native::DateToLocaleTimeString,
    ),
    (I::DateProto, K::Str("getFullYear"), Native::DateGetFullYear),
    (I::DateProto, K::Str("setFullYear"), Native::DateSetFullYear),
    (
        I::DateProto,
        K::Str("getUTCFullYear"),
        Native::DateGetUTCFullYear,
    ),
    (
        I::DateProto,
        K::Str("setUTCFullYear"),
        Native::DateSetUTCFullYear,
    ),
    (I::DateProto, K::Str("getMonth"), Native::DateGetMonth),
    (I::DateProto, K::Str("setMonth"), Native::DateSetMonth),
    (I::DateProto, K::Str("getUTCMonth"), Native::DateGetUTCMonth),
    (I::DateProto, K::Str("setUTCMonth"), Native::DateSetUTCMonth),
    (I::DateProto, K::Str("getDate"), Native::DateGetDate),
    (I::DateProto, K::Str("setDate"), Native::DateSetDate),
    (I::DateProto, K::Str("getUTCDate"), Native::DateGetUTCDate),
    (I::DateProto, K::Str("setUTCDate"), Native::DateSetUTCDate),
    (I::DateProto, K::Str("getDay"), Native::DateGetDay),
    (I::DateProto, K::Str("getUTCDay"), Native::DateGetUTCDay),
    (I::DateProto, K::Str("getHours"), Native::DateGetHours),
    (I::DateProto, K::Str("setHours"), Native::DateSetHours),
    (I::DateProto, K::Str("getUTCHours"), Native::DateGetUTCHours),
    (I::DateProto, K::Str("setUTCHours"), Native::DateSetUTCHours),
    (I::DateProto, K::Str("getMinutes"), Native::DateGetMinutes),
    (I::DateProto, K::Str("setMinutes"), Native::DateSetMinutes),
    (
        I::DateProto,
        K::Str("getUTCMinutes"),
        Native::DateGetUTCMinutes,
    ),
    (
        I::DateProto,
        K::Str("setUTCMinutes"),
        Native::DateSetUTCMinutes,
    ),
    (I::DateProto, K::Str("getSeconds"), Native::DateGetSeconds),
    (I::DateProto, K::Str("setSeconds"), Native::DateSetSeconds),
    (
        I::DateProto,
        K::Str("getUTCSeconds"),
        Native::DateGetUTCSeconds,
    ),
    (
        I::DateProto,
        K::Str("setUTCSeconds"),
        Native::DateSetUTCSeconds,
    ),
    (
        I::DateProto,
        K::Str("getMilliseconds"),
        Native::DateGetMilliseconds,
    ),
    (
        I::DateProto,
        K::Str("setMilliseconds"),
        Native::DateSetMilliseconds,
    ),
    (
        I::DateProto,
        K::Str("getUTCMilliseconds"),
        Native::DateGetUTCMilliseconds,
    ),
    (
        I::DateProto,
        K::Str("setUTCMilliseconds"),
        Native::DateSetUTCMilliseconds,
    ),
    (I::BooleanProto, K::Str("toString"), Native::BooleanToString),
    (I::BooleanProto, K::Str("valueOf"), Native::BooleanValueOf),
    (I::NumberProto, K::Str("toString"), Native::NumberToString),
    (I::BigIntProto, K::Str("toString"), Native::BigToString),
    (I::BigIntProto, K::Str("valueOf"), Native::BigValueOf),
    (I::BigIntProto, K::Str("toLocaleString"), Native::BigLocale),
    (I::NumberProto, K::Str("valueOf"), Native::NumberValueOf),
    (I::StringProto, K::Str("toString"), Native::StringToString),
    (I::StringProto, K::Str("valueOf"), Native::StringValueOf),
    (I::SymbolProto, K::Str("toString"), Native::SymbolToString),
    (I::SymbolProto, K::Str("valueOf"), Native::SymbolValueOf),
    (I::ErrorProto, K::Str("toString"), Native::ErrorToString),
    (I::ArrayProto, K::Str("toString"), Native::ArrayToString),
];

const STATIC_METHODS: &[(&str, &str, Native)] = &[
    ("Date", "now", Native::DateNow),
    ("Date", "parse", Native::DateParse),
    ("Date", "UTC", Native::DateUTC),
    ("Promise", "resolve", Native::PromiseResolve),
    ("Promise", "reject", Native::PromiseReject),
    ("Promise", "race", Native::PromiseRace),
    ("Promise", "allKeyed", Native::PromiseAllKeyed),
    ("Promise", "allSettledKeyed", Native::PromiseAllSettledKeyed),
    ("Promise", "try", Native::PromiseTry),
    ("Promise", "all", Native::PromiseAll),
    ("Promise", "allSettled", Native::PromiseAllSettled),
    ("Promise", "any", Native::PromiseAny),
    ("Promise", "withResolvers", Native::PromiseWithResolvers),
    ("BigInt", "asIntN", Native::BigAsInt),
    ("BigInt", "asUintN", Native::BigAsUint),
    ("Number", "isFinite", Native::NumberIsFinite),
    ("Number", "isInteger", Native::NumberIsInteger),
    ("Number", "isNaN", Native::NumberIsNaN),
    ("Number", "isSafeInteger", Native::NumberIsSafeInteger),
    ("Number", "parseFloat", Native::NumberParseFloat),
    ("Number", "parseInt", Native::NumberParseInt),
    ("String", "fromCharCode", Native::StringFromCharCode),
    ("String", "fromCodePoint", Native::StringFromCodePoint),
    ("String", "raw", Native::StringRaw),
    ("Array", "from", Native::ArrayFrom),
    ("Array", "fromAsync", Native::ArrayFromAsync),
    ("Error", "isError", Native::ErrorIsError),
    ("Array", "isArray", Native::ArrayIsArray),
    ("Array", "of", Native::ArrayOf),
    ("Object", "assign", Native::ObjectAssign),
    ("Object", "create", Native::ObjectCreate),
    ("Object", "defineProperty", Native::ObjectDefineProperty),
    ("Object", "defineProperties", Native::ObjectDefineProperties),
    ("Object", "entries", Native::ObjectEntries),
    ("Object", "freeze", Native::ObjectFreeze),
    ("Object", "fromEntries", Native::ObjectFromEntries),
    ("Object", "groupBy", Native::ObjectGroupBy),
    (
        "Object",
        "getOwnPropertyDescriptor",
        Native::ObjectGetOwnPropertyDescriptor,
    ),
    (
        "Object",
        "getOwnPropertyDescriptors",
        Native::ObjectGetOwnPropertyDescriptors,
    ),
    (
        "Object",
        "getOwnPropertyNames",
        Native::ObjectGetOwnPropertyNames,
    ),
    (
        "Object",
        "getOwnPropertySymbols",
        Native::ObjectGetOwnPropertySymbols,
    ),
    ("Object", "getPrototypeOf", Native::ObjectGetPrototypeOf),
    ("Object", "hasOwn", Native::ObjectHasOwn),
    ("Object", "is", Native::ObjectIs),
    ("Object", "isExtensible", Native::ObjectIsExtensible),
    ("Object", "isFrozen", Native::ObjectIsFrozen),
    ("Object", "isSealed", Native::ObjectIsSealed),
    ("Object", "keys", Native::ObjectKeys),
    (
        "Object",
        "preventExtensions",
        Native::ObjectPreventExtensions,
    ),
    ("Object", "seal", Native::ObjectSeal),
    ("Object", "setPrototypeOf", Native::ObjectSetPrototypeOf),
    ("Object", "values", Native::ObjectValues),
    ("Map", "groupBy", Native::MapGroupBy),
    ("Symbol", "for", Native::SymbolFor),
    ("Symbol", "keyFor", Native::SymbolKeyFor),
];

impl Engine {
    pub(super) fn make_realm(&mut self) -> X<()> {
        for &(i, name) in ATOMS {
            let a = self.heap.intern_str(name)?;
            self.set_intr(i, a.into())?;
        }
        let object_proto = self.heap.alloc_object(None)?;
        self.set_intr(I::ObjectProto, object_proto.into())?;
        let function_proto = self
            .heap
            .alloc_class(Some(object_proto), Class::Native(Native::Noop as u32))?;
        self.set_intr(I::FunctionProto, function_proto.into())?;
        self.name_native(function_proto, Native::Noop)?;
        for &(i, name) in WELL_KNOWN {
            let mut text = [0u8; 32];
            let n = describe_symbol(name, &mut text);
            let description = self
                .heap
                .alloc_string(StrView::Latin1(text.get(..n).unwrap_or(&[])))?;
            let s = self.heap.alloc_symbol(Some(description))?;
            self.set_intr(i, s.into())?;
        }
        let elements = self.heap.retry(|h| Ok(BudgetVec::new(&h.budget)?))?;
        let array_proto = self.heap.alloc_class(
            Some(object_proto),
            Class::Array {
                elements,
                length: 0,
            },
        )?;
        self.set_intr(I::ArrayProto, array_proto.into())?;
        let error_proto = self.heap.alloc_object(Some(object_proto))?;
        self.set_intr(I::ErrorProto, error_proto.into())?;
        let empty = self.intr(I::Empty)?;
        for (slot, class) in [
            (I::ArrayBufferProto, Class::Ordinary),
            (I::DataViewProto, Class::Ordinary),
            (I::DateProto, Class::Ordinary),
            (I::BooleanProto, Class::Primitive(Value::FALSE)),
            (I::NumberProto, Class::Primitive(Value::int(0))),
            (I::RegExpProto, Class::Ordinary),
            (I::StringProto, Class::Primitive(empty)),
            (I::MapProto, Class::Ordinary),
            (I::SetProto, Class::Ordinary),
            (I::WeakRefProto, Class::Ordinary),
            (I::RegistryProto, Class::Ordinary),
            (I::WeakMapProto, Class::Ordinary),
            (I::WeakSetProto, Class::Ordinary),
            (I::BigIntProto, Class::Ordinary),
            (I::SymbolProto, Class::Ordinary),
            (I::PromiseProto, Class::Ordinary),
        ] {
            let p = self.heap.alloc_class(Some(object_proto), class)?;
            self.set_intr(slot, p.into())?;
        }
        let global = self.heap.alloc_object(Some(object_proto))?;
        self.set_intr(I::Global, global.into())?;
        let global_lex = self.heap.alloc_object(None)?;
        self.set_intr(I::GlobalLex, global_lex.into())?;
        for slot in [I::GlobalVarNames, I::SymbolRegistry, I::SymbolKeys] {
            let o = self.heap.alloc_object(None)?;
            self.set_intr(slot, o.into())?;
        }
        let thrower = self.new_native(Native::ThrowTypeError)?;
        self.set_intr(I::ThrowTypeError, thrower.into())?;
        for name in [I::Length, I::Name] {
            let key = PropertyKey::String(self.intr_atom(name)?);
            let v = self
                .heap
                .get_own(thrower, key)?
                .map_or(Value::UNDEFINED, |p| p.0);
            self.heap.define_own(thrower, key, v, Attrs::new(0))?;
        }
        self.heap.prevent_extensions(thrower)?;
        self.make_errors()?;
        self.make_globals()?;
        Ok(())
    }

    /// The error prototypes (§20.5.3, §20.5.6.3): their `name` and
    /// `message`.
    fn make_errors(&mut self) -> X<()> {
        let error_proto = self.intr_obj(I::ErrorProto)?;
        for (slot, name) in [
            (I::ErrorProto, "Error"),
            (I::AggregateErrorProto, "AggregateError"),
            (I::SuppressedErrorProto, "SuppressedError"),
            (I::EvalErrorProto, "EvalError"),
            (I::RangeErrorProto, "RangeError"),
            (I::ReferenceErrorProto, "ReferenceError"),
            (I::SyntaxErrorProto, "SyntaxError"),
            (I::TypeErrorProto, "TypeError"),
            (I::UriErrorProto, "URIError"),
        ] {
            let proto = if slot == I::ErrorProto {
                error_proto
            } else {
                let p = self.heap.alloc_class(Some(error_proto), Class::Ordinary)?;
                self.set_intr(slot, p.into())?;
                p
            };
            let name_value = self.heap.intern_str(name)?;
            let name_key = PropertyKey::String(self.intr_atom(I::Name)?);
            self.heap
                .define_own(proto, name_key, name_value.into(), Attrs::new(METHOD))?;
            let message_key = PropertyKey::String(self.intr_atom(I::Message)?);
            let empty = self.intr(I::Empty)?;
            self.heap
                .define_own(proto, message_key, empty, Attrs::new(METHOD))?;
        }
        Ok(())
    }

    fn make_globals(&mut self) -> X<()> {
        let global = self.intr_obj(I::Global)?;
        let fixed = Attrs::new(0);
        for (name, value) in [
            (I::Undefined, Value::UNDEFINED),
            (I::NaN, Value::NAN),
            (I::Infinity, Value::number(f64::INFINITY)),
        ] {
            let key = PropertyKey::String(self.intr_atom(name)?);
            self.heap.define_own(global, key, value, fixed)?;
        }
        let key = PropertyKey::String(self.intr_atom(I::GlobalThis)?);
        self.heap
            .define_own(global, key, global.into(), Attrs::new(METHOD))?;
        for &(native, proto, name) in CONSTRUCTORS {
            let key = self.key(K::Str(name))?;
            let f = self.put_native(global, key, native, METHOD)?;
            if native == Native::ArrayBufferCtor {
                self.set_intr(I::ArrayBufferCtor, f.into())?;
            }
            if native == Native::RegExpCtor {
                self.set_intr(I::RegExpCtor, f.into())?;
            }
            if native == Native::PromiseCtor {
                self.set_intr(I::PromiseCtor, f.into())?;
            }
            let proto = self.intr_obj(proto)?;
            let key = PropertyKey::String(self.intr_atom(I::Prototype)?);
            self.heap.define_own(f, key, proto.into(), fixed)?;
            let key = PropertyKey::String(self.intr_atom(I::Constructor)?);
            self.heap
                .define_own(proto, key, f.into(), Attrs::new(METHOD))?;
        }
        // NativeError constructors' [[Prototype]] is %Error% (§20.5.6.2).
        let error_key = self.key(K::Str("Error"))?;
        let error_ctor = self
            .heap
            .get_own(global, error_key)?
            .and_then(|p| p.0.object());
        for &(native, _, name) in CONSTRUCTORS {
            let is_native_error = matches!(
                native,
                Native::AggregateErrorCtor
                    | Native::SuppressedErrorCtor
                    | Native::EvalErrorCtor
                    | Native::RangeErrorCtor
                    | Native::ReferenceErrorCtor
                    | Native::SyntaxErrorCtor
                    | Native::TypeErrorCtor
                    | Native::UriErrorCtor
            );
            if !is_native_error {
                continue;
            }
            let key = self.key(K::Str(name))?;
            if let Some(f) = self.heap.get_own(global, key)?.and_then(|p| p.0.object()) {
                self.heap.set_proto(f, error_ctor)?;
            }
        }
        for &(target, key, native) in PROTO_METHODS {
            let target = self.intr_obj(target)?;
            let key = self.key(key)?;
            let method = self.put_native(target, key, native, METHOD)?;
            if native == Native::FunctionApply {
                self.set_intr(I::ApplyIntrinsic, method.into())?;
            }
        }
        let re = self.intr_obj(I::RegExpProto)?;
        for (name, getter) in [
            ("hasIndices", Native::RegExpHasIndices),
            ("global", Native::RegExpGlobal),
            ("ignoreCase", Native::RegExpIgnoreCase),
            ("multiline", Native::RegExpMultiline),
            ("dotAll", Native::RegExpDotAll),
            ("unicode", Native::RegExpUnicode),
            ("unicodeSets", Native::RegExpUnicodeSets),
            ("sticky", Native::RegExpSticky),
            ("flags", Native::RegExpFlags),
            ("source", Native::RegExpSource),
        ] {
            let key = self.key(K::Str(name))?;
            self.put_accessor(re, key, Some(getter), None)?;
        }
        let ctor = self.intr_obj(I::RegExpCtor)?;
        let species = self.key(K::Sym(I::SymSpecies))?;
        self.put_accessor(ctor, species, Some(Native::ArraySpecies), None)?;
        let escape = self.key(K::Str("escape"))?;
        self.put_native(ctor, escape, Native::RegExpEscape, METHOD)?;
        let strings = self.intr_obj(I::StringProto)?;
        let date = self.intr_obj(I::DateProto)?;
        let key = self.key(K::Sym(I::SymToPrimitive))?;
        self.put_native(date, key, Native::DateToPrimitive, Attrs::CONFIGURABLE)?;
        for (target, alias, original) in [
            (strings, "trimLeft", "trimStart"),
            (strings, "trimRight", "trimEnd"),
            (date, "toGMTString", "toUTCString"),
        ] {
            let key = self.key(K::Str(original))?;
            let method = self.heap.get_own(target, key)?.ok_or_else(super::fault)?.0;
            let key = self.key(K::Str(alias))?;
            self.heap
                .define_own(target, key, method, Attrs::new(METHOD))?;
        }
        for &(owner, name, native) in STATIC_METHODS {
            let owner_key = self.key(K::Str(owner))?;
            let target = self
                .heap
                .get_own(global, owner_key)?
                .and_then(|p| p.0.object())
                .ok_or_else(super::fault)?;
            let key = self.key(K::Str(name))?;
            self.put_native(target, key, native, METHOD)?;
        }
        self.make_binary()?;
        self.make_typed(global)?;
        self.numeric_globals(global)?;
        let reflect = self.namespace(global, "Reflect")?;
        for (name, native) in [
            ("apply", Native::ReflectApply),
            ("construct", Native::ReflectConstruct),
            ("defineProperty", Native::ReflectDefineProperty),
            ("deleteProperty", Native::ReflectDeleteProperty),
            ("get", Native::ReflectGet),
            (
                "getOwnPropertyDescriptor",
                Native::ReflectGetOwnPropertyDescriptor,
            ),
            ("getPrototypeOf", Native::ReflectGetPrototypeOf),
            ("has", Native::ReflectHas),
            ("isExtensible", Native::ReflectIsExtensible),
            ("ownKeys", Native::ReflectOwnKeys),
            ("preventExtensions", Native::ReflectPreventExtensions),
            ("set", Native::ReflectSet),
            ("setPrototypeOf", Native::ReflectSetPrototypeOf),
        ] {
            let key = self.key(K::Str(name))?;
            self.put_native(reflect, key, native, METHOD)?;
        }
        let key = PropertyKey::String(self.heap.intern_str("Proxy")?);
        let proxy = self.put_native(global, key, Native::ProxyCtor, METHOD)?;
        let key = PropertyKey::String(self.heap.intern_str("revocable")?);
        self.put_native(proxy, key, Native::ProxyRevocable, METHOD)?;
        let json = self.namespace(global, "JSON")?;
        for (name, native) in [
            ("parse", Native::JsonParse),
            ("stringify", Native::JsonStringify),
        ] {
            let key = self.key(K::Str(name))?;
            self.put_native(json, key, native, METHOD)?;
        }
        if self.options.print {
            let key = self.key(K::Str("print"))?;
            self.put_native(global, key, Native::Print, METHOD)?;
        }
        self.make_collection_prototypes()?;
        self.make_symbol_statics()?;
        self.make_iterators()?;
        self.make_generators(false)?;
        self.make_generators(true)?;
        self.make_function_proto(
            I::AsyncFunctionProto,
            Native::AsyncFunctionCtor,
            "AsyncFunction",
        )?;
        let ap = self.intr_obj(I::ArrayProto)?;
        let ctor = self
            .heap
            .get_own(ap, PropertyKey::String(self.intr_atom(I::Constructor)?))?
            .and_then(|p| p.0.object())
            .ok_or_else(super::fault)?;
        let species = self.key(K::Sym(I::SymSpecies))?;
        self.put_accessor(ctor, species, Some(Native::ArraySpecies), None)?;
        self.put_accessor(
            self.intr_obj(I::PromiseCtor)?,
            species,
            Some(Native::ArraySpecies),
            None,
        )?;
        let promise = self.intr_obj(I::PromiseProto)?;
        let key = self.key(K::Sym(I::SymToStringTag))?;
        let tag = self.heap.intern_str("Promise")?;
        self.heap
            .define_own(promise, key, tag.into(), Attrs::new(Attrs::CONFIGURABLE))?;
        let exclusions = self.heap.alloc_object(None)?;
        let key = self.key(K::Sym(I::SymUnscopables))?;
        self.heap
            .define_own(ap, key, exclusions.into(), Attrs::new(Attrs::CONFIGURABLE))?;
        for name in [
            "at",
            "copyWithin",
            "entries",
            "fill",
            "find",
            "findIndex",
            "findLast",
            "findLastIndex",
            "flat",
            "flatMap",
            "includes",
            "keys",
            "toReversed",
            "toSorted",
            "toSpliced",
            "values",
        ] {
            let key = self.key(K::Str(name))?;
            self.heap
                .define_own(exclusions, key, Value::TRUE, Attrs::DEFAULT)?;
        }
        let object_proto = self.intr_obj(I::ObjectProto)?;
        let key = self.key(K::Str("__proto__"))?;
        self.put_accessor(
            object_proto,
            key,
            Some(Native::ObjectProtoGet),
            Some(Native::ObjectProtoSet),
        )?;
        let key = self.key(K::Sym(I::SymToStringTag))?;
        let tag = self.heap.intern_str("BigInt")?;
        self.heap.define_own(
            self.intr_obj(I::BigIntProto)?,
            key,
            tag.into(),
            Attrs::new(Attrs::CONFIGURABLE),
        )?;
        let symbol_proto = self.intr_obj(I::SymbolProto)?;
        let key = self.key(K::Str("description"))?;
        self.put_accessor(symbol_proto, key, Some(Native::SymbolDescription), None)?;
        let key = self.key(K::Sym(I::SymToPrimitive))?;
        self.put_native(
            symbol_proto,
            key,
            Native::SymbolToPrimitive,
            Attrs::CONFIGURABLE,
        )?;
        let key = self.key(K::Sym(I::SymToStringTag))?;
        let tag = self.heap.intern_str("Symbol")?;
        self.heap.define_own(
            symbol_proto,
            key,
            tag.into(),
            Attrs::new(Attrs::CONFIGURABLE),
        )?;
        let function_proto = self.intr_obj(I::FunctionProto)?;
        let thrower = self.intr(I::ThrowTypeError)?;
        for name in ["caller", "arguments"] {
            self.rooted(|e| {
                let pair = e.heap.alloc_class(
                    None,
                    Class::Accessor {
                        get: thrower,
                        set: thrower,
                    },
                )?;
                e.tpush(pair.into())?;
                let key = e.key(K::Str(name))?;
                e.heap.define_own(
                    function_proto,
                    key,
                    pair.into(),
                    Attrs::new(Attrs::ACCESSOR | Attrs::CONFIGURABLE),
                )?;
                Ok(())
            })?;
        }
        let key = self.key(K::Sym(I::SymHasInstance))?;
        self.put_native(function_proto, key, Native::FunctionHasInstance, 0)?;
        Ok(())
    }

    fn make_function_proto(&mut self, slot: I, native: Native, name: &str) -> X<ObjRef> {
        let parent = self.intr_obj(I::FunctionProto)?;
        let p = self.heap.alloc_object(Some(parent))?;
        self.set_intr(slot, p.into())?;
        let key = PropertyKey::String(self.intr_atom(I::Constructor)?);
        let ctor = self.put_native(p, key, native, Attrs::CONFIGURABLE)?;
        let function = self
            .heap
            .get_own(parent, key)?
            .and_then(|p| p.0.object())
            .ok_or_else(super::fault)?;
        self.heap.set_proto(ctor, Some(function))?;
        let key = PropertyKey::String(self.intr_atom(I::Prototype)?);
        self.heap.define_own(ctor, key, p.into(), Attrs::new(0))?;
        let key = self.key(K::Sym(I::SymToStringTag))?;
        let tag = self.heap.intern_str(name)?;
        self.heap
            .define_own(p, key, tag.into(), Attrs::new(Attrs::CONFIGURABLE))?;
        Ok(p)
    }

    fn make_generators(&mut self, asynchronous: bool) -> X<()> {
        let (proto, parent, slot, name, methods) = if asynchronous {
            (
                self.make_function_proto(
                    I::AsyncGeneratorFunctionProto,
                    Native::AsyncGeneratorFunctionCtor,
                    "AsyncGeneratorFunction",
                )?,
                I::AsyncIteratorProto,
                I::AsyncGeneratorProto,
                "AsyncGenerator",
                [
                    Native::AsyncGeneratorNext,
                    Native::AsyncGeneratorReturn,
                    Native::AsyncGeneratorThrow,
                ],
            )
        } else {
            (
                self.make_function_proto(
                    I::GeneratorFunctionProto,
                    Native::GeneratorFunctionCtor,
                    "GeneratorFunction",
                )?,
                I::IteratorProto,
                I::GeneratorProto,
                "Generator",
                [
                    Native::GeneratorNext,
                    Native::GeneratorReturn,
                    Native::GeneratorThrow,
                ],
            )
        };
        let iter = self.heap.alloc_object(Some(self.intr_obj(parent)?))?;
        self.set_intr(slot, iter.into())?;
        let attrs = Attrs::new(Attrs::CONFIGURABLE);
        let key = PropertyKey::String(self.intr_atom(I::Prototype)?);
        self.heap.define_own(proto, key, iter.into(), attrs)?;
        let key = PropertyKey::String(self.intr_atom(I::Constructor)?);
        self.heap.define_own(iter, key, proto.into(), attrs)?;
        for (key, n) in [I::Next, I::Return, I::Throw].into_iter().zip(methods) {
            let key = PropertyKey::String(self.intr_atom(key)?);
            self.put_native(iter, key, n, METHOD)?;
        }
        let key = self.key(K::Sym(I::SymToStringTag))?;
        let tag = self.heap.intern_str(name)?;
        self.heap.define_own(iter, key, tag.into(), attrs)?;
        Ok(())
    }

    fn make_iterators(&mut self) -> X<()> {
        let object = self.intr_obj(I::ObjectProto)?;
        let proto = self.heap.alloc_object(Some(object))?;
        self.set_intr(I::IteratorProto, proto.into())?;
        let iterator = self.key(K::Sym(I::SymIterator))?;
        self.put_native(proto, iterator, Native::IteratorIdentity, METHOD)?;
        let asynchronous = self.heap.alloc_object(Some(object))?;
        self.set_intr(I::AsyncIteratorProto, asynchronous.into())?;
        let key = self.key(K::Sym(I::SymAsyncIterator))?;
        self.put_native(asynchronous, key, Native::AsyncIteratorIdentity, METHOD)?;
        let adapter = self.heap.alloc_object(Some(asynchronous))?;
        self.set_intr(I::AsyncFromSyncIteratorProto, adapter.into())?;
        for (name, n) in [
            (I::Next, Native::AsyncFromSyncNext),
            (I::Return, Native::AsyncFromSyncReturn),
            (I::Throw, Native::AsyncFromSyncThrow),
        ] {
            let key = PropertyKey::String(self.intr_atom(name)?);
            self.put_native(adapter, key, n, METHOD)?;
        }
        let tag = self.key(K::Sym(I::SymToStringTag))?;
        for (slot, name, next) in [
            (
                I::RegExpIteratorProto,
                "RegExp String Iterator",
                Native::RegExpNext,
            ),
            (I::MapIteratorProto, "Map Iterator", Native::MapNext),
            (I::SetIteratorProto, "Set Iterator", Native::SetNext),
            (I::ArrayIteratorProto, "Array Iterator", Native::ArrayNext),
            (
                I::StringIteratorProto,
                "String Iterator",
                Native::StringNext,
            ),
        ] {
            let p = self.heap.alloc_object(Some(proto))?;
            self.set_intr(slot, p.into())?;
            let key = self.key(K::Str("next"))?;
            self.put_native(p, key, next, METHOD)?;
            let name = self.heap.intern_str(name)?;
            self.heap
                .define_own(p, tag, name.into(), Attrs::new(Attrs::CONFIGURABLE))?;
        }
        let array = self.intr_obj(I::ArrayProto)?;
        let key = self.key(K::Str("values"))?;
        let values = self.heap.get_own(array, key)?.ok_or_else(super::fault)?.0;
        self.set_intr(I::ArrayValues, values)?;
        self.heap
            .define_own(array, iterator, values, Attrs::new(METHOD))?;
        let string = self.intr_obj(I::StringProto)?;
        self.put_native(string, iterator, Native::StringIterator, METHOD)?;
        self.make_iterator_helpers(proto)
    }

    fn make_iterator_helpers(&mut self, proto: ObjRef) -> X<()> {
        let global = self.intr_obj(I::Global)?;
        let key = self.key(K::Str("Iterator"))?;
        let ctor = self.put_native(global, key, Native::IteratorCtor, METHOD)?;
        self.set_intr(I::IteratorCtor, ctor.into())?;
        let key = PropertyKey::String(self.intr_atom(I::Prototype)?);
        self.heap
            .define_own(ctor, key, proto.into(), Attrs::new(0))?;
        let key = self.key(K::Str("from"))?;
        self.put_native(ctor, key, Native::IteratorFrom, METHOD)?;
        let key = self.key(K::Str("concat"))?;
        self.put_native(ctor, key, Native::IteratorConcat, METHOD)?;
        for (name, n) in [
            ("zip", Native::IteratorZip),
            ("zipKeyed", Native::IteratorZipKeyed),
        ] {
            let key = self.key(K::Str(name))?;
            self.put_native(ctor, key, n, METHOD)?;
        }

        let key = PropertyKey::String(self.intr_atom(I::Constructor)?);
        self.put_accessor(
            proto,
            key,
            Some(Native::IteratorGetConstructor),
            Some(Native::IteratorSetConstructor),
        )?;
        for (name, native) in [
            ("includes", Native::IteratorIncludes),
            ("chunks", Native::IteratorChunks),
            ("windows", Native::IteratorWindows),
            ("join", Native::IteratorJoin),
            ("drop", Native::IteratorDrop),
            ("every", Native::IteratorEvery),
            ("filter", Native::IteratorFilter),
            ("find", Native::IteratorFind),
            ("flatMap", Native::IteratorFlatMap),
            ("forEach", Native::IteratorForEach),
            ("map", Native::IteratorMap),
            ("reduce", Native::IteratorReduce),
            ("some", Native::IteratorSome),
            ("take", Native::IteratorTake),
            ("toArray", Native::IteratorToArray),
        ] {
            let key = self.key(K::Str(name))?;
            self.put_native(proto, key, native, METHOD)?;
        }
        let tag = self.key(K::Sym(I::SymToStringTag))?;
        self.put_accessor(
            proto,
            tag,
            Some(Native::IteratorGetTag),
            Some(Native::IteratorSetTag),
        )?;
        for (slot, next, ret) in [
            (
                I::IteratorHelperProto,
                Native::IteratorHelperNext,
                Native::IteratorHelperReturn,
            ),
            (
                I::IteratorWrapperProto,
                Native::IteratorWrapperNext,
                Native::IteratorWrapperReturn,
            ),
        ] {
            let p = self.heap.alloc_object(Some(proto))?;
            self.set_intr(slot, p.into())?;
            let key = PropertyKey::String(self.intr_atom(I::Next)?);
            self.put_native(p, key, next, METHOD)?;
            let key = PropertyKey::String(self.intr_atom(I::Return)?);
            self.put_native(p, key, ret, METHOD)?;
        }
        let p = self.intr_obj(I::IteratorHelperProto)?;
        let name = self.heap.intern_str("Iterator Helper")?;
        self.heap
            .define_own(p, tag, name.into(), Attrs::new(Attrs::CONFIGURABLE))?;
        Ok(())
    }

    fn make_collection_prototypes(&mut self) -> X<()> {
        for (slot, default, size) in [
            (I::MapProto, "entries", Native::MapSize),
            (I::SetProto, "values", Native::SetSize),
        ] {
            let proto = self.intr_obj(slot)?;
            let ctor = self
                .heap
                .get_own(proto, PropertyKey::String(self.intr_atom(I::Constructor)?))?
                .and_then(|p| p.0.object())
                .ok_or_else(super::fault)?;
            let species = self.key(K::Sym(I::SymSpecies))?;
            self.put_accessor(ctor, species, Some(Native::ArraySpecies), None)?;
            let size_key = PropertyKey::String(self.intr_atom(I::Size)?);
            self.put_accessor(proto, size_key, Some(size), None)?;
            let key = self.key(K::Str(default))?;
            let method = self.heap.get_own(proto, key)?.ok_or_else(super::fault)?.0;
            let iterator = self.key(K::Sym(I::SymIterator))?;
            self.heap
                .define_own(proto, iterator, method, Attrs::new(METHOD))?;
            if slot == I::SetProto {
                let keys = PropertyKey::String(self.intr_atom(I::Keys)?);
                self.heap
                    .define_own(proto, keys, method, Attrs::new(METHOD))?;
            }
        }
        for (slot, name) in [
            (I::MapProto, "Map"),
            (I::SetProto, "Set"),
            (I::WeakRefProto, "WeakRef"),
            (I::RegistryProto, "FinalizationRegistry"),
            (I::WeakMapProto, "WeakMap"),
            (I::WeakSetProto, "WeakSet"),
        ] {
            let proto = self.intr_obj(slot)?;
            let tag = self.key(K::Sym(I::SymToStringTag))?;
            let value = self.heap.intern_str(name)?;
            self.heap
                .define_own(proto, tag, value.into(), Attrs::new(Attrs::CONFIGURABLE))?;
        }
        Ok(())
    }

    fn numeric_globals(&mut self, global: ObjRef) -> X<()> {
        use core::f64::consts::*;
        let key = self.key(K::Str("Number"))?;
        let number = self
            .heap
            .get_own(global, key)?
            .and_then(|p| p.0.object())
            .ok_or_else(super::fault)?;
        for (name, x) in [
            ("EPSILON", f64::EPSILON),
            ("MAX_VALUE", f64::MAX),
            ("MIN_VALUE", f64::from_bits(1)),
            ("MAX_SAFE_INTEGER", 9007199254740991.0),
            ("MIN_SAFE_INTEGER", -9007199254740991.0),
            ("POSITIVE_INFINITY", f64::INFINITY),
            ("NEGATIVE_INFINITY", f64::NEG_INFINITY),
            ("NaN", f64::NAN),
        ] {
            let key = self.key(K::Str(name))?;
            self.heap
                .define_own(number, key, Value::number(x), Attrs::new(0))?;
        }
        for name in ["parseInt", "parseFloat"] {
            let key = self.key(K::Str(name))?;
            let func = self.heap.get_own(number, key)?.ok_or_else(super::fault)?.0;
            self.heap
                .define_own(global, key, func, Attrs::new(METHOD))?;
        }
        for (name, native) in [
            ("encodeURI", Native::EncodeURI),
            ("encodeURIComponent", Native::EncodeComponent),
            ("decodeURI", Native::DecodeURI),
            ("decodeURIComponent", Native::DecodeComponent),
            ("escape", Native::Escape),
            ("unescape", Native::Unescape),
            ("eval", Native::Eval),
            ("isNaN", Native::GlobalIsNaN),
            ("isFinite", Native::GlobalIsFinite),
        ] {
            let key = self.key(K::Str(name))?;
            self.put_native(global, key, native, METHOD)?;
        }
        let math = self.namespace(global, "Math")?;
        for (name, x) in [
            ("E", E),
            ("LN10", LN_10),
            ("LN2", LN_2),
            ("LOG2E", LOG2_E),
            ("LOG10E", LOG10_E),
            ("PI", PI),
            ("SQRT1_2", FRAC_1_SQRT_2),
            ("SQRT2", SQRT_2),
        ] {
            let key = self.key(K::Str(name))?;
            self.heap
                .define_own(math, key, Value::number(x), Attrs::new(0))?;
        }
        for (name, native) in [
            ("abs", Native::MathAbs),
            ("acos", Native::MathAcos),
            ("acosh", Native::MathAcosh),
            ("asin", Native::MathAsin),
            ("asinh", Native::MathAsinh),
            ("atan", Native::MathAtan),
            ("atanh", Native::MathAtanh),
            ("atan2", Native::MathAtan2),
            ("cbrt", Native::MathCbrt),
            ("ceil", Native::MathCeil),
            ("clz32", Native::MathClz32),
            ("cos", Native::MathCos),
            ("cosh", Native::MathCosh),
            ("exp", Native::MathExp),
            ("expm1", Native::MathExpm1),
            ("floor", Native::MathFloor),
            ("f16round", Native::MathF16round),
            ("fround", Native::MathFround),
            ("hypot", Native::MathHypot),
            ("imul", Native::MathImul),
            ("log", Native::MathLog),
            ("log1p", Native::MathLog1p),
            ("log10", Native::MathLog10),
            ("log2", Native::MathLog2),
            ("max", Native::MathMax),
            ("min", Native::MathMin),
            ("pow", Native::MathPow),
            ("random", Native::MathRandom),
            ("round", Native::MathRound),
            ("sign", Native::MathSign),
            ("sin", Native::MathSin),
            ("sinh", Native::MathSinh),
            ("sqrt", Native::MathSqrt),
            ("tan", Native::MathTan),
            ("tanh", Native::MathTanh),
            ("trunc", Native::MathTrunc),
        ] {
            let key = self.key(K::Str(name))?;
            self.put_native(math, key, native, METHOD)?;
        }
        Ok(())
    }

    fn namespace(&mut self, global: ObjRef, name: &'static str) -> X<ObjRef> {
        self.rooted(|e| {
            let key = e.heap.intern_str(name)?;
            e.tpush(key.into())?;
            let obj = e.heap.alloc_object(Some(e.intr_obj(I::ObjectProto)?))?;
            e.heap.define_own(
                global,
                PropertyKey::String(key),
                obj.into(),
                Attrs::new(METHOD),
            )?;
            let tag = e.key(K::Sym(I::SymToStringTag))?;
            e.heap
                .define_own(obj, tag, key.into(), Attrs::new(Attrs::CONFIGURABLE))?;

            Ok(obj)
        })
    }

    /// `Symbol.iterator` and the other well-known symbols (§20.4.2).
    fn make_symbol_statics(&mut self) -> X<()> {
        let global = self.intr_obj(I::Global)?;
        let key = self.key(K::Str("Symbol"))?;
        let symbol = self
            .heap
            .get_own(global, key)?
            .and_then(|p| p.0.object())
            .ok_or_else(super::fault)?;
        for &(i, name) in WELL_KNOWN {
            let key = self.key(K::Str(name))?;
            let s = self.intr(i)?;
            self.heap.define_own(symbol, key, s, Attrs::new(0))?;
        }
        Ok(())
    }

    /// A key as a property key: an atom, interned here, is kept alive by
    /// the property the caller defines with it next, before which the
    /// caller allocates nothing but through `put_native`, which roots it.
    fn key(&mut self, k: K) -> X<PropertyKey> {
        Ok(match k {
            K::Atom(i) => PropertyKey::String(self.intr_atom(i)?),
            K::Str(s) => PropertyKey::String(self.heap.intern_str(s)?),
            K::Sym(i) => PropertyKey::Symbol(self.intr(i)?.symbol().ok_or_else(super::fault)?),
        })
    }

    /// Defines a new function for `native` on `target` under `key`.
    fn put_native(
        &mut self,
        target: ObjRef,
        key: PropertyKey,
        native: Native,
        attrs: u8,
    ) -> X<ObjRef> {
        let mark = self.tpush(key.value())?;
        let r = (|| -> X<ObjRef> {
            let f = self.new_native(native)?;
            self.tpush(f.into())?;
            self.heap
                .define_own(target, key, f.into(), Attrs::new(attrs))?;
            Ok(f)
        })();
        self.trunc(mark);
        r
    }

    /// Defines an accessor property of built-in getter and setter,
    /// configurable and not enumerable.
    fn put_accessor(
        &mut self,
        target: ObjRef,
        key: PropertyKey,
        get: Option<Native>,
        set: Option<Native>,
    ) -> X<()> {
        let mark = self.tpush(key.value())?;
        let r = (|| -> X<()> {
            let get = match get {
                Some(n) => {
                    let f = self.new_native(n)?;
                    self.tpush(f.into())?;
                    f.into()
                }
                None => Value::UNDEFINED,
            };
            let set = match set {
                Some(n) => {
                    let f = self.new_native(n)?;
                    self.tpush(f.into())?;
                    f.into()
                }
                None => Value::UNDEFINED,
            };
            let pair = self.heap.alloc_class(None, Class::Accessor { get, set })?;
            let attrs = Attrs::new(Attrs::ACCESSOR | Attrs::CONFIGURABLE);
            self.heap.define_own(target, key, pair.into(), attrs)?;
            Ok(())
        })();
        self.trunc(mark);
        r
    }
}

/// `Symbol.` and a well-known symbol's name, as its description.
fn describe_symbol(name: &str, out: &mut [u8; 32]) -> usize {
    let mut n = 0;
    for &b in b"Symbol.".iter().chain(name.as_bytes()) {
        if let Some(slot) = out.get_mut(n) {
            *slot = b;
            n += 1;
        }
    }
    n
}

#[cfg(test)]
impl Engine {
    pub(crate) fn install_test262(&mut self) -> X<()> {
        let global = self.intr_obj(I::Global)?;
        let host = self.namespace(global, "$262")?;
        let key = self.key(K::Str("global"))?;
        self.heap
            .define_own(host, key, global.into(), Attrs::DEFAULT)?;
        for (name, native) in [
            ("gc", Native::TestGc),
            ("evalScript", Native::TestScript),
            ("detachArrayBuffer", Native::TestDetach),
        ] {
            let key = self.key(K::Str(name))?;
            self.put_native(host, key, native, METHOD)?;
        }
        Ok(())
    }
}
