//! A `Value` is an opaque NaN-boxed `u64` (td-js/DESIGN.md, "Values and
//! the heap"): a double is its own bits, every NaN canonicalized to one;
//! anything else sits in the payload of a negative quiet NaN, which no
//! double the engine stores ever is, as a 3-bit tag over 48 bits of
//! immediate or of arena index and generation.

/// The one NaN a `Value` holds.
const CANONICAL_NAN: u64 = 0x7FF8_0000_0000_0000;
/// Every bit pattern at or above this is boxed: a negative quiet NaN.
const BOXED: u64 = 0xFFF8_0000_0000_0000;
const TAG_SHIFT: u32 = 48;
const PAYLOAD: u64 = (1 << TAG_SHIFT) - 1;

const TAG_SPECIAL: u64 = 0;
const TAG_INT: u64 = 1;
const TAG_STRING: u64 = 2;
const TAG_SYMBOL: u64 = 3;
const TAG_OBJECT: u64 = 4;
const TAG_BIGINT: u64 = 5;

const UNDEFINED: u64 = 0;
const NULL: u64 = 1;
const FALSE: u64 = 2;
const TRUE: u64 = 3;
const HOLE: u64 = 4;

const fn boxed(tag: u64, payload: u64) -> u64 {
    BOXED | (tag << TAG_SHIFT) | (payload & PAYLOAD)
}

/// A slot of one of the heap's arenas: its index and the generation the
/// slot had when the referent was made (td-js/DESIGN.md, "Values and the
/// heap"). A reference whose generation is not the slot's names nothing.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Ref {
    pub(crate) index: u32,
    pub(crate) gen: u16,
}

impl Ref {
    pub fn index(self) -> u32 {
        self.index
    }
    pub fn generation(self) -> u16 {
        self.gen
    }
    const fn payload(self) -> u64 {
        ((self.gen as u64) << 32) | self.index as u64
    }
    const fn from_payload(payload: u64) -> Ref {
        Ref {
            index: payload as u32,
            gen: (payload >> 32) as u16,
        }
    }
}

