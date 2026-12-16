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

pub fn join_fields(
    a: &impl Reservations,
    fields: &[Field],
    separator: impl FnOnce() -> Option<char>,
    out: &mut Vec<QChar>,
) -> Result<(), Error> {
    // The fields a `$@` made are rejoined on IFS's first character, as `$*`'s
    // are, and on nothing when IFS is empty: ash's `s="$@"` at `IFS=:` is
    // `x:y z` (`word-split::IFS and joining arrays by assignments`), where
    // bash would use a space. That reaches `[[ "$@" == ... ]]` too, which ash
    // does not have and bash joins on a space. Asked only when there is
    // something to join, which spares the lookup for the common one field.
    //
    // Only a NON-splitting expansion reaches here, so no field carries a
    // `Break`, which this would otherwise close up on nothing.
    let sep = match fields.len() {
        0 | 1 => None,
        _ => separator(),
    };
    let separators = if sep.is_some() {
        fields.len().saturating_sub(1)
    } else {
        0
    };
    let extra = fields
        .iter()
        .try_fold(separators, |size, f| size.checked_add(f.chars.len()))
        .ok_or(Error)?;
    allocation::reserve_vec(a, out, extra)?;
    for (i, f) in fields.iter().enumerate() {
        if i > 0 {
            if let Some(c) = sep {
                allocation::push_in(
                    a,
                    out,
                    QChar {
                        c,
                        quoted: true,
                        expanded: false,
                    },
                )?;
            }
        }
        allocation::extend_from_slice_in(a, out, f.chars())?;
    }
    Ok(())
}

/// Append all fields of a splitting default or alternative expansion.
pub fn push_nested(
    a: &impl Reservations,
    fields: Vec<Field>,
    quoted: bool,
    done: &mut Vec<Field>,
    cur: &mut Field,
) -> Result<(), Error> {
    let mut rest = fields.into_iter();
    let Some(first) = rest.next() else {
        return Ok(());
    };
    append_fields(done, cur, |done, cur| {
        allocation::reserve_vec(a, done, rest.len())?;
        cur.append(a, &first, quoted)?;
        drop(first);
        for field in rest {
            let mut next = Field::opened(a, quoted)?;
            next.append(a, &field, quoted)?;
            allocation::push_in(a, done, core::mem::replace(cur, next))?;
        }
        Ok(())
    })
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

/// Parameters that are always set, so `set -u` never fires on them.
pub fn is_always_set(name: &str) -> bool {
    // `!` is deliberately ABSENT: it is unset until a background job runs.
    matches!(name, "?" | "#" | "$" | "-" | "0" | "@" | "*")
}

pub struct ListMode {
    pub star: bool,
    pub quoted: bool,
    pub splitting: bool,
    pub separator: Option<char>,
}
/// Whether a list operand is absent to `-`, `+`, `?` and `=`: no elements at
/// all, or with the colon, null. Null is `$@`'s rule here: unquoted and split,
/// no element or one empty one; otherwise an empty JOIN, which for `@` (joined
/// on a space) is again one empty element.
pub fn list_absent(
    ifs: &str,
    list: &[(usize, String)],
    colon: bool,
    star: bool,
    quoted: bool,
    splitting: bool,
) -> bool {
    if list.is_empty() {
        return true;
    }
    if !colon {
        return false;
    }
    let all_empty = list.iter().all(|(_, v)| v.is_empty());
    let one = list.len() == 1;
    if (!quoted && splitting) || !star {
        return one && all_empty;
    }
    all_empty && (one || ifs.is_empty())
}

/// A list's fields, by this shell's rules for `$@` and `$*` (see
/// `expand_param`): broken at elements wherever an unquoted one is split; one
/// field joined on IFS's first character for a quoted `*`; otherwise a field
/// per element, none at all for an empty list.
/// On refusal restore both the prefix and previously completed fields.
pub fn push_list(
    a: &impl Reservations,
    mode: ListMode,
    list: &[(usize, String)],
    done: &mut Vec<Field>,
    cur: &mut Field,
) -> Result<(), Error> {
    push_values(a, mode, list.iter().map(|(_, v)| v.as_str()), done, cur)
}

/// Expand borrowed parameters, including slices that start with the shell name.
/// A slice uses the joined or per-field form even when the result will split.
pub fn push_values<'a>(
    a: &impl Reservations,
    mode: ListMode,
    list: impl Iterator<Item = &'a str>,
    done: &mut Vec<Field>,
    cur: &mut Field,
) -> Result<(), Error> {
    append_fields(done, cur, |done, cur| append_list(a, mode, list, done, cur))
}

