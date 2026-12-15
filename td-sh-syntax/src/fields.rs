//! Track quoted segments and split expansion results on IFS.

use crate::allocation::{self, Error, Reservations};
use crate::pattern::QChar;
use td_std::prelude::*;

/// A field under construction. `cuts` records, as indices into `chars` and
/// in the order they happened, two things splitting has to see that are not
/// characters.
///
/// A `Quote` is where a quoted segment began, so an empty result is still a
/// field: `""` is one empty argument, while an unquoted empty `$x` is none at
/// all. A position rather than a flag because splitting needs to know which
/// PIECE the quotes fell in: `""$A""` keeps an empty field at each end, where
/// `$A` keeps none.
///
/// A `Break` is the boundary between two positional parameters of an
/// unquoted `$@` or `$*` that will be split. Splitting reads one as IFS
/// WHITESPACE whatever IFS holds: ash joins those parameters on a NUL, which
/// its splitter matches as whitespace, so a boundary absorbs the IFS
/// whitespace beside it and one non-whitespace IFS character after it, and an
/// empty parameter between two is no field.
///
/// An `End` is where an UNQUOTED expansion's characters stopped. ash splits
/// each expansion as a region of its own, and the one rule that does not
/// reach across a region's end is the non-whitespace separator that IFS
/// whitespace before it absorbs: `L='a '; R=':b'; IFS=' :'; $L$R` is `a`, an
/// empty field, `b`, where `x='a :b'; $x` is `a`, `b`. Everything else reads
/// straight through an `End`.
///
/// One list rather than two because a quote and a break can fall at the same
/// index, and which came first decides the answer: `""$@` over `("", b)` is
/// an empty field then `b`, `$@""` over `(a, "")` is `a` then an empty field.
#[derive(Default)]
pub struct Field {
    chars: Vec<QChar>,
    cuts: Vec<(usize, Cut)>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Cut {
    Quote,
    Break,
    End,
}

impl Field {
    pub fn opened(a: &impl Reservations, quoted: bool) -> Result<Self, Error> {
        let mut field = Self::default();
        if quoted {
            field.quote(a)?;
        }
        Ok(field)
    }
    pub fn chars(&self) -> &[QChar] {
        &self.chars
    }

    pub fn quote(&mut self, a: &impl Reservations) -> Result<(), Error> {
        allocation::push_in(a, &mut self.cuts, (self.chars.len(), Cut::Quote))
    }
    pub fn brk(&mut self, a: &impl Reservations) -> Result<(), Error> {
        allocation::push_in(a, &mut self.cuts, (self.chars.len(), Cut::Break))
    }
    pub fn end(&mut self, a: &impl Reservations) -> Result<(), Error> {
        allocation::push_in(a, &mut self.cuts, (self.chars.len(), Cut::End))
    }
    pub fn push_text(
        &mut self,
        a: &impl Reservations,
        text: &str,
        quoted: bool,
        expanded: bool,
    ) -> Result<(), Error> {
        allocation::reserve_vec(a, &mut self.chars, text.chars().count())?;
        for c in text.chars() {
            allocation::push_in(
                a,
                &mut self.chars,
                QChar {
                    c,
                    quoted,
                    expanded,
                },
            )?;
        }
        Ok(())
    }

    /// Keep prior quoting when a nested expansion is inserted.
    pub fn push_chars(
        &mut self,
        a: &impl Reservations,
        chars: &[QChar],
        quoted: bool,
    ) -> Result<(), Error> {
        allocation::reserve_vec(a, &mut self.chars, chars.len())?;
        for q in chars {
            allocation::push_in(
                a,
                &mut self.chars,
                QChar {
                    c: q.c,
                    quoted: q.quoted || quoted,
                    expanded: true,
                },
            )?;
        }
        Ok(())
    }

