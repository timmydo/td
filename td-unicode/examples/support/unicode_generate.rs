#![forbid(unsafe_code)]
//! Deterministic cold generation from the approved corpus; no build script.
#[path = "unicode_inputs.rs"]
mod inputs;
#[path = "regexp.rs"]
mod regexp;
use std::{
    collections::{BTreeMap, BTreeSet},
    fmt::Write,
    io,
    path::Path,
};

#[derive(Debug, Default)]
struct Tables {
    decomposition: BTreeMap<u32, Vec<u32>>,
    classes: BTreeMap<u32, u8>,
    bidi: BTreeMap<u32, &'static str>,
    forms: BTreeMap<u32, [u16; 4]>,
    lowercase: BTreeMap<u32, u32>,
    compatibility: BTreeMap<u32, Vec<u32>>,
    uppercase: BTreeMap<u32, Vec<u32>>,
    lower_special: BTreeMap<u32, Vec<u32>>,
    folding: BTreeMap<u32, u32>,
    separators: Vec<(u32, u32)>,
    composition: BTreeMap<(u32, u32), u32>,
}

fn invalid(reason: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, reason)
}
fn codepoint(text: &str) -> io::Result<u32> {
    if !(4..=6).contains(&text.len())
        || !text
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'A'..=b'F').contains(&b))
    {
        return Err(invalid("expected uppercase hexadecimal code point"));
    }
    let value = u32::from_str_radix(text, 16).map_err(io::Error::other)?;
    if value > 0x10ffff {
        return Err(invalid("code point out of range"));
    }
    Ok(value)
}
fn scalar(text: &str) -> io::Result<u32> {
    let value = codepoint(text)?;
    char::from_u32(value).ok_or_else(|| invalid("surrogate scalar"))?;
    Ok(value)
}
fn field<'a>(fields: &[&'a str], index: usize) -> io::Result<&'a str> {
    fields
        .get(index)
        .copied()
        .ok_or_else(|| invalid("missing UnicodeData field"))
}
fn range_name(name: &str, ending: &str) -> Option<String> {
    name.strip_prefix('<')?
        .strip_suffix(ending)
        .map(str::to_owned)
}
fn properties<'a, 'b>(fields: &'a [&'b str]) -> io::Result<&'a [&'b str]> {
    fields
        .get(2..)
        .ok_or_else(|| invalid("missing range properties"))
}

const BIDI: &[&str] = &[
    "L", "R", "Al", "En", "Es", "Et", "An", "Cs", "Nsm", "Bn", "B", "S", "Ws", "On", "Lre", "Lro",
    "Rle", "Rlo", "Pdf", "Lri", "Rli", "Fsi", "Pdi",
];

impl Tables {
    fn render_text(&self, out: &mut String) -> io::Result<()> {
        writeln!(
            out,
            "#[derive(Clone, Copy, Debug, Eq, PartialEq)]\npub enum Bidi {{"
        )
        .map_err(io::Error::other)?;
        for kind in BIDI {
            writeln!(out, "    {kind},").map_err(io::Error::other)?;
        }
        writeln!(out, "}}\npub static BIDI: &[(u32, u32, Bidi)] = &[").map_err(io::Error::other)?;
        let mut values = self.bidi.iter().peekable();
        while let Some((&start, &kind)) = values.next() {
            let mut end = start;
            while values
                .next_if(|(&code, &next)| code == end + 1 && next == kind)
                .is_some()
            {
                end += 1;
            }
            writeln!(out, "    (0x{start:04X}, 0x{end:04X}, Bidi::{kind}),")
                .map_err(io::Error::other)?;
        }
        writeln!(out, "];\npub static ARABIC_FORMS: &[(u32, [u16; 4])] = &[")
            .map_err(io::Error::other)?;
        for (&code, &[i, f, s, m]) in &self.forms {
            writeln!(
                out,
                "    (0x{code:04X}, [0x{i:04X}, 0x{f:04X}, 0x{s:04X}, 0x{m:04X}]),"
            )
            .map_err(io::Error::other)?;
        }
        writeln!(out, "];").map_err(io::Error::other)
    }