/// The first completed field owns the original prefix after a split.
fn append_fields(
    done: &mut Vec<Field>,
    cur: &mut Field,
    append: impl FnOnce(&mut Vec<Field>, &mut Field) -> Result<(), Error>,
) -> Result<(), Error> {
    let (fields, chars, cuts) = (done.len(), cur.chars.len(), cur.cuts.len());
    let result = append(done, cur);
    if result.is_err() {
        if let Some(prefix) = done.get_mut(fields) {
            core::mem::swap(cur, prefix);
        }
        done.truncate(fields);
        cur.chars.truncate(chars);
        cur.cuts.truncate(cuts);
    }
    result
}
fn append_list<'a>(
    a: &impl Reservations,
    mode: ListMode,
    list: impl Iterator<Item = &'a str>,
    done: &mut Vec<Field>,
    cur: &mut Field,
) -> Result<(), Error> {
    let ListMode {
        star,
        quoted,
        splitting,
        separator,
    } = mode;
    if !quoted && splitting {
        for (n, v) in list.enumerate() {
            if n > 0 {
                cur.brk(a)?;
            }
            cur.push_text(a, v, false, true)?;
        }
        return Ok(());
    }
    if star {
        if quoted {
            cur.quote(a)?;
        }
        let sep = separator;
        for (n, v) in list.enumerate() {
            if n > 0 {
                if let Some(c) = sep {
                    cur.push_text(a, c.encode_utf8(&mut [0; 4]), quoted, true)?;
                }
            }
            cur.push_text(a, v, quoted, true)?;
        }
        return Ok(());
    }
    let mut list = list.peekable();
    if quoted && list.peek().is_some() {
        cur.quote(a)?;
    }
    for (n, v) in list.enumerate() {
        if n > 0 {
            allocation::reserve_vec(a, done, 1)?;
            let next = core::mem::replace(cur, Field::opened(a, quoted)?);
            crate::allocation::push_in(a, done, next)?;
        }
        cur.push_text(a, v, quoted, true)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::allocation::Alloc;

    #[test]
    fn stars_join_borrowed_values_with_the_first_ifs_character() -> Result<(), Error> {
        let unbounded = Alloc::UNLIMITED;
        let render = |a: &Alloc| {
            let mut done = Vec::new();
            let mut cur = Field::opened(&unbounded, false)?;
            cur.push_text(&unbounded, "pre", false, false)?;
            let mode = ListMode {
                star: true,
                quoted: true,
                splitting: false,
                separator: Some('é'),
            };
            let result = push_values(
                a,
                mode,
                ["one", "", "three"].into_iter(),
                &mut done,
                &mut cur,
            );
            assert!(done.is_empty());
            let text = cur.chars().iter().map(|q| q.c).collect::<String>();
            if result.is_err() {
                assert_eq!(text, "pre");
                assert!(cur.cuts.is_empty());
            } else {
                assert_eq!(text, "preoneééthree");
                assert_eq!(cur.cuts, [(3, Cut::Quote)]);
            }
            result
        };
        assert!(matches!(
            (0..32).position(|n| render(&Alloc::new(n)).is_ok()),
            Some(1..)
        ));
        render(&unbounded)
    }

    #[test]
    fn nested_fields_restore_the_prefix_on_refusal() -> Result<(), Error> {
        let a = Alloc::UNLIMITED;
        let expand = |allowance: &Alloc| {
            let fields = ["a", "b", "c"].map(|s| {
                let mut f = Field::opened(&a, true)?;
                f.push_text(&a, s, true, false)?;
                Ok::<_, Error>(f)
            });
            let fields = fields.into_iter().collect::<Result<Vec<_>, _>>()?;
            let mut done = Vec::new();
            let mut cur = Field::opened(&a, true)?;
            cur.push_text(&a, "prefix", false, false)?;
            if let Err(e) = push_nested(allowance, fields, true, &mut done, &mut cur) {
                assert!(done.is_empty());
                assert_eq!(cur.cuts, [(0, Cut::Quote)]);
                assert_eq!(
                    cur.chars().iter().map(|q| q.c).collect::<String>(),
                    "prefix"
                );
                return Err(e);
            }
            done.push(cur);
            let prefix = QChar {
                c: '!',
                quoted: false,
                expanded: false,
            };
            let mut out = vec![prefix];
            if let Err(e) = join_fields(allowance, &done, || Some(':'), &mut out) {
                assert_eq!(out, [prefix]);
                return Err(e);
            }
            Ok(out)
        };
        let first = (0..32).position(|n| expand(&Alloc::new(n)).is_ok());
        assert!(matches!(first, Some(1..)));
        let joined = expand(&a)?;
        assert_eq!(
            joined.iter().map(|q| q.c).collect::<String>(),
            "!prefixa:b:c"
        );
        assert!(joined
            .iter()
            .filter(|q| q.c == ':')
            .all(|q| q.quoted && !q.expanded));
        Ok(())
    }

    #[test]
    fn list_growth_propagates_refusal_until_the_whole_list_fits() {
        let list = [(0, String::from("a")), (1, String::from("b"))];
        let expand = |a: &Alloc| {
            let mut done = Vec::new();
            let unlimited = Alloc::UNLIMITED;
            let mut cur = Field::opened(&unlimited, true)?;
            cur.push_text(&unlimited, "prefix", false, false)?;
            let result = push_list(
                a,
                ListMode {
                    star: false,
                    quoted: true,
                    splitting: true,
                    separator: None,
                },
                &list,
                &mut done,
                &mut cur,
            );
            if result.is_err() {
                assert_eq!(
                    cur.chars().iter().map(|ch| ch.c).collect::<String>(),
                    "prefix"
                );
                assert_eq!(cur.cuts, [(0, Cut::Quote)]);
                assert!(done.is_empty());
            }
            result?;
            Ok::<_, Error>((done.len(), cur.chars().len()))
        };
        let first = (0..32).position(|n| expand(&Alloc::new(n)).is_ok());
        assert!(matches!(first, Some(1..)));
        let a = Alloc::UNLIMITED;
        assert_eq!(expand(&a), Ok((1, 1)));
    }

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
