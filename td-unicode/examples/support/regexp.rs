//! Cold generator for ECMA-262 Unicode property escapes.
use super::{codepoint, field, invalid, records, scalar};
use std::{collections::BTreeMap, fmt::Write, io};
type Range = (u32, u32);
type Ranges = Vec<Range>;
type Sets = BTreeMap<String, Ranges>;
const ALL: Range = (0, 0x10ffff);
const BINARY: &[&str] = &[
    "ASCII_Hex_Digit",
    "Alphabetic",
    "Bidi_Control",
    "Bidi_Mirrored",
    "Case_Ignorable",
    "Cased",
    "Changes_When_Casefolded",
    "Changes_When_Casemapped",
    "Changes_When_Lowercased",
    "Changes_When_NFKC_Casefolded",
    "Changes_When_Titlecased",
    "Changes_When_Uppercased",
    "Dash",
    "Default_Ignorable_Code_Point",
    "Deprecated",
    "Diacritic",
    "Emoji",
    "Emoji_Component",
    "Emoji_Modifier",
    "Emoji_Modifier_Base",
    "Emoji_Presentation",
    "Extended_Pictographic",
    "Extender",
    "Grapheme_Base",
    "Grapheme_Extend",
    "Hex_Digit",
    "IDS_Binary_Operator",
    "IDS_Trinary_Operator",
    "ID_Continue",
    "ID_Start",
    "Ideographic",
    "Join_Control",
    "Logical_Order_Exception",
    "Lowercase",
    "Math",
    "Noncharacter_Code_Point",
    "Pattern_Syntax",
    "Pattern_White_Space",
    "Quotation_Mark",
    "Radical",
    "Regional_Indicator",
    "Sentence_Terminal",
    "Soft_Dotted",
    "Terminal_Punctuation",
    "Unified_Ideograph",
    "Uppercase",
    "Variation_Selector",
    "White_Space",
    "XID_Continue",
    "XID_Start",
];
const STRINGS: &[&str] = &[
    "Basic_Emoji",
    "Emoji_Keycap_Sequence",
    "RGI_Emoji_Modifier_Sequence",
    "RGI_Emoji_Flag_Sequence",
    "RGI_Emoji_Tag_Sequence",
    "RGI_Emoji_ZWJ_Sequence",
];