    fn parse(data: &str, props: &str) -> io::Result<Self> {
        let mut tables = Self::default();
        let mut previous = None;
        let mut first: Option<(u32, String, Vec<&str>)> = None;
        for line in data.lines() {
            let fields: Vec<_> = line.split(';').collect();
            if fields.len() != 15 {
                return Err(invalid("UnicodeData must contain fifteen fields"));
            }
            let code = codepoint(field(&fields, 0)?)?;
            if previous.is_some_and(|p| code <= p) {
                return Err(invalid("UnicodeData code points must increase"));
            }
            previous = Some(code);
            let name = field(&fields, 1)?;
            let category = field(&fields, 2)?;
            let class = field(&fields, 3)?.parse::<u8>().map_err(io::Error::other)?;
            let bidi = field(&fields, 4)?;
            let mapping = field(&fields, 5)?;
            let upper = field(&fields, 12)?;
            let lower = field(&fields, 13)?;
            if let Some((start, base, saved)) = first.take() {
                if range_name(name, ", Last>").as_deref() != Some(&base)
                    || properties(&fields)? != saved
                    || start >= code
                {
                    return Err(invalid("mismatched UnicodeData First/Last range"));
                }
                if category == "Cs" {
                    if !matches!(
                        (start, code),
                        (0xd800, 0xdb7f) | (0xdb80, 0xdbff) | (0xdc00, 0xdfff)
                    ) {
                        return Err(invalid("unexpected surrogate range"));
                    }
                } else if (start..=code).contains(&0xd800) || (0xd800..=0xdfff).contains(&start) {
                    return Err(invalid("scalar range crosses surrogates"));
                }
                continue;
            }
            if let Some(base) = range_name(name, ", First>") {
                if class != 0
                    || !mapping.is_empty()
                    || !lower.is_empty()
                    || !upper.is_empty()
                    || category == "Zs"
                    || bidi != "L"
                {
                    return Err(invalid("range has unsupported nondefault table properties"));
                }
                first = Some((code, base, properties(&fields)?.to_vec()));
                continue;
            }
            if range_name(name, ", Last>").is_some() {
                return Err(invalid("unpaired UnicodeData Last record"));
            }
            char::from_u32(code).ok_or_else(|| invalid("surrogate outside First/Last range"))?;
            if category == "Cs" {
                return Err(invalid("scalar has surrogate category"));
            }
            if bidi != "L" {
                let kind = BIDI
                    .iter()
                    .copied()
                    .find(|v| v.eq_ignore_ascii_case(bidi))
                    .ok_or_else(|| invalid("unknown Bidi_Class"))?;
                tables.bidi.insert(code, kind);
            }
            if class != 0 {
                tables.classes.insert(code, class);
            }
            if category == "Zs" {
                tables.separators.push((code, code));
            }
            if !upper.is_empty() {
                tables.uppercase.insert(code, vec![scalar(upper)?]);
            }
            if !lower.is_empty() {
                tables.lowercase.insert(code, scalar(lower)?);
            }
            if !mapping.is_empty() {
                let mut parts = mapping.split_ascii_whitespace();
                let head = parts.next().ok_or_else(|| invalid("empty decomposition"))?;
                let compatibility = head.starts_with('<');
                if compatibility && (!head.ends_with('>') || head.len() < 3) {
                    return Err(invalid("malformed compatibility tag"));
                }
                let mut values = Vec::new();
                if !compatibility {
                    values.push(scalar(head)?);
                }
                for value in parts {
                    values.push(scalar(value)?);
                }
                if values.is_empty() || (!compatibility && values.len() > 2) {
                    return Err(invalid("invalid decomposition arity"));
                }
                if let [base] = values.as_slice() {
                    let tags = ["<isolated>", "<final>", "<initial>", "<medial>"];
                    if let Some(index) = tags.iter().position(|&tag| head == tag) {
                        let row = tables.forms.entry(*base).or_default();
                        let slot = row.get_mut(index).ok_or_else(|| invalid("bad form"))?;
                        if *slot != 0 {
                            return Err(invalid("duplicate Arabic presentation form"));
                        }
                        *slot = u16::try_from(code).map_err(io::Error::other)?;
                    }
                }
                if !compatibility {
                    tables.decomposition.insert(code, values);
                } else {
                    tables.compatibility.insert(code, values);
                }
            }
        }
        if first.is_some() {
            return Err(invalid("unterminated UnicodeData range"));
        }
        let excluded = exclusions(props)?;
        for (&code, mapping) in &tables.decomposition {
            if !excluded.contains(&code) {
                let (Some(&left), Some(&right)) = (mapping.first(), mapping.get(1)) else {
                    return Err(invalid(
                        "nonexcluded canonical mapping must have two scalars",
                    ));
                };
                if tables.classes.contains_key(&left) {
                    return Err(invalid("nonexcluded composition begins with nonstarter"));
                }
                if tables.composition.insert((left, right), code).is_some() {
                    return Err(invalid("duplicate canonical composition pair"));
                }
            }
        }
        tables.compatibility.extend(tables.decomposition.clone());
        tables.compatibility = expand_to(&tables.compatibility, 18)?;
        tables.decomposition = expand(&tables.decomposition)?;
        tables
            .compatibility
            .retain(|code, mapping| tables.decomposition.get(code) != Some(mapping));
        Ok(tables)
    }

