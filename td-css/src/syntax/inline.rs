//! Ordered specified declarations for a style attribute. The cascade
//! still consumes the attribute through the ordinary syntax entry point.
use super::*;

struct Entry {
    declaration: Declaration,
    // Only the initial sort needs the source position. Keep this slot
    // to avoid recopying all declarations into a second owner.
    order: usize,
}

/// One winning declaration per supported name. Shorthands stay named.
pub struct InlineStyle {
    entries: BudgetVec<Entry>,
}

fn accepted(d: &Declaration, memory: &Budget) -> Result<bool, Error> {
    if crate::variables::is_name(d.name()) {
        return Ok(crate::variables::parse(d, memory)?.is_some());
    }
    Ok(!crate::values::parse_declaration(d, None, memory)?.is_empty())
}

fn key(name: &str, memory: &Budget) -> Result<Text, Error> {
    if name.starts_with("--") {
        text(memory, name)
    } else {
        lower_text(memory, crate::values::canonical(name))
    }
}

impl InlineStyle {
    /// Matches supported lowercase property names or custom properties.
    pub fn supports(name: &str) -> bool {
        name.len() <= MAX_TOKEN_BYTES
            && !name.contains('\0')
            && (crate::variables::is_name(name)
                || (!name.bytes().any(|b| b.is_ascii_uppercase())
                    && crate::values::supported(name)))
    }
    pub fn parse(input: &str, memory: &Budget) -> Result<Self, Error> {
        let declarations = parse_declarations_with_budget(input, memory)?.into_inner();
        let mut entries = BudgetVec::new(memory)?;
        for (order, mut declaration) in declarations.into_iter().enumerate() {
            if accepted(&declaration, memory)? {
                declaration.name = key(declaration.name(), memory)?;
                entries.try_push(Entry { declaration, order })?;
            }
        }
        // Choose the last important entry, else the last normal entry,
        // in one sort even for many distinct custom properties.
        entries.sort_unstable_by(|a, b| {
            a.declaration
                .name
                .cmp(&b.declaration.name)
                .then_with(|| b.declaration.important.cmp(&a.declaration.important))
                .then_with(|| b.order.cmp(&a.order))
        });
        let mut previous = None;
        let mut kept = 0;
        for entry in entries.iter_mut() {
            if previous == Some(entry.declaration.name()) {
                entry.order = usize::MAX;
            } else {
                previous = Some(entry.declaration.name());
                kept += 1;
            }
        }
        entries.sort_unstable_by_key(|e| e.order);
        entries.truncate(kept);
        Ok(Self { entries })
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn item(&self, index: usize) -> Option<&Declaration> {
        self.entries.get(index).map(|e| &e.declaration)
    }

    fn index(&self, name: &str) -> Option<usize> {
        let name = crate::values::canonical(name);
        self.entries.iter().position(|e| {
            if name.starts_with("--") {
                e.declaration.name() == name
            } else {
                e.declaration.name().eq_ignore_ascii_case(name)
            }
        })
    }

    pub fn get(&self, name: &str) -> Option<&Declaration> {
        self.item(self.index(name)?)
    }

    pub fn remove(&mut self, name: &str) -> Option<Declaration> {
        let at = self.index(name)?;
        self.entries.remove(at).map(|e| e.declaration)
    }

    /// Set one property. Parsing a component list prevents a second
    /// declaration or an embedded !important from entering the attribute.
    pub fn set(&mut self, name: &str, input: &str, important: bool) -> Result<bool, Error> {
        if name.len() > MAX_TOKEN_BYTES || name.contains('\0') {
            return Ok(false);
        }
        if input.is_empty() {
            return Ok(self.remove(name).is_some());
        }
        // Every supported ordinary property fits this fixed buffer.
        // Unknown names should not consume the caller's heap budget.
        if !crate::variables::is_name(name) {
            let Some(mut lower) = td_alloc::SmallText::<64>::copy(name) else {
                return Ok(false);
            };
            lower.make_ascii_lowercase();
            if !Self::supports(lower.as_str()) {
                return Ok(false);
            }
        }
        let memory = self.entries.budget();
        let canonical = key(name, memory)?;
        let parsed = components(input, memory, Bom::Keep)?;
        if parsed.errors() != 0 {
            return Ok(false);
        }
        let declaration = Declaration {
            name: canonical,
            value: copy_components(trim(parsed.value()), memory)?,
            important,
        };
        if !accepted(&declaration, memory)? {
            return Ok(false);
        }
        if let Some(at) = self.index(name) {
            let entry = self.entries.get_mut(at).ok_or(Error::InvalidContext)?;
            if entry.declaration == declaration {
                return Ok(false);
            }
            entry.declaration = declaration;
        } else {
            if self.len() == MAX_DECLARATIONS {
                return Err(Error::Limit("MAX_DECLARATIONS"));
            }
            self.entries.try_push(Entry {
                declaration,
                order: 0,
            })?;
        }
        Ok(true)
    }

    /// Serialize the list into a caller's buffer, replacing its contents.
    pub fn write(&self, out: &mut BudgetString) -> Result<(), Error> {
        out.clear();
        let mut w = Writer(out);
        for (i, e) in self.entries.iter().enumerate() {
            if i != 0 {
                w.emit(" ")?;
            }
            let d = &e.declaration;
            w.ident(d.name(), true)?;
            w.emit(": ")?;
            w.components(d.value())?;
            if d.important {
                w.emit(if d.value().is_empty() {
                    "!important"
                } else {
                    " !important"
                })?;
            }
            w.emit(";")?;
        }
        // Spaces and closing delimiters introduced by serialization
        // also count toward the next reader's token limit.
        let mut scan = lexer(out.as_str(), self.entries.budget(), Bom::Keep)?;
        let mut count = 0;
        while scan.token()?.is_some() {
            if count == MAX_TOKENS {
                return Err(Error::Limit("MAX_TOKENS"));
            }
            count += 1;
        }
        Ok(())
    }
}

impl Declaration {
    pub fn write_value(&self, out: &mut BudgetString) -> Result<(), Error> {
        out.clear();
        Writer(out).components(self.value())
    }
}

// CSS Syntax §9. A comment preserves a boundary where concatenation
// could instead produce a single token, even in a custom property.
fn separate(previous: &Component, next: &Component) -> bool {
    use Token::*;
    let Component::Token(p) = previous else {
        return false;
    };
    let name = matches!(
        next,
        Component::Function { .. } | Component::Token(Ident(_) | Url(_) | Cdc)
    );
    let number = matches!(
        next,
        Component::Token(Number(_) | Percentage(_) | Dimension(..))
    );
    let minus = next.delim('-');
    match p {
        Ident(s) if s.as_str() == "--" && next.delim('>') => true,
        Whitespace if next.whitespace() => true,
        Ident(_) if matches!(next, Component::Block { kind: '(', .. }) => true,
        Ident(_) | Hash { .. } | AtKeyword(_) | Dimension(..) | Delim('#' | '-') => {
            name || minus || number
        }
        Number(_) => name || number || next.delim('%'),
        Delim('@') => name || minus,
        Delim('.' | '+') => number,
        Delim('/') => next.delim('*'),
        Delim('<') => next.delim('!'),
        _ => false,
    }
}

struct Writer<'a>(&'a mut BudgetString);

