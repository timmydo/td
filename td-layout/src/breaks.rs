//! Unicode 17 UAX #14 rev. 55 after CSS white-space processing.
//! Keep the same boundary decisions across text nodes and for both
//! intrinsic measurement and layout. No buffer proportional to a word.
use crate::{keyword, ComputedStyle, Property};
use td_unicode::{line_break, LineBreak, RegExpProperty};
use LineBreak::*;

#[derive(Clone, Copy)]
pub(crate) struct Policy {
    word: &'static str,
    fallback: bool,
    anywhere: bool,
}
impl Policy {
    pub(crate) fn new(style: &ComputedStyle) -> Self {
        let word = keyword(style, Property::WordBreak);
        let overflow = keyword(style, Property::OverflowWrap);
        let anywhere = overflow == "anywhere" || word == "break-word";
        Self {
            word,
            anywhere,
            fallback: anywhere || overflow == "break-word",
        }
    }
}
pub(crate) struct Boundary {
    pub ordinary: bool,
    pub emergency: bool,
    pub intrinsic: bool,
}
/// One decision for a boundary immediately before an item. The
/// trailing spaces hang there. A chosen hyphen belongs to the prefix.
#[derive(Default)]
pub(crate) struct Decision {
    pub control: bool,
    pub ordinary: bool,
    pub intrinsic: bool,
    pub emergency: bool,
    pub hyphen: Option<i64>,
    /// Another break at the same position can be taken without a dash.
    pub optional_dash: bool,
}

#[derive(Default)]
pub(crate) struct Wrapping {
    unicode: Breaks,
    soft_space: bool,
    // Only a visible item can own a following discretionary break.
    solid: bool,
    atomic: Option<bool>,
    hyphen: Option<i64>,
    dash_fallback: bool,
    hint: bool,
}

impl Wrapping {
    pub(crate) fn text(
        &mut self,
        ch: char,
        rest: &str,
        policy: Policy,
        rule: crate::inline::edges::Item,
        dash: impl FnOnce() -> i64,
    ) -> Decision {
        let boundary = self.unicode.boundary(ch, rest, policy);
        let hyphen = self.hyphen.take();
        let soft = rule.soft();
        if rule.hangs() {
            // Decide only once the next non-space is known (LB14–18).
            self.soft_space |= soft;
            return Decision::default();
        }
        if rule.keeps_space() {
            // A kept space consumes a prior opportunity like ink, and
            // can supply the next one even inside a run of spaces.
            let ordinary = self.solid && (self.pending() || soft && self.atomic.is_some());
            self.hint = false;
            self.atomic = None;
            self.soft_space = soft;
            self.solid = true;
            self.dash_fallback = false;
            return Decision {
                ordinary,
                intrinsic: ordinary,
                ..Decision::default()
            };
        }
        let hint = core::mem::take(&mut self.hint);
        let optional_dash = hint && (self.dash_fallback || soft && policy.fallback);
        let control = crate::inline::format_control(ch);
        let wrap = core::mem::take(&mut self.soft_space) || soft;
        let edge = self.atomic.take().is_some_and(|previous| previous || wrap);
        let ordinary = self.solid && (hint || edge || wrap && boundary.ordinary);
        let can_split = self.solid && soft && !control;
        self.solid = !control || self.solid && !ordinary;
        self.hyphen = (self.solid && ch == '\u{ad}').then(dash);
        self.dash_fallback = self.hyphen.is_some() && soft && policy.fallback;
        Decision {
            ordinary,
            intrinsic: ordinary || can_split && boundary.intrinsic,
            emergency: can_split && boundary.emergency,
            hyphen: hyphen.filter(|_| ordinary && !control),
            optional_dash,
            control,
        }
    }
    /// The sides of an empty box stay together. A space between
    /// them gives an opportunity after the box, never before it.
    pub(crate) fn empty(&mut self, blank: bool) -> Decision {
        let ordinary =
            self.solid && (self.hint || self.atomic == Some(true) || !blank && self.soft_space);
        *self = Self {
            solid: true,
            atomic: blank.then_some(true),
            ..Self::default()
        };
        Decision {
            ordinary,
            intrinsic: ordinary,
            ..Decision::default()
        }
    }
    /// A hint has no width and pays for a dash only if there is
    /// content on the far side. A disabled hint changes no state.
    pub(crate) fn hint(&mut self, soft: bool) {
        if soft {
            self.hint = true;
            self.unicode = Breaks::default();
        }
    }
    pub(crate) fn pending(&self) -> bool {
        self.hint || self.soft_space || self.atomic == Some(true)
    }
    pub(crate) fn atomic(&mut self, soft: bool, style: &ComputedStyle) -> Decision {
        let ordinary = self.solid && (soft || self.pending());
        let edge = Decision {
            ordinary,
            intrinsic: ordinary,
            hyphen: self.hyphen.filter(|_| ordinary),
            optional_dash: self.dash_fallback || soft && Policy::new(style).fallback,
            ..Decision::default()
        };
        *self = Self {
            atomic: Some(soft),
            solid: true,
            ..Self::default()
        };
        edge
    }
}