    fn casing(&mut self, special: &str, folding: &str) -> io::Result<()> {
        let mut seen = BTreeSet::new();
        for fields in records(special) {
            let code = scalar(field(&fields, 0)?)?;
            match fields.as_slice() {
                [_, _, _, _, ""] => {}
                [_, _, _, _, condition, ""] if !condition.is_empty() => continue,
                _ => return Err(invalid("malformed SpecialCasing record")),
            }
            if !seen.insert(code) {
                return Err(invalid("duplicate unconditional SpecialCasing record"));
            }
            let mapping = |index| -> io::Result<Vec<u32>> {
                let result = field(&fields, index)?
                    .split_ascii_whitespace()
                    .map(scalar)
                    .collect::<io::Result<Vec<_>>>()?;
                if !(1..=3).contains(&result.len()) {
                    return Err(invalid("unexpected full case mapping length"));
                }
                Ok(result)
            };
            let lower = mapping(1)?;
            if lower.as_slice() != [self.lowercase.get(&code).copied().unwrap_or(code)] {
                self.lower_special.insert(code, lower);
            }
            let upper = mapping(3)?;
            if upper.as_slice() == [code] {
                self.uppercase.remove(&code);
            } else {
                self.uppercase.insert(code, upper);
            }
        }
        for fields in records(folding) {
            let [code, status, values, ""] = fields.as_slice() else {
                return Err(invalid("malformed CaseFolding record"));
            };
            let code = scalar(code)?;
            match *status {
                "C" | "S" => {}
                "T" | "F" => continue,
                _ => return Err(invalid("unknown CaseFolding status")),
            }
            if self.folding.insert(code, scalar(values)?).is_some() {
                return Err(invalid("duplicate simple folding"));
            }
        }
        Ok(())
    }
    fn render(&self, license: &str, core: &str, props: &str) -> io::Result<String> {
        let mut out = String::new();
        for line in license.lines() {
            if line.is_empty() {
                writeln!(out, "//").map_err(io::Error::other)?;
            } else {
                writeln!(out, "// {line}").map_err(io::Error::other)?;
            }
        }
        writeln!(
            out,
            "// Generated by examples/unicode_generate.rs from Unicode 17.0.0."
        )
        .map_err(io::Error::other)?;
        writeln!(
            out,
            "// Do not edit; UNICODE.md pins inputs and regeneration."
        )
        .map_err(io::Error::other)?;
        for (name, pool, rows) in [
            ("DECOMPOSITION", "DECOMPOSED", &self.decomposition),
            ("COMPATIBILITY", "COMPATIBLE", &self.compatibility),
            ("UPPERCASE", "UPPER", &self.uppercase),
        ] {
            render_sequences(&mut out, name, pool, rows)?;
        }
        let mut special = self.lower_special.iter();
        let Some((&code, lower)) = special.next() else {
            return Err(invalid("missing special lowercase"));
        };
        let [a, b] = lower.as_slice() else {
            return Err(invalid("expected a lowercase expansion pair"));
        };
        if special.next().is_some() {
            return Err(invalid("unexpected second special lowercase"));
        }
        writeln!(
            out,
            "pub const SPECIAL_LOWERCASE: (u32, u32, u32) = (0x{code:04X}, 0x{a:04X}, 0x{b:04X});"
        )
        .map_err(io::Error::other)?;
        self.render_text(&mut out)?;
        writeln!(out, "pub static CLASSES: &[(u32, u32, u8)] = &[").map_err(io::Error::other)?;
        let mut range: Option<(u32, u32, u8)> = None;
        for (&code, &class) in &self.classes {
            if let Some((_, end, old_class)) = range.as_mut() {
                if end.checked_add(1) == Some(code) && *old_class == class {
                    *end = code;
                    continue;
                }
            }
            if let Some((start, end, class)) = range {
                writeln!(out, "    (0x{start:04X}, 0x{end:04X}, {class}),")
                    .map_err(io::Error::other)?;
            }
            range = Some((code, code, class));
        }
        if let Some((start, end, class)) = range {
            writeln!(out, "    (0x{start:04X}, 0x{end:04X}, {class}),")
                .map_err(io::Error::other)?;
        }
        writeln!(out, "];\npub static COMPOSITION: &[(u32, u32, u32)] = &[")
            .map_err(io::Error::other)?;
        for (&(left, right), &code) in &self.composition {
            writeln!(out, "    (0x{left:04X}, 0x{right:04X}, 0x{code:04X}),")
                .map_err(io::Error::other)?;
        }
        writeln!(out, "];\npub static LOWERCASE: &[(u32, u32)] = &[").map_err(io::Error::other)?;
        for (&code, &lower) in &self.lowercase {
            writeln!(out, "    (0x{code:04X}, 0x{lower:04X}),").map_err(io::Error::other)?;
        }
        writeln!(out, "];").map_err(io::Error::other)?;
        writeln!(out, "pub static FOLDING: &[(u32, u32)] = &[").map_err(io::Error::other)?;
        for (&code, &fold) in &self.folding {
            writeln!(out, "    (0x{code:04X}, 0x{fold:04X}),").map_err(io::Error::other)?;
        }
        writeln!(out, "];").map_err(io::Error::other)?;
        let inverse = self.folding.iter().map(|(&code, &fold)| (fold, code));
        let legacy = self.uppercase.iter().filter_map(|(&code, upper)| {
            let [mapped] = upper.as_slice() else {
                return None;
            };
            (code <= 0xffff && *mapped <= 0xffff && (code < 128 || *mapped >= 128))
                .then_some((*mapped, code))
        });
        for (name, mut rows) in [
            ("UNFOLD", inverse.collect::<Vec<_>>()),
            ("UNUPPER", legacy.collect::<Vec<_>>()),
        ] {
            rows.sort_unstable();
            writeln!(out, "pub static {name}: &[(u32, u32)] = &[").map_err(io::Error::other)?;
            for (mapped, code) in rows {
                writeln!(out, "    (0x{mapped:04X}, 0x{code:04X}),").map_err(io::Error::other)?;
            }
            writeln!(out, "];").map_err(io::Error::other)?;
        }
        for (name, spans) in [
            ("ID_START", ranges(core, "ID_Start")?),
            ("ID_CONTINUE", ranges(core, "ID_Continue")?),
            ("CASED", ranges(core, "Cased")?),
            ("CASE_IGNORABLE", ranges(core, "Case_Ignorable")?),
            ("WHITE_SPACE", ranges(props, "White_Space")?),
            ("SEPARATORS", self.separators.clone()),
        ] {
            writeln!(out, "pub static {name}: &[(u32, u32)] = &[").map_err(io::Error::other)?;
            for (first, last) in spans {
                writeln!(out, "    (0x{first:04X}, 0x{last:04X}),").map_err(io::Error::other)?;
            }
            writeln!(out, "];").map_err(io::Error::other)?;
        }
        Ok(out)
    }
}