impl Writer<'_> {
    fn emit(&mut self, s: &str) -> Result<(), Error> {
        if s.len() > MAX_INPUT_BYTES.saturating_sub(self.0.len()) {
            return Err(Error::Limit("MAX_INPUT_BYTES"));
        }
        self.0.try_push_str(s)?;
        Ok(())
    }
    fn scalar(&mut self, c: char) -> Result<(), Error> {
        self.emit(c.encode_utf8(&mut [0; 4]))
    }
    fn hex(&mut self, c: char) -> Result<(), Error> {
        self.emit("\\")?;
        let n = c as u32;
        if n >= 16 {
            self.scalar(char::from_digit(n / 16, 16).ok_or(Error::InvalidContext)?)?;
        }
        self.scalar(char::from_digit(n % 16, 16).ok_or(Error::InvalidContext)?)?;
        self.emit(" ")
    }
    fn ident(&mut self, s: &str, initial: bool) -> Result<(), Error> {
        for (at, c) in s.char_indices() {
            if c.is_ascii_control()
                || (initial && c.is_ascii_digit() && (at == 0 || (at == 1 && s.starts_with('-'))))
            {
                self.hex(c)?;
            } else {
                if !name_char(c) || (initial && s == "-") {
                    self.emit("\\")?;
                }
                self.scalar(c)?;
            }
        }
        Ok(())
    }
    fn quoted(&mut self, s: &str, url: bool) -> Result<(), Error> {
        self.emit(if url { "url(" } else { "\"" })?;
        for c in s.chars() {
            if c.is_ascii_control() {
                self.hex(c)?;
            } else {
                if matches!(c, '"' | '\\') || (url && matches!(c, ' ' | '\'' | '(' | ')')) {
                    self.emit("\\")?;
                }
                self.scalar(c)?;
            }
        }
        self.emit(if url { ")" } else { "\"" })
    }
    fn components(&mut self, values: &[Component]) -> Result<(), Error> {
        let mut previous = None;
        for part in values {
            if previous.is_some_and(|p| separate(p, part)) {
                self.emit("/**/")?;
            }
            match part {
                Component::Block { kind, values } => {
                    self.scalar(*kind)?;
                    self.components(values)?;
                    self.scalar(match kind {
                        '(' => ')',
                        '[' => ']',
                        _ => '}',
                    })?;
                }
                Component::Function { name, values } => {
                    self.ident(name, true)?;
                    self.emit("(")?;
                    self.components(values)?;
                    self.emit(")")?;
                }
                Component::Token(token) => self.token(token)?,
            }
            previous = Some(part);
        }
        Ok(())
    }
    fn token(&mut self, t: &Token) -> Result<(), Error> {
        use Token::*;
        match t {
            Ident(s) => self.ident(s, true),
            AtKeyword(s) => {
                self.emit("@")?;
                self.ident(s, true)
            }
            Hash { value, id } => {
                self.emit("#")?;
                self.ident(value, *id)
            }
            Number(n) => self.emit(&n.representation),
            Percentage(n) => {
                self.emit(&n.representation)?;
                self.emit("%")
            }
            Dimension(n, s) => {
                self.emit(&n.representation)?;
                // A unit starting with e or E followed by a signed or
                // unsigned integer would extend the number's exponent.
                if let Some(rest) = s.strip_prefix(['e', 'E']) {
                    if rest
                        .strip_prefix(['+', '-'])
                        .unwrap_or(rest)
                        .starts_with(|ch: char| ch.is_ascii_digit())
                    {
                        self.hex(s.chars().next().ok_or(Error::InvalidContext)?)?;
                        return self.ident(rest, false);
                    }
                }
                self.ident(s, true)
            }
            Token::String(s) => self.quoted(s, false),
            Url(s) => self.quoted(s, true),
            Whitespace => self.emit(" "),
            Cdo => self.emit("<!--"),
            Cdc => self.emit("-->"),
            Delim('\\') => self.emit("\\\n"),
            Delim(c) => self.scalar(*c),
            _ => Err(Error::InvalidContext),
        }
    }
}