    pub fn append(
        &mut self,
        a: &impl Reservations,
        other: &Field,
        quoted: bool,
    ) -> Result<(), Error> {
        let base = self.chars.len();
        allocation::reserve_vec(a, &mut self.cuts, other.cuts.len())?;
        self.push_chars(a, &other.chars, quoted)?;
        // Both buffers have room. Every offset lies within other.chars.
        for &(at, cut) in &other.cuts {
            allocation::push_in(a, &mut self.cuts, (base + at, cut))?;
        }
        Ok(())
    }
}

fn is_ifs_ws(c: char) -> bool {
    c == ' ' || c == '\t' || c == '\n'
}

/// IFS field splitting, applied only to characters that came out of an
/// expansion unquoted.
///
/// A quote mark takes part as a character that is never a separator and
/// adds nothing to the piece: it stops a run of IFS whitespace from being
/// skipped and makes the piece it lands in a field even when empty. That is
/// what keeps `""$A""` at `A='  abc  def  '` four fields wide in ash -- an
/// empty one, `abc`, `def`, an empty one -- while `$A` alone is two, and it is
/// the only rule here: a quoted empty word is one empty field because its
/// mark is a piece of its own. A parameter break is IFS whitespace, under an
/// empty IFS as under any other.
pub fn split_fields(
    a: &impl Reservations,
    ifs: &str,
    fields: Vec<Field>,
) -> Result<Vec<Vec<QChar>>, Error> {
    let mut out: Vec<Vec<QChar>> = Vec::new();
    for field in fields {
        let is_sep = |q: &QChar| q.expanded && !q.quoted && ifs.contains(q.c);
        let is_delim = |t: &Tok| match t {
            Tok::Char(q) => is_sep(q),
            Tok::Cut(Cut::Break) => true,
            Tok::Cut(Cut::Quote | Cut::End) => false,
        };
        let is_ws = |t: &Tok| match t {
            Tok::Char(q) => is_sep(q) && is_ifs_ws(q.c),
            Tok::Cut(Cut::Break) => true,
            Tok::Cut(Cut::Quote | Cut::End) => false,
        };
        let is_end = |t: &Tok| matches!(t, Tok::Cut(Cut::End));
        let mut toks = tokens(field).peekable();
        // Leading IFS whitespace never makes an empty first field.
        while toks.next_if(|t| is_ws(t) || is_end(t)).is_some() {}
        while toks.peek().is_some() {
            let mut piece = Vec::new();
            while let Some(t) = toks.next_if(|t| !is_delim(t)) {
                if let Tok::Char(q) = t {
                    allocation::push_in(a, &mut piece, q)?;
                }
            }
            allocation::push_in(a, &mut out, piece)?;
            let mut crossed = false;
            while let Some(t) = toks.next_if(|t| is_ws(t) || is_end(t)) {
                crossed |= is_end(&t);
            }
            // At most one non-whitespace separator delimits a field, and the
            // whitespace that ended a field absorbs one only within its own
            // region: in the next, leading whitespace is merely skipped, so
            // `L='a  '; R='  :b'` is `a`, an empty field, `b`.
            if !crossed && toks.next_if(|t| is_delim(t) && !is_ws(t)).is_some() {
                while toks.next_if(|t| is_ws(t) || is_end(t)).is_some() {}
            }
        }
    }
    Ok(out)
}

/// One step of a field as splitting reads it.
enum Tok {
    Char(QChar),
    Cut(Cut),
}

/// A field's characters with its cuts interleaved, each before the character
/// it was recorded at and in the order it was recorded.
fn tokens(field: Field) -> impl Iterator<Item = Tok> {
    let mut cuts = field.cuts.into_iter().peekable();
    let mut chars = field.chars.into_iter().enumerate().peekable();
    core::iter::from_fn(move || {
        if let Some((_, cut)) =
            cuts.next_if(|(offset, _)| chars.peek().is_none_or(|(at, _)| offset <= at))
        {
            return Some(Tok::Cut(cut));
        }
        chars.next().map(|(_, q)| Tok::Char(q))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::allocation::Alloc;

    fn split(a: &Alloc) -> Result<Vec<Vec<QChar>>, Error> {
        let mut field = Field::opened(a, true)?;
        field.push_text(a, "  a  ", false, true)?;
        field.end(a)?;
        let mut next = Field::default();
        next.push_text(a, " :b", false, true)?;
        next.brk(a)?;
        next.quote(a)?;
        field.append(a, &next, false)?;
        split_fields(a, " :", vec![field])
    }

    #[test]
    fn quotes_breaks_and_region_ends_survive_interleaving() {
        for limit in 0..128 {
            if let Ok(parts) = split(&Alloc::new(limit)) {
                assert!(limit > 0);
                let unlimited = Alloc::UNLIMITED;
                let words: Vec<_> = parts
                    .iter()
                    .map(|p| QChar::text(&unlimited, p).unwrap())
                    .collect();
                assert_eq!(words, ["", "a", "", "b", ""]);
                return;
            }
        }
        panic!("no successful split");
    }

    #[test]
    fn refused_append_preserves_the_original_cut_order() {
        let unlimited = Alloc::UNLIMITED;
        let mut field = Field::opened(&unlimited, true).unwrap();
        let mut other = Field::opened(&unlimited, true).unwrap();
        other.push_text(&unlimited, "new", false, true).unwrap();
        assert!(field.append(&Alloc::new(0), &other, false).is_err());
        assert!(field.chars().is_empty());
        assert_eq!(field.cuts, [(0, Cut::Quote)]);
    }
}