fn render_sequences(
    out: &mut String,
    name: &str,
    pool: &str,
    rows: &BTreeMap<u32, Vec<u32>>,
) -> io::Result<()> {
    writeln!(out, "\npub static {name}: &[(u32, u16, u8)] = &[").map_err(io::Error::other)?;
    let mut values = Vec::new();
    for (&code, mapping) in rows {
        let offset = u16::try_from(values.len()).map_err(io::Error::other)?;
        let len = u8::try_from(mapping.len()).map_err(io::Error::other)?;
        writeln!(out, "    (0x{code:04X}, {offset}, {len}),").map_err(io::Error::other)?;
        values.extend_from_slice(mapping);
    }
    u16::try_from(values.len()).map_err(io::Error::other)?;
    writeln!(out, "];\npub static {pool}: &[u32] = &[").map_err(io::Error::other)?;
    render_values(out, values).map_err(io::Error::other)
}
fn render_values(out: &mut String, values: Vec<u32>) -> std::fmt::Result {
    // Fixed numeric tokens packed to the repository's default 100 columns.
    let mut line = String::from("    ");
    for code in values {
        let token = format!("0x{code:06X},");
        if line.len() > 4 && line.len() + 1 + token.len() > 100 {
            writeln!(out, "{line}")?;
            line.clear();
            line.push_str("    ");
        }
        if line.len() > 4 {
            line.push(' ');
        }
        line.push_str(&token);
    }
    if line.len() > 4 {
        writeln!(out, "{line}")?;
    }

    writeln!(out, "];")
}