fn range(s: &str) -> io::Result<Range> {
    let (a, b) = s.split_once("..").unwrap_or((s, s));
    let (lo, hi) = (codepoint(a)?, codepoint(b)?);
    if lo > hi {
        return Err(invalid("reversed property range"));
    }
    Ok((lo, hi))
}
fn merge(mut ranges: Ranges) -> Ranges {
    ranges.sort_unstable();
    let mut out: Ranges = Vec::new();
    for (lo, hi) in ranges {
        if let Some((_, end)) = out.last_mut() {
            if *end + 1 >= lo {
                *end = hi.max(*end);
                continue;
            }
        }
        out.push((lo, hi));
    }
    out
}
fn subtract(base: &[Range], remove: &[Range]) -> Ranges {
    let mut out = Vec::new();
    for &(mut start, end) in base {
        let skip = remove.partition_point(|&(_, last)| last < start);
        for &(lo, hi) in remove.iter().skip(skip) {
            if lo > end {
                break;
            }
            if lo > start {
                out.push((start, lo - 1));
            }
            start = hi + 1;
        }
        if start <= end {
            out.push((start, end));
        }
    }
    out
}
fn add(sets: &mut Sets, name: &str, pair: Range) {
    sets.entry(name.to_owned()).or_default().push(pair);
}
#[derive(Default)]
struct Properties {
    // Key the range pool by content so aliases and identical sets share storage.
    keys: BTreeMap<Ranges, (u16, u16)>,
    ranges: Ranges,
    aliases: BTreeMap<String, (u16, u16, u8, u16)>,
    sequences: BTreeMap<Vec<u32>, u8>,
}
impl Properties {
    fn register(
        &mut self,
        names: impl IntoIterator<Item = String>,
        values: Ranges,
        mask: u8,
    ) -> io::Result<()> {
        let ranges = merge(values);
        let (start, end) = if let Some(&span) = self.keys.get(&ranges) {
            span
        } else {
            let start = u16::try_from(self.ranges.len()).map_err(io::Error::other)?;
            self.ranges.extend_from_slice(&ranges);
            let end = u16::try_from(self.ranges.len()).map_err(io::Error::other)?;
            self.keys.insert(ranges, (start, end));
            (start, end)
        };
        let mut lengths = 0u16;
        if mask != 0 {
            for (chars, &group) in &self.sequences {
                if mask & group != 0 {
                    lengths |= 1u16
                        .checked_shl(chars.len() as u32)
                        .ok_or_else(|| invalid("emoji too long"))?;
                }
            }
            if lengths == 0 {
                return Err(invalid("missing emoji sequences"));
            }
        }
        for name in names {
            let row = (start, end, mask, lengths);
            if self.aliases.insert(name, row).is_some_and(|old| old != row) {
                return Err(invalid("conflicting property aliases"));
            }
        }
        Ok(())
    }
    fn categories(&mut self, data: &str, aliases: &str) -> io::Result<()> {
        let mut sets = Sets::new();
        for fields in records(data) {
            let pair = range(field(&fields, 0)?)?;
            let name = field(&fields, 1)?;
            let group = name.get(..1).ok_or_else(|| invalid("empty category"))?;
            add(&mut sets, name, pair);
            add(&mut sets, group, pair);
            if matches!(name, "Ll" | "Lu" | "Lt") {
                add(&mut sets, "LC", pair);
            }
        }
        let unknown = sets
            .get("Cn")
            .ok_or_else(|| invalid("no unassigned category"))?;
        self.register(
            ["Assigned".into()],
            subtract(&[ALL], &merge(unknown.clone())),
            0,
        )?;
        for fields in records(aliases).filter(|row| row.first() == Some(&"gc")) {
            let key = field(&fields, 1)?;
            let values = sets
                .remove(key)
                .ok_or_else(|| invalid("unknown category"))?;
            let names = fields.iter().skip(1).flat_map(|name| {
                [
                    name.to_string(),
                    format!("gc={name}"),
                    format!("General_Category={name}"),
                ]
            });
            self.register(names, values, 0)?;
        }
        if !sets.is_empty() {
            return Err(invalid("missing category aliases"));
        }
        Ok(())
    }
    fn scripts(&mut self, data: &str, extensions: &str, aliases: &str) -> io::Result<()> {
        let mut sets = Sets::new();
        let mut assigned = Vec::new();
        for fields in records(data) {
            let pair = range(field(&fields, 0)?)?;
            add(&mut sets, field(&fields, 1)?, pair);
            assigned.push(pair);
        }
        sets.insert("Unknown".into(), subtract(&[ALL], &merge(assigned)));
        let mut extra = Sets::new();
        let mut explicit = Vec::new();
        for fields in records(extensions) {
            let pair = range(field(&fields, 0)?)?;
            explicit.push(pair);
            for short in field(&fields, 1)?.split_whitespace() {
                add(&mut extra, short, pair);
            }
        }
        let explicit = merge(explicit);
        for fields in records(aliases).filter(|row| row.first() == Some(&"sc")) {
            let short = field(&fields, 1)?;
            let long = field(&fields, 2)?;
            // Hrkt is an alias in PropertyValueAliases with no assigned characters.
            let values = match sets.remove(long) {
                Some(values) => values,
                None if short == "Hrkt" => Vec::new(),
                None => return Err(invalid("unknown script")),
            };
            let mut ext = subtract(&values, &explicit);
            ext.extend(extra.remove(short).unwrap_or_default());
            for (prefix, alias, rows) in
                [("Script", "sc", values), ("Script_Extensions", "scx", ext)]
            {
                let names = fields
                    .iter()
                    .skip(1)
                    .flat_map(|name| [format!("{prefix}={name}"), format!("{alias}={name}")]);
                self.register(names, rows, 0)?;
            }
        }
        if !sets.is_empty() || !extra.is_empty() {
            return Err(invalid("missing script aliases"));
        }
        Ok(())
    }
    fn binary(&mut self, inputs: &[&str], aliases: &str) -> io::Result<()> {
        self.register(["ASCII".into()], vec![(0, 127)], 0)?;
        self.register(["Any".into()], vec![ALL], 0)?;
        let mut sets = Sets::new();
        for &input in inputs {
            for fields in records(input) {
                let name = field(&fields, 1)?;
                if BINARY.contains(&name) {
                    add(&mut sets, name, range(field(&fields, 0)?)?);
                }
            }
        }
        for &long in BINARY {
            let names = records(aliases)
                .find(|row| row.get(1) == Some(&long))
                .ok_or_else(|| invalid("missing binary property alias"))?;
            let values = sets
                .remove(long)
                .ok_or_else(|| invalid("missing binary property"))?;
            // ECMA-262 names space and White_Space but excludes UCD's WSpace.
            self.register(
                names
                    .into_iter()
                    .filter(|&name| name != "WSpace")
                    .map(str::to_owned),
                values,
                0,
            )?;
        }
        Ok(())
    }
    fn emoji(&mut self, inputs: &[&str]) -> io::Result<()> {
        let mut basic = Vec::new();
        for &input in inputs {
            for fields in records(input) {
                let name = field(&fields, 1)?;
                let bit = STRINGS
                    .iter()
                    .position(|&key| key == name)
                    .ok_or_else(|| invalid("unknown emoji sequence property"))?;
                let seq = field(&fields, 0)?;
                if !seq.contains(' ') {
                    if name != "Basic_Emoji" {
                        return Err(invalid("unexpected single emoji"));
                    }
                    basic.push(range(seq)?);
                } else {
                    let chars = seq
                        .split_whitespace()
                        .map(scalar)
                        .collect::<io::Result<Vec<_>>>()?;
                    if !(2..=10).contains(&chars.len()) {
                        return Err(invalid("unexpected emoji sequence length"));
                    }
                    *self.sequences.entry(chars).or_default() |= 1 << bit;
                }
            }
        }
        for (bit, &name) in STRINGS.iter().enumerate() {
            self.register(
                [name.into()],
                if bit == 0 { basic.clone() } else { Vec::new() },
                1 << bit,
            )?;
        }
        self.register(["RGI_Emoji".into()], basic, (1 << STRINGS.len()) - 1)
    }
    fn render(self, out: &mut String) -> std::fmt::Result {
        writeln!(out, "pub static PROPERTY_RANGES: &[(u32, u32)] = &[")?;
        for (first, last) in self.ranges {
            writeln!(out, "    (0x{first:04X}, 0x{last:04X}),")?;
        }
        writeln!(
            out,
            "];\npub static PROPERTY_NAMES: &[(&str, u16, u16, u8, u16)] = &["
        )?;
        for (name, (start, end, group, lengths)) in self.aliases {
            writeln!(out, "    ({name:?}, {start}, {end}, {group}, {lengths}),")?;
        }
        writeln!(out, "];\npub static EMOJI_SEQUENCES: &[(u16, u8, u8)] = &[")?;
        let mut values = Vec::new();
        for (chars, mask) in self.sequences {
            writeln!(out, "    ({}, {}, {mask}),", values.len(), chars.len())?;
            values.extend(chars);
        }
        writeln!(out, "];\npub static EMOJI_VALUES: &[u32] = &[")?;
        super::render_values(out, values)
    }
}
pub(super) fn generate<'a>(
    out: &mut String,
    source: impl Fn(&'static str) -> io::Result<&'a str>,
) -> io::Result<()> {
    let mut props = Properties::default();
    let aliases = source("PropertyValueAliases.txt")?;
    props.categories(source("DerivedGeneralCategory.txt")?, aliases)?;
    props.scripts(
        source("Scripts.txt")?,
        source("ScriptExtensions.txt")?,
        aliases,
    )?;
    props.binary(
        &[
            source("DerivedBinaryProperties.txt")?,
            source("DerivedNormalizationProps.txt")?,
            source("DerivedCoreProperties.txt")?,
            source("PropList.txt")?,
            source("emoji-data.txt")?,
        ],
        source("PropertyAliases.txt")?,
    )?;
    props.emoji(&[
        source("emoji-sequences.txt")?,
        source("emoji-zwj-sequences.txt")?,
    ])?;
    if props.sequences.values().len() > usize::from(u16::MAX) / 10 {
        return Err(invalid("emoji data too long"));
    }
    props.render(out).map_err(io::Error::other)
}