macro_rules! typed_ref {
    ($(#[$doc:meta])* $name:ident) => {
        $(#[$doc])*
        #[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
        pub struct $name(pub(crate) Ref);
        impl $name {
            pub fn raw(self) -> Ref {
                self.0
            }
        }
    };
}

typed_ref!(
    /// An object in the object arena: ordinary objects and closures.
    ObjRef
);
typed_ref!(
    /// A string in the string arena.
    StrRef
);
typed_ref!(
    /// A symbol in the symbol arena.
    SymRef
);
typed_ref!(
    /// A shape (hidden class) in the shape arena; never a `Value`.
    ShapeRef
);
typed_ref!(
    /// An environment (a closure's captured bindings); never a `Value`.
    EnvRef
);

/// What a value is, as `typeof` and the abstract operations ask.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ValueKind {
    Undefined,
    Null,
    Boolean,
    Number,
    BigInt,
    String,
    Symbol,
    Object,
}

/// An opaque NaN-boxed ECMAScript value. Each value has exactly one
/// encoding (an integral number in `i32` range other than -0 is always
/// the integer immediate, every NaN the canonical one), so equal bits
/// are always SameValue, and SameValue is equal bits for every kind but
/// strings, which compare by contents unless both are atoms.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub struct Value(u64);

impl Value {
    pub const UNDEFINED: Value = Value(boxed(TAG_SPECIAL, UNDEFINED));
    pub const NULL: Value = Value(boxed(TAG_SPECIAL, NULL));
    pub const FALSE: Value = Value(boxed(TAG_SPECIAL, FALSE));
    pub const TRUE: Value = Value(boxed(TAG_SPECIAL, TRUE));
    pub const NAN: Value = Value(CANONICAL_NAN);
    /// The engine's marker for a lexical binding in its TDZ and an array's
    /// hole: never a value script holds. Its kind reads as `undefined`.
    pub(crate) const HOLE: Value = Value(boxed(TAG_SPECIAL, HOLE));

    pub const fn bool(b: bool) -> Value {
        if b {
            Value::TRUE
        } else {
            Value::FALSE
        }
    }

    pub const fn int(i: i32) -> Value {
        Value(boxed(TAG_INT, i as u32 as u64))
    }

    /// A number: the integer immediate when the double is integral, in
    /// `i32` range and not -0; else the double's bits, any NaN, signalling
    /// or quiet, of either sign and any payload, as the canonical one.
    pub fn number(f: f64) -> Value {
        if f.is_nan() {
            return Value::NAN;
        }
        // `as` saturates, so only an integral double in range survives
        // the round trip.
        let i = f as i32;
        if f64::from(i) == f && !(i == 0 && f.is_sign_negative()) {
            return Value::int(i);
        }
        Value(f.to_bits())
    }

    pub(crate) const fn from_ref(tag: u64, r: Ref) -> Value {
        Value(boxed(tag, r.payload()))
    }

    const fn tag(self) -> Option<u64> {
        if self.0 >= BOXED {
            Some((self.0 >> TAG_SHIFT) & 0x7)
        } else {
            None
        }
    }

    pub fn kind(self) -> ValueKind {
        match self.tag() {
            None | Some(TAG_INT) => ValueKind::Number,
            Some(TAG_BIGINT) => ValueKind::BigInt,
            Some(TAG_STRING) => ValueKind::String,
            Some(TAG_SYMBOL) => ValueKind::Symbol,
            Some(TAG_OBJECT) => ValueKind::Object,
            // Only the four specials are ever constructed with this tag,
            // and no constructor makes tags 6 to 7.
            _ => match self.0 & PAYLOAD {
                NULL => ValueKind::Null,
                FALSE | TRUE => ValueKind::Boolean,
                _ => ValueKind::Undefined,
            },
        }
    }

    pub fn is_undefined(self) -> bool {
        self == Value::UNDEFINED
    }
    pub fn is_null(self) -> bool {
        self == Value::NULL
    }
    pub fn as_bool(self) -> Option<bool> {
        match self {
            Value::TRUE => Some(true),
            Value::FALSE => Some(false),
            _ => None,
        }
    }
    pub fn as_int(self) -> Option<i32> {
        (self.tag() == Some(TAG_INT)).then_some(self.0 as u32 as i32)
    }
    pub fn is_number(self) -> bool {
        matches!(self.tag(), None | Some(TAG_INT))
    }
    pub fn as_number(self) -> Option<f64> {
        match self.tag() {
            None => Some(f64::from_bits(self.0)),
            Some(TAG_INT) => Some(f64::from(self.0 as u32 as i32)),
            _ => None,
        }
    }

    fn ref_with(self, tag: u64) -> Option<Ref> {
        (self.tag() == Some(tag)).then(|| Ref::from_payload(self.0 & PAYLOAD))
    }
    pub fn object(self) -> Option<ObjRef> {
        self.ref_with(TAG_OBJECT).map(ObjRef)
    }
    pub(crate) fn bigint(self) -> Option<StrRef> {
        self.ref_with(TAG_BIGINT).map(StrRef)
    }
    pub(crate) fn from_bigint(atom: StrRef) -> Self {
        Self::from_ref(TAG_BIGINT, atom.0)
    }
    pub fn string(self) -> Option<StrRef> {
        self.ref_with(TAG_STRING).map(StrRef)
    }
    pub fn symbol(self) -> Option<SymRef> {
        self.ref_with(TAG_SYMBOL).map(SymRef)
    }

    /// The encoding, for diagnostics and the tests; there is no way back.
    pub fn bits(self) -> u64 {
        self.0
    }

    /// Any 64 bits as a value, for the tests that probe decoding.
    #[cfg(test)]
    pub(crate) fn from_bits(bits: u64) -> Value {
        Value(bits)
    }
}

impl From<ObjRef> for Value {
    fn from(r: ObjRef) -> Value {
        Value::from_ref(TAG_OBJECT, r.0)
    }
}
impl From<StrRef> for Value {
    fn from(r: StrRef) -> Value {
        Value::from_ref(TAG_STRING, r.0)
    }
}
impl From<SymRef> for Value {
    fn from(r: SymRef) -> Value {
        Value::from_ref(TAG_SYMBOL, r.0)
    }
}

impl core::fmt::Debug for Value {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self.kind() {
            ValueKind::Undefined => f.write_str("undefined"),
            ValueKind::Null => f.write_str("null"),
            ValueKind::Boolean => write!(f, "{}", *self == Value::TRUE),
            ValueKind::Number => match self.as_int() {
                Some(i) => write!(f, "{i}"),
                None => write!(f, "{:?}", f64::from_bits(self.0)),
            },
            ValueKind::BigInt => write!(f, "bigint#{:?}", self.ref_with(TAG_BIGINT)),
            ValueKind::String => write!(f, "string#{:?}", self.ref_with(TAG_STRING)),
            ValueKind::Symbol => write!(f, "symbol#{:?}", self.ref_with(TAG_SYMBOL)),
            ValueKind::Object => write!(f, "object#{:?}", self.ref_with(TAG_OBJECT)),
        }
    }
}