#[derive(Default)]
pub(crate) struct Breaks {
    // The last two effective classes (LB9), their base scalars, and the
    // most recent non-space for rules that look across a run of spaces.
    last: Option<LineBreak>,
    older: Option<LineBreak>,
    scalar: char,
    prior: char,
    nonspace: Option<LineBreak>,
    initial_quote: bool,
    joiner: bool,
    odd_flag: bool,
    number: bool,
    number_close: bool,
}
#[derive(Clone, Copy, PartialEq)]
enum Rule {
    Allow,
    Keep,
    Cluster,
}

fn property(c: char, name: &[u8]) -> bool {
    RegExpProperty::parse(name).is_some_and(|p| p.accepts(c as u32))
}

fn class(c: char) -> LineBreak {
    // Fast paths for common prose. Resolve LB1 before applying LB9.
    match c {
        'a'..='z' | 'A'..='Z' => Al,
        '0'..='9' => Nu,
        ' ' | '\t' => Sp,
        _ => match line_break(c) {
            Ai | Sg | Xx => Al,
            Sa if property(c, b"Mn") || property(c, b"Mc") => Cm,
            Sa => Al,
            Cj => Ns,
            other => other,
        },
    }
}
pub(crate) fn mandatory(c: char) -> bool {
    matches!(c, '\u{85}' | '\u{2028}' | '\u{2029}' | '\u{b}')
}
fn east(c: char) -> bool {
    matches!(
        c as u32,
        0x1100..=0x11ff
            | 0x2329..=0x232a
            | 0x2e80..=0xa4cf
            | 0xac00..=0xd7af
            | 0xf900..=0xfaff
            | 0xfe10..=0xfe6f
            | 0xff01..=0xffef
            | 0x1f000..=0x3fffd
    )
}
fn alphabetic(k: LineBreak) -> bool {
    matches!(k, Al | Hl)
}
fn ideograph(k: LineBreak) -> bool {
    matches!(k, Id | Eb | Em | Jl | Jv | Jt | H2 | H3)
}
fn syllable(k: LineBreak, c: char) -> bool {
    matches!(k, Ak | As) || c == '\u{25cc}'
}