fn records(text: &str) -> impl Iterator<Item = Vec<&str>> {
    text.lines()
        .map(|line| line.split('#').next().unwrap_or_default().trim())
        .filter(|s| !s.is_empty())
        .map(|line| line.split(';').map(str::trim).collect())
}

fn exclusions(text: &str) -> io::Result<BTreeSet<u32>> {
    Ok(ranges(text, "Full_Composition_Exclusion")?
        .into_iter()
        .flat_map(|(start, end)| start..=end)
        .collect())
}

fn ranges(text: &str, property: &str) -> io::Result<Vec<(u32, u32)>> {
    let mut result: Vec<(u32, u32)> = Vec::new();
    for fields in records(text) {
        if fields.get(1) != Some(&property) {
            continue;
        }
        if fields.len() != 2 {
            return Err(invalid("invalid Unicode property record"));
        }
        let span = field(&fields, 0)?;
        let (start, end) = if let Some((start, end)) = span.split_once("..") {
            (scalar(start)?, scalar(end)?)
        } else {
            let value = scalar(span)?;
            (value, value)
        };
        if start > end
            || result.last().is_some_and(|&(_, end)| start <= end)
            || (start..=end).contains(&0xd800)
        {
            return Err(invalid("unsorted, overlapping or invalid property range"));
        }
        if let Some((_, last)) = result.last_mut() {
            if *last + 1 == start {
                *last = end;
                continue;
            }
        }
        result.push((start, end));
    }
    Ok(result)
}

fn expand(raw: &BTreeMap<u32, Vec<u32>>) -> io::Result<BTreeMap<u32, Vec<u32>>> {
    expand_to(raw, 4)
}
fn expand_to(raw: &BTreeMap<u32, Vec<u32>>, limit: usize) -> io::Result<BTreeMap<u32, Vec<u32>>> {
    let mut done: BTreeMap<u32, Vec<u32>> = BTreeMap::new();
    let mut active = BTreeSet::new();
    for &root in raw.keys() {
        let mut stack = vec![(root, false)];
        while let Some((code, finish)) = stack.pop() {
            if done.contains_key(&code) {
                continue;
            }
            let mapping = raw
                .get(&code)
                .ok_or_else(|| invalid("missing decomposition node"))?;
            if finish {
                let mut flattened = Vec::new();
                for child in mapping {
                    if let Some(expanded) = done.get(child) {
                        flattened.extend_from_slice(expanded);
                    } else if raw.contains_key(child) {
                        return Err(invalid("unfinished decomposition dependency"));
                    } else if (0xac00..=0xd7a3).contains(child) {
                        let index = child - 0xac00;
                        flattened.push(0x1100 + index / 588);
                        flattened.push(0x1161 + (index % 588) / 28);
                        if index % 28 != 0 {
                            flattened.push(0x11a7 + index % 28);
                        }
                    } else {
                        flattened.push(*child);
                    }
                    if flattened.len() > limit {
                        return Err(invalid("decomposition exceeds fixed bound"));
                    }
                }
                active.remove(&code);
                done.insert(code, flattened);
            } else {
                if !active.insert(code) {
                    return Err(invalid("cyclic decomposition"));
                }
                stack.push((code, true));
                for &child in mapping.iter().rev() {
                    if raw.contains_key(&child) && !done.contains_key(&child) {
                        stack.push((child, false));
                    }
                }
            }
        }
    }
    Ok(done)
}

