//! Semantic inputs to the driving protocol.

/// The modifier roles a state holds, as a chord names them: `C-` control,
/// `M-` alt, `S-` shift, in that order, and `-` alone for none.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct Held {
    pub control: bool,
    pub alt: bool,
    pub shift: bool,
}

impl Held {
    /// The chord prefix: `C-M-S-` with the absent roles left out, `-`
    /// for none.
    pub const fn prefix(self) -> &'static str {
        match (self.control, self.alt, self.shift) {
            (false, false, false) => "-",
            (false, false, true) => "S-",
            (false, true, false) => "M-",
            (false, true, true) => "M-S-",
            (true, false, false) => "C-",
            (true, false, true) => "C-S-",
            (true, true, false) => "C-M-",
            (true, true, true) => "C-M-S-",
        }
    }

    /// A prefix as `prefix` writes it, and nothing else.
    pub fn parse(text: &str) -> Option<Self> {
        if text == "-" {
            return Some(Self::default());
        }
        let mut held = Self::default();
        let mut rest = text;
        for (mark, slot) in [
            ("C-", &mut held.control),
            ("M-", &mut held.alt),
            ("S-", &mut held.shift),
        ] {
            if let Some(after) = rest.strip_prefix(mark) {
                *slot = true;
                rest = after;
            }
        }
        (rest.is_empty() && held != Self::default()).then_some(held)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_role_set_has_one_round_tripping_prefix() {
        for bits in 0..8 {
            let held = Held {
                control: bits & 4 != 0,
                alt: bits & 2 != 0,
                shift: bits & 1 != 0,
            };
            assert_eq!(Held::parse(held.prefix()), Some(held));
        }
    }
}