impl Breaks {
    pub(crate) fn boundary(&mut self, ch: char, rest: &str, policy: Policy) -> Boundary {
        let mut k = class(ch);
        let attaches = matches!(k, Cm | Zwj) && self.last.is_some_and(|p| !matches!(p, Sp | Zw));
        let rule = if attaches {
            Rule::Cluster
        } else {
            if matches!(k, Cm | Zwj) {
                k = Al;
            }
            let rule = self.decide(ch, k, rest, policy.word);
            self.odd_flag = k == Ri && !self.odd_flag;
            self.number_close = matches!(k, Cl | Cp) && self.number;
            self.number = k == Nu || self.number && matches!(k, Is | Sy);
            if k != Sp {
                self.nonspace = Some(k);
                self.initial_quote = k == Qu
                    && property(ch, b"Pi")
                    && matches!(self.last, None | Some(Op | Qu | Gl | Sp | Zw));
            }
            self.older = self.last;
            self.last = Some(k);
            self.prior = self.scalar;
            self.scalar = ch;
            rule
        };
        self.joiner = ch == '\u{200d}';
        let ordinary = rule == Rule::Allow;
        Boundary {
            ordinary,
            emergency: policy.fallback && rule != Rule::Cluster,
            intrinsic: ordinary || policy.anywhere && rule != Rule::Cluster,
        }
    }
    fn decide(&self, ch: char, k: LineBreak, rest: &str, word: &str) -> Rule {
        use Rule::*;
        let Some(p) = self.last else { return Cluster };
        if matches!(k, Sp | Zw) {
            return Keep;
        }
        if self.nonspace == Some(Zw) {
            return Allow;
        }
        if self.joiner {
            return Cluster;
        }
        if p == Wj || k == Wj || p == Gl || k == Gl && !matches!(p, Sp | Ba | Hy | Hh) {
            return Keep;
        }
        // LB13–LB18 include punctuation separated by spaces.
        if matches!(k, Cl | Cp | Ex | Sy) || self.nonspace == Some(Op) || self.initial_quote {
            return Keep;
        }
        // Keep the two-scalar budget even for long combining runs.
        let following = || {
            rest.chars()
                .take(2)
                .filter(|&c| !matches!(class(c), Cm | Zwj))
        };
        let next = || following().next().map(class);
        if k == Qu
            && property(ch, b"Pf")
            && matches!(
                next(),
                None | Some(Sp | Gl | Wj | Cl | Qu | Cp | Ex | Is | Sy | Bk | Cr | Lf | Nl | Zw)
            )
        {
            return Keep;
        }
        if k == Is {
            return if p == Sp && next() == Some(Nu) {
                Allow
            } else {
                Keep
            };
        }
        if matches!(self.nonspace, Some(Cl | Cp)) && k == Ns || self.nonspace == Some(B2) && k == B2
        {
            return Keep;
        }
        if p == Sp {
            return Allow;
        }
        // LB19–LB22, including a hyphen at the start of a word.
        if k == Qu
            && (!property(ch, b"Pi") || !east(self.scalar) || !following().next().is_some_and(east))
            || p == Qu && (!property(self.scalar, b"Pf") || !east(self.prior) || !east(ch))
        {
            return Keep;
        }
        if p == Cb || k == Cb {
            return Allow;
        }
        if matches!(p, Hy | Hh)
            && (matches!(self.older, None | Some(Sp | Zw | Cb | Gl)) && alphabetic(k)
                || self.older == Some(Hl) && k != Hl)
            || matches!(k, Ba | Hh | Hy | Ns | In)
            || p == Bb
            || p == Sy && k == Hl
        {
            return Keep;
        }
        // LB26, LB28a, LB30a/b stay grouped even in emergency wrapping.
        if matches!(
            (p, k),
            (Jl, Jl | Jv | H2 | H3) | (Jv | H2, Jv | Jt) | (Jt | H3, Jt)
        ) || p == Ap && syllable(k, ch)
            || syllable(p, self.scalar) && matches!(k, Vf | Vi)
            || p == Vi
                && self.older.is_some_and(|o| syllable(o, self.prior))
                && (k == Ak || ch == '\u{25cc}')
            || syllable(p, self.scalar) && syllable(k, ch) && next() == Some(Vf)
            || self.odd_flag && k == Ri
            || k == Em
                && (p == Eb
                    || property(self.scalar, b"Cn")
                        && property(self.scalar, b"Extended_Pictographic"))
        {
            return Cluster;
        }
        let simple = |v| alphabetic(v) || v == Nu;
        if word == "break-all" && simple(p) && simple(k) {
            return Allow;
        }
        if word == "keep-all"
            && (simple(p) || ideograph(p) || p == Ns && line_break(self.scalar) == Cj)
            && (simple(k) || ideograph(k))
        {
            return Keep;
        }
        // LB23–LB25, LB27–LB30.
        if simple(p) && simple(k)
            || matches!(p, Po | Pr) && alphabetic(k)
            || alphabetic(p) && matches!(k, Po | Pr)
            || p == Pr && ideograph(k)
            || ideograph(p) && k == Po
            || (self.number || self.number_close) && matches!(k, Po | Pr)
            || k == Nu && (matches!(p, Pr | Po | Hy | Is) || self.number)
            || matches!(p, Po | Pr)
                && k == Op
                && (next() == Some(Nu)
                    || next() == Some(Is) && following().nth(1).map(class) == Some(Nu))
            || p == Is && alphabetic(k)
            || simple(p) && k == Op && !east(ch)
            || p == Cp && !east(self.scalar) && simple(k)
        {
            return Keep;
        }
        Allow
    }
}