fn line_classes(out: &mut String, data: &str) -> io::Result<()> {
    let mut transitions = Vec::<(u32, &str)>::new();
    let mut at = 0;
    let mut emit = |start, kind| {
        if transitions
            .last()
            .is_none_or(|&(_, previous)| previous != kind)
        {
            transitions.push((start, kind));
        }
    };
    for row in data.lines() {
        let fields = row.split('#').next().unwrap_or_default().trim();
        if fields.is_empty() {
            continue;
        }
        let (range, kind) = fields
            .split_once(';')
            .ok_or_else(|| invalid("missing Line_Break"))?;
        let kind = kind.trim();
        if !(2..=3).contains(&kind.len())
            || !kind
                .bytes()
                .all(|v| v.is_ascii_uppercase() || v.is_ascii_digit())
        {
            return Err(invalid("bad Line_Break alias"));
        }
        let range = range.trim();
        let (low, high) = range.split_once("..").unwrap_or((range, range));
        let (low, high) = (codepoint(low)?, codepoint(high)?);
        if low < at || high < low {
            return Err(invalid("out of order Line_Break"));
        }
        if low > at {
            emit(at, "XX");
        }
        emit(low, kind);
        at = high + 1;
    }
    if at <= 0x10ffff {
        emit(at, "XX");
    }
    let classes = transitions
        .iter()
        .map(|&(_, kind)| kind)
        .collect::<BTreeSet<_>>();
    let name = |kind: &str| {
        let mut alias = kind.to_owned();
        if let Some(tail) = alias.get_mut(1..) {
            tail.make_ascii_lowercase();
        }
        alias
    };
    writeln!(
        out,
        "#[derive(Clone, Copy, Debug, Eq, PartialEq)]\npub enum LineBreak {{"
    )
    .map_err(io::Error::other)?;
    for kind in classes {
        writeln!(out, "    {},", name(kind)).map_err(io::Error::other)?;
    }
    writeln!(out, "}}\npub static LINE_BREAK: &[(u32, LineBreak)] = &[")
        .map_err(io::Error::other)?;
    for (start, kind) in transitions {
        writeln!(out, "    (0x{start:04X}, LineBreak::{}),", name(kind))
            .map_err(io::Error::other)?;
    }
    writeln!(out, "];").map_err(io::Error::other)?;
    Ok(())
}

pub fn generate(directory: &Path) -> io::Result<String> {
    let inputs = inputs::load(directory)?;
    let source = |name| {
        inputs
            .iter()
            .find(|input| input.pin.name == name)
            .map(|input| input.text.as_str())
            .ok_or_else(|| invalid("missing approved input"))
    };
    let mut tables = Tables::parse(
        source("UnicodeData.txt")?,
        source("DerivedNormalizationProps.txt")?,
    )?;
    if tables
        .classes
        .values()
        .copied()
        .collect::<BTreeSet<_>>()
        .len()
        != 55
    {
        return Err(invalid(
            "Unicode 17 must contain 55 nonzero combining classes",
        ));
    }
    tables.casing(source("SpecialCasing.txt")?, source("CaseFolding.txt")?)?;
    let mut out = tables.render(
        source("license.txt")?,
        source("DerivedCoreProperties.txt")?,
        source("PropList.txt")?,
    )?;
    regexp::generate(&mut out, source)?;
    line_classes(&mut out, source("LineBreak.txt")?)?;
    Ok(out)
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::panic, clippy::indexing_slicing)]
    use super::*;
    fn row(
        code: &str,
        name: &str,
        category: &str,
        class: &str,
        mapping: &str,
        lower: &str,
    ) -> String {
        [
            code, name, category, class, "L", mapping, "", "", "", "N", "", "", "", lower, "",
        ]
        .join(";")
            + "\n"
    }
    #[test]
    fn scalar_records_select_canonical_pairs_and_simple_lowercase() {
        let data = row("0041", "CAPITAL A", "Lu", "0", "", "0061")
            + &row("00A0", "SPACE", "Zs", "0", "<noBreak> 0020", "")
            + &row("00C0", "A GRAVE", "Lu", "0", "0041 0300", "00E0")
            + &row("00C5", "A RING", "Lu", "0", "0041 030A", "00E5")
            + &row("01FA", "A RING ACUTE", "Lu", "0", "00C5 0301", "01FB")
            + &row("0300", "GRAVE", "Mn", "230", "", "")
            + &row("0340", "GRAVE TONE", "Mn", "230", "0300", "")
            + &row("212B", "ANGSTROM", "Lu", "0", "00C5", "00E5");
        let table = Tables::parse(
            &data,
            "0340 ; Full_Composition_Exclusion\n212B ; Full_Composition_Exclusion\n",
        )
        .unwrap();
        assert_eq!(table.lowercase.get(&0x41), Some(&0x61));
        assert!(!table.decomposition.contains_key(&0xa0));
        assert_eq!(
            table.decomposition.get(&0x1fa).unwrap(),
            &[0x41, 0x30a, 0x301]
        );
        assert_eq!(table.decomposition.get(&0x212b).unwrap(), &[0x41, 0x30a]);
        assert_eq!(table.composition.len(), 3);
        assert_eq!(table.composition.get(&(0xc5, 0x301)), Some(&0x1fa));
        assert!(!table
            .composition
            .values()
            .any(|c| *c == 0x340 || *c == 0x212b));
        assert_eq!(table.classes.get(&0x300), Some(&230));
        assert!(Tables::parse(&data, "").is_err());
    }
    #[test]
    fn malformed_records_ranges_and_exclusions_refuse() {
        let single = row("0041", "A", "Lu", "0", "", "");
        let valid_range = row("3400", "<CJK, First>", "Lo", "0", "", "")
            + &row("4DBF", "<CJK, Last>", "Lo", "0", "", "");
        let surrogate = row("D800", "<High, First>", "Cs", "0", "", "")
            + &row("DB7F", "<High, Last>", "Cs", "0", "", "");
        assert!(Tables::parse(&(valid_range.clone() + &surrogate), "").is_ok());
        for bad in [
            "0041;A".to_owned(),
            single.clone() + &single,
            row("004G", "A", "Lu", "0", "", ""),
            row("110000", "A", "Lu", "0", "", ""),
            row("D800", "A", "Cs", "0", "", ""),
            row("0041", "A", "Cs", "0", "", ""),
            row("0041", "A", "Lu", "256", "", ""),
            row("0041", "A", "Lu", "0", "", "D800"),
            row("0041", "A", "Lu", "0", "D800", ""),
            row("0041", "A", "Lu", "0", "0042 0043 0044", ""),
            row("0041", "A", "Lu", "0", "<bad 0042", ""),
            row("0041", "A", "Lu", "0", "<wide>", ""),
            row("3400", "<CJK, First>", "Lo", "0", "", ""),
            row("4DBF", "<CJK, Last>", "Lo", "0", "", ""),
            valid_range.replace("CJK, Last", "Other, Last"),
            valid_range.replace(";Lo;0;", ";Lo;1;"),
            surrogate.replace("DB7F", "DBFF"),
            surrogate.replace(";Cs;", ";Lo;"),
        ] {
            assert!(Tables::parse(&bad, "").is_err(), "accepted {bad:?}");
        }
        for last in [
            row("4DBF", "<CJK, Last>", "Lo", "1", "", ""),
            row("4DBF", "<CJK, Last>", "Lo", "0", "0041", ""),
            row("4DBF", "<CJK, Last>", "Lo", "0", "", "0061"),
        ] {
            let mismatched = row("3400", "<CJK, First>", "Lo", "0", "", "") + &last;
            assert!(Tables::parse(&mismatched, "").is_err());
        }
        for bad in [
            "0341..0340 ; Full_Composition_Exclusion",
            "0340 ; Full_Composition_Exclusion\n0340 ; Full_Composition_Exclusion",
            "0340 ; Full_Composition_Exclusion ; extra",
            "D800 ; Full_Composition_Exclusion",
            "D7FF..E000 ; Full_Composition_Exclusion",
        ] {
            assert!(exclusions(bad).is_err(), "accepted {bad}");
        }
        assert_eq!(
            exclusions("# comment\n0340..0341 ; Full_Composition_Exclusion # Mn\n0342 ; Other\n")
                .unwrap(),
            BTreeSet::from([0x340, 0x341])
        );
        let duplicate = row("00C0", "A", "Lu", "0", "0041 0300", "")
            + &row("00C1", "B", "Lu", "0", "0041 0300", "");
        assert!(Tables::parse(&duplicate, "").is_err());
    }
    #[test]
    fn extra_property_and_case_records_are_bounded() {
        let mut t = Tables::default();
        let dotted = "0130;0069 0307;0130;0130;\n";
        t.casing(dotted, "0041;C;0061;\n00DF;F;0073 0073;").unwrap();
        assert_eq!(t.lower_special.get(&0x130).unwrap(), &[0x69, 0x307]);
        assert!(!t.uppercase.contains_key(&0x130));
        assert_eq!(t.folding, BTreeMap::from([(0x41, 0x61)]));
        for bad in [
            dotted.repeat(2),
            "0041;0041;0041;0041".to_string(),
            "0041;0041;0041;0041;tr;extra".to_string(),
            "0041;0041;0041;0041 0042 0043 0044;".to_string(),
        ] {
            assert!(Tables::default().casing(&bad, "").is_err());
        }
        for bad in [
            "0041;C;0061",
            "0041;X;0061;",
            "0041;S;0041 0042;",
            "0041;S;0041;\n0041;C;0061;",
        ] {
            assert!(Tables::default().casing("", bad).is_err());
        }
        assert_eq!(
            ranges("0041;Cased\n0042..0044;Cased", "Cased").unwrap(),
            [(0x41, 0x44)]
        );
        assert!(ranges("D7FF..E000;Cased", "Cased").is_err());
        let range = row("3400", "<CJK, First>", "Lo", "0", "", "")
            + &row("4DBF", "<CJK, Last>", "Lo", "0", "", "");
        assert!(Tables::parse(&range.replace(";Lo;", ";Zs;"), "").is_err());
        assert!(Tables::parse(&range.replace(";N;;;;;", ";N;;;0041;;"), "").is_err());
        assert!(expand_to(&BTreeMap::from([(0x1000, vec![0x41; 19])]), 18).is_err());
    }

    #[test]
    fn expansion_is_iterative_bounded_and_rejects_cycles() {
        let nested = BTreeMap::from([(0x1000, vec![0x1001, 0x1001]), (0x1001, vec![0x41, 0x301])]);
        assert_eq!(
            expand(&nested).unwrap().get(&0x1000).unwrap(),
            &[0x41, 0x301, 0x41, 0x301]
        );
        assert!(expand(&BTreeMap::from([(0x1000, vec![0x1000])])).is_err());
        assert!(expand(&BTreeMap::from([
            (0x1000, vec![0x1001]),
            (0x1001, vec![0x1000])
        ]))
        .is_err());
        let mut over = nested;
        over.insert(0x1002, vec![0x1000, 0x41]);
        assert!(expand(&over).is_err());
        let mut chain = BTreeMap::new();
        for code in 0x1000..0x1800 {
            chain.insert(code, vec![code + 1]);
        }
        assert_eq!(expand(&chain).unwrap().get(&0x1000).unwrap(), &[0x1800]);
        assert_eq!(
            expand(&BTreeMap::from([(0x1000, vec![0xac01])]))
                .unwrap()
                .get(&0x1000)
                .unwrap(),
            &[0x1100, 0x1161, 0x11a8]
        );
    }
}
