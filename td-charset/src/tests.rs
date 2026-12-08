#![allow(clippy::unwrap_used, clippy::indexing_slicing)]
use super::*;

static UNLIMITED: td_alloc::Alloc = td_alloc::Alloc::UNLIMITED;

fn check(encoding: Encoding, bytes: &[u8], expected: &str, errors: bool) {
    assert_eq!(
        decode(&UNLIMITED, encoding, bytes, expected.len()).unwrap(),
        Text {
            text: expected.into(),
            had_errors: errors
        }
    );
    for split in 0..=bytes.len() {
        let mut decoder = Decoder::new(encoding);
        let mut text = String::new();
        let mut had_errors = false;
        for part in [&bytes[..split], &bytes[split..]] {
            for byte in part {
                let batch = decoder.push(*byte).unwrap();
                text.extend(batch.chars());
                had_errors |= batch.had_errors;
            }
        }
        let batch = decoder.finish();
        text.extend(batch.chars());
        had_errors |= batch.had_errors;
        assert_eq!((text.as_str(), had_errors), (expected, errors));
        assert_eq!(decoder.finish().chars().count(), 0);
        assert_eq!(decoder.push(0), Err(Finished));
    }
}
#[test]
fn labels_and_aliases() {
    for (label, encoding) in labels::LABELS {
        assert_eq!(Encoding::for_label(label), Some(*encoding));
        assert_eq!(
            Encoding::for_label(encoding.name().as_bytes()),
            Some(*encoding)
        );
    }
    assert_eq!(
        Encoding::for_label(b" \tISO-8859-1\r\n"),
        Some(Encoding::Windows1252)
    );
    assert_eq!(Encoding::for_label(b"ascii"), Some(Encoding::Windows1252));
    assert_eq!(
        Encoding::for_label(b"iso-8859-9"),
        Some(Encoding::Windows1254)
    );
    assert_eq!(
        Encoding::for_label(b"iso-8859-11"),
        Some(Encoding::Windows874)
    );
    for label in [
        b"\x0butf8".as_slice(),
        b"utf-7",
        b"iso-8859-12",
        b"utf8\0",
        b"",
    ] {
        assert_eq!(Encoding::for_label(label), None);
    }
}
#[test]
fn languages_and_special_mappings() {
    check(
        Encoding::Windows1252,
        b"caf\xe9 \x80\x81\x93",
        "café €\u{81}“",
        false,
    );
    check(Encoding::Iso88592, b"\xa1\xb1\xa3\xb3", "ĄąŁł", false);
    check(
        Encoding::Iso88595,
        b"\xbf\xe0\xd8\xd2\xd5\xe2",
        "Привет",
        false,
    );
    check(Encoding::Iso88598, b"\xf9\xec\xe5\xed", "שלום", false);
    check(Encoding::Iso88597, b"\xc1\xe8\xde\xed\xe1", "Αθήνα", false);
    check(
        Encoding::ShiftJis,
        b"\x93\xfa\x96\x7b\x8c\xea",
        "日本語",
        false,
    );
    check(
        Encoding::ShiftJis,
        b"\x80\xa1\xdf\xf0\x40\xf9\xfc",
        "\u{80}｡ﾟ\u{e000}\u{e757}",
        false,
    );
    check(
        Encoding::EucKr,
        b"\xc7\xd1\xb1\xdb\x81\x41",
        "한글갂",
        false,
    );
    check(
        Encoding::Gbk,
        b"\xd6\xd0\xce\xc4\x80\xa3\xa0",
        "中文€\u{3000}",
        false,
    );
    check(Encoding::Gbk, b"\x90\x30\x81\x30", "\u{10000}", false);
    check(Encoding::Gb18030, b"\x81\x30\x81\x30", "\u{80}", false);
    check(
        Encoding::UserDefined,
        b"a\x80\xff",
        "a\u{f780}\u{f7ff}",
        false,
    );
}
#[test]
fn pending_counts_the_unfinished_sequence() {
    for (encoding, bytes, after) in [
        (Encoding::Utf8, b"a\xf0\x90\x80".as_slice(), [0, 1, 2, 3]),
        (Encoding::Gb18030, b"\x81\x30\x81\x78", [1, 2, 3, 0]),
        (Encoding::Utf16Le, b"\x3d\xd8\x00\xdc", [1, 2, 3, 0]),
        (Encoding::ShiftJis, b"\x93\xfa\x93\xff", [1, 0, 1, 0]),
        (Encoding::Replacement, b"abcd", [0, 0, 0, 0]),
    ] {
        let mut decoder = Decoder::new(encoding);
        assert_eq!(decoder.pending(), 0);
        for (byte, pending) in bytes.iter().zip(after) {
            // By path: the allocation guard counts a `.push(` as growth.
            Decoder::push(&mut decoder, *byte).unwrap();
            assert_eq!(decoder.pending(), pending, "{encoding:?} {byte:#x}");
        }
        decoder.finish();
        assert_eq!(decoder.pending(), 0);
    }
}
#[test]
fn malformed_and_eof() {
    for encoding in [
        Encoding::ShiftJis,
        Encoding::EucKr,
        Encoding::Gbk,
        Encoding::Gb18030,
    ] {
        check(encoding, b"\x81\x22", "�\"", true);
        check(encoding, b"\x81", "�", true);
    }
    check(Encoding::Gbk, b"\x81\x30\x81\x22", "�0�\"", true);
    check(Encoding::Gbk, b"\x81\x30\xff", "�0�", true);
    check(Encoding::Gbk, b"\x81\x30", "�", true);
    check(Encoding::Gbk, b"\x81\x30\x81", "�", true);
    check(Encoding::Gbk, b"\xfe\x39\xfe\x39", "�", true);
    check(Encoding::EucKr, b"\x81\x5b", "�[", true);
    check(Encoding::Iso88593, b"\xa5", "�", true);
    check(
        Encoding::Utf8,
        b"\xe0\x80\x22\xed\xa0\x80\xf4\x90\x80\x80",
        "��\"�������",
        true,
    );
    check(Encoding::Utf8, b"\xf0\x90\x80", "�", true);
    check(Encoding::Utf8, "é💩�".as_bytes(), "é💩�", false);
    check(Encoding::Replacement, b"any text", "�", true);
    check(Encoding::Replacement, b"", "", false);
}
#[test]
fn utf16_and_bom_preservation() {
    check(
        Encoding::Utf16Le,
        b"\xff\xfeA\0\x3d\xd8\xa9\xdc",
        "\u{feff}A💩",
        false,
    );
    check(
        Encoding::Utf16Be,
        b"\xfe\xff\0A\xd8\x3d\xdc\xa9",
        "\u{feff}A💩",
        false,
    );
    check(Encoding::Utf16Le, b"\0\xd8A\0\0\xdcB", "�A��", true);
    check(Encoding::Utf16Le, b"\0\xd8A", "�", true);
    check(Encoding::Utf8, b"\xef\xbb\xbf", "\u{feff}", false);
}
#[test]
fn output_ceiling() {
    assert_eq!(
        decode(&UNLIMITED, Encoding::Windows1252, b"\x80", 2),
        Err(OutputLimit)
    );
    assert_eq!(
        decode(&UNLIMITED, Encoding::Gbk, b"\x81\x30\x81\x22", 7),
        Err(OutputLimit)
    );
    assert_eq!(decode(&UNLIMITED, Encoding::Utf8, b"", 0).unwrap().text, "");
}
#[test]
fn sniff_precedence_and_policy() {
    use sniff::*;
    let s = sniff(
        b"\xff\xfeA\0",
        Some(b"shift_jis"),
        true,
        Encoding::Windows1252,
    );
    assert_eq!(
        (s.encoding, s.source, s.bom_len),
        (Encoding::Utf16Le, Source::Bom, 2)
    );
    assert_eq!(
        decode(&UNLIMITED, s.encoding, s.body(b"\xff\xfeA\0").unwrap(), 1)
            .unwrap()
            .text,
        "A"
    );
    assert_eq!(
        sniff(
            b"<meta charset=gbk>",
            Some(b"utf8"),
            true,
            Encoding::Windows1252
        )
        .source,
        Source::Declared
    );
    assert_eq!(
        sniff(
            b"<meta charset=gbk>",
            Some(b"bad"),
            true,
            Encoding::Windows1252
        )
        .encoding,
        Encoding::Gbk
    );
    assert_eq!(
        sniff(b"<meta charset=gbk>", None, false, Encoding::Utf8).source,
        Source::Fallback
    );
    assert_eq!(
        sniff("日本語".as_bytes(), None, false, Encoding::Windows1252).encoding,
        Encoding::Windows1252
    );
}
#[test]
fn meta_attributes_comments_and_bounds() {
    use sniff::html_meta as meta;
    for bytes in [
        b"<META CHARSET = 'shift_jis'>".as_slice(),
        b"<meta content='text/html; charset=shift_jis' http-equiv=content-type>",
        b"<meta http-equiv=CONTENT-TYPE content=charset=shift_jis>",
        b"<meta charset=Shift_JIS charset=gbk>",
        b"<!-- <meta charset=gbk> --><meta/charset=shift_jis>",
        b"<div title='<meta charset=gbk>'><meta charset=shift_jis>",
    ] {
        assert_eq!(meta(bytes), Some(Encoding::ShiftJis), "{bytes:?}");
    }
    for bytes in [
        b"<meta content='charset=gbk'>".as_slice(),
        b"<metadata charset=gbk>",
        b"<!-- <meta charset=gbk>",
        b"<meta charset='gbk",
        b"<meta charset=gbk",
        b"<meta charset=bad charset=gbk>",
        b"<meta charset=bad content='charset=gbk' http-equiv=content-type>",
        b"<meta http-equiv=bad http-equiv=content-type content='charset=gbk'>",
    ] {
        assert_eq!(meta(bytes), None, "{bytes:?}");
    }
    assert_eq!(
        meta(b"<meta charset=bad><meta charset=gbk>"),
        Some(Encoding::Gbk)
    );
    assert_eq!(meta(b"<meta charset=utf-16be>"), Some(Encoding::Utf8));
    assert_eq!(
        meta(b"<meta charset=x-user-defined>"),
        Some(Encoding::Windows1252)
    );
    let tag = b"<meta charset=gbk>";
    let mut bytes = vec![b' '; 1024 - tag.len()];
    bytes.extend(tag);
    assert_eq!(meta(&bytes), Some(Encoding::Gbk));
    bytes.insert(0, b' ');
    assert_eq!(meta(&bytes), None);
}

fn entry(table: &[u8], index: usize) -> Option<char> {
    let bytes: [u8; 4] = table.get(index * 4..index * 4 + 4)?.try_into().ok()?;
    char::from_u32(u32::from_le_bytes(bytes))
}
#[test]
fn every_single_byte_and_multibyte_index_entry() {
    for (_, encoding) in labels::LABELS {
        if let Some(table) = encoding.single_byte() {
            for byte in 0..=255u8 {
                let expected = if byte < 128 {
                    Some(char::from(byte))
                } else {
                    entry(table, usize::from(byte - 128))
                };
                let decoded = decode(&UNLIMITED, *encoding, &[byte], 4).unwrap();
                assert_eq!(decoded.text, expected.unwrap_or('�').to_string());
                assert_eq!(decoded.had_errors, expected.is_none());
            }
        }
    }
    for (encoding, table, width) in [
        (
            Encoding::ShiftJis,
            include_bytes!("../data/jis0208.bin").as_slice(),
            188,
        ),
        (
            Encoding::EucKr,
            include_bytes!("../data/euc-kr.bin").as_slice(),
            190,
        ),
        (
            Encoding::Gbk,
            include_bytes!("../data/gb18030.bin").as_slice(),
            190,
        ),
    ] {
        let count = if encoding == Encoding::ShiftJis {
            60 * 188
        } else {
            126 * 190
        };
        for pointer in 0..count {
            let row = pointer / width;
            let col = pointer % width;
            let (lead, trail) = match encoding {
                Encoding::ShiftJis => (
                    row + if row < 31 { 0x81 } else { 0xc1 },
                    col + if col < 63 { 0x40 } else { 0x41 },
                ),
                Encoding::EucKr => (row + 0x81, col + 0x41),
                _ => (row + 0x81, col + if col < 63 { 0x40 } else { 0x41 }),
            };
            let value = if encoding == Encoding::ShiftJis && (8836..=10715).contains(&pointer) {
                char::from_u32(0xe000 + (pointer - 8836) as u32)
            } else {
                entry(table, pointer)
            };
            let mut expected = value.unwrap_or('�').to_string();
            if value.is_none() && trail < 128 {
                expected.push(char::from(trail as u8));
            }
            assert_eq!(
                decode(&UNLIMITED, encoding, &[lead as u8, trail as u8], 8).unwrap(),
                Text {
                    text: expected,
                    had_errors: value.is_none()
                },
                "{encoding:?} pointer {pointer}"
            );
        }
    }
}
#[test]
fn every_gb18030_four_byte_pointer() {
    let table = include_bytes!("../data/gb18030-ranges.bin");
    let word = |index| u32::from_le_bytes(table[index * 4..index * 4 + 4].try_into().unwrap());
    let mut range = 0;
    for pointer in 0..126 * 10 * 126 * 10u32 {
        while range + 1 < table.len() / 8 && word((range + 1) * 2) <= pointer {
            range += 1;
        }
        let value = if (39420..189000).contains(&pointer) || pointer > 1237575 {
            None
        } else if pointer == 7457 {
            Some('\u{e7c7}')
        } else {
            char::from_u32(word(range * 2 + 1) + pointer - word(range * 2))
        };
        let bytes = [
            (pointer / 12600 + 0x81) as u8,
            (pointer / 1260 % 10 + 0x30) as u8,
            (pointer / 10 % 126 + 0x81) as u8,
            (pointer % 10 + 0x30) as u8,
        ];
        let decoded = decode(&UNLIMITED, Encoding::Gbk, &bytes, 4).unwrap();
        assert_eq!(
            decoded.text,
            value.unwrap_or('�').to_string(),
            "pointer {pointer}"
        );
        assert_eq!(decoded.had_errors, value.is_none());
    }
}
#[test]
fn every_two_byte_input_is_bounded_and_finishes() {
    for encoding in [
        Encoding::Utf8,
        Encoding::Utf16Le,
        Encoding::Utf16Be,
        Encoding::ShiftJis,
        Encoding::EucKr,
        Encoding::Gbk,
        Encoding::Big5,
        Encoding::EucJp,
        Encoding::Iso2022Jp,
    ] {
        for pair in 0..=u16::MAX {
            let bytes = pair.to_be_bytes();
            let result = decode(&UNLIMITED, encoding, &bytes, 8).unwrap();
            assert!(result.text.chars().count() <= 2);
        }
    }
}

/// td-alloc's reservation seam: with too few admissions `decode` refuses
/// with OutputLimit and returns nothing; with enough it returns the whole
/// text; and a later unrestricted call is unaffected. Every third byte is
/// 0x80, the Euro sign, so appends are one and three UTF-8 bytes.
#[test]
fn decode_refuses_when_reservation_is_refused() {
    {
        let finish = |attempts| decode(&td_alloc::Alloc::new(attempts), Encoding::Utf8, b"\xc3", 3);
        assert_eq!(finish(0), Err(OutputLimit));
        assert_eq!(
            finish(1).unwrap(),
            Text {
                text: "�".into(),
                had_errors: true
            }
        );
    }
    let bytes: Vec<u8> = (0..300u32)
        .map(|i| {
            if i % 3 == 0 {
                0x80
            } else {
                b'a' + (i % 26) as u8
            }
        })
        .collect();
    let limit = bytes.len() * 3;
    let expected = decode(&UNLIMITED, Encoding::Windows1252, &bytes, limit).unwrap();
    assert_eq!(
        expected.text.chars().filter(|&c| c == '\u{20ac}').count(),
        100
    );
    assert_eq!(expected.text.len(), 500);
    let mut refused = 0;
    let mut admitted = None;
    for admissions in 0..64 {
        let outcome = decode(
            &td_alloc::Alloc::new(admissions),
            Encoding::Windows1252,
            &bytes,
            limit,
        );
        match outcome {
            Err(OutputLimit) => refused += 1,
            Ok(text) => {
                assert_eq!(text, expected);
                admitted = Some(admissions);
                break;
            }
        }
    }
    assert!(refused > 0);
    assert!(admitted.is_some());
    assert_eq!(
        decode(&UNLIMITED, Encoding::Windows1252, &bytes, limit).unwrap(),
        expected
    );
}
/// The HTML Standard's "get an XML encoding": `<?xml` first, byte for
/// byte; the first `encoding` before the first `>`, wherever it stands;
/// bytes up to 0x20 about its `=`; a quoted label with none such in it.
#[test]
fn an_xml_declaration_names_its_encoding() {
    use sniff::xml_declaration as xml;
    for bytes in [
        b"<?xml version=\"1.0\" encoding=\"Shift_JIS\"?><a/>".as_slice(),
        b"<?xml version='1.0' encoding = 'shift_jis' standalone='yes'?>",
        b"<?xml\tversion=\"1.0\"\nencoding\n=\n\"sjis\"?>",
        // As the spec reads it: any `<?xml` start, `encoding` anywhere
        // in the declaration.
        b"<?xml-stylesheet encoding=\"sjis\"?>",
        b"<?xml version=\"1.0\" xencoding=\"sjis\"?>",
        // Any byte up to 0x20 is passed by, not white space alone.
        b"<?xml version=\"1.0\" encoding\x00=\x0b\"sjis\"?>",
    ] {
        assert_eq!(xml(bytes), Some(Encoding::ShiftJis), "{bytes:?}");
    }
    // A UTF-16 label in ASCII's bytes is UTF-8; other labels as given.
    for (label, encoding) in [
        ("UTF-16", Encoding::Utf8),
        ("utf-16be", Encoding::Utf8),
        ("iso-2022-kr", Encoding::Replacement),
        ("x-user-defined", Encoding::UserDefined),
    ] {
        let mut bytes = [0u8; 64];
        let mut at = 0;
        for part in ["<?xml version=\"1.0\" encoding=\"", label, "\"?>"] {
            bytes[at..at + part.len()].copy_from_slice(part.as_bytes());
            at += part.len();
        }
        assert_eq!(xml(&bytes[..at]), Some(encoding), "{label}");
    }
    for bytes in [
        // Not first, not `<?xml` in its case, `encoding` not in its case
        // or past the first `>`, no `>`, unquoted, unknown, or a label
        // holding white space.
        b" <?xml version=\"1.0\" encoding=\"gbk\"?>".as_slice(),
        b"<?XML version=\"1.0\" encoding=\"gbk\"?>",
        b"<?xml version=\"1.0\" ENCODING=\"gbk\"?>",
        b"<?xml version=\"1.0\"?><a encoding=\"gbk\"/>",
        b"<?xml version=\"1.0\" encoding=\"gbk\"",
        b"<?xml version=\"1.0\" encoding=gbk?>",
        b"<?xml version=\"1.0\" encoding=\"nonesuch\"?>",
        b"<?xml version=\"1.0\" encoding=\" gbk\"?>",
        b"<?xml version=\"1.0\" encoding=\"gbk\n\"?>",
        b"<?xml version=\"1.0\" encoding=\"gbk\x01\"?>",
    ] {
        assert_eq!(xml(bytes), None, "{bytes:?}");
    }
    // Its first 1024 bytes alone: a declaration whose `>` is the last of
    // them names its encoding, one a byte later nothing.
    let mut long = [b' '; 1025];
    let (head, tail) = (b"<?xml version=\"1.0\"", b"encoding=\"gbk\"?>");
    long[..head.len()].copy_from_slice(head);
    long[1024 - tail.len()..1024].copy_from_slice(tail);
    assert_eq!(xml(&long), Some(Encoding::Gbk));
    long[1024 - tail.len()..1024].fill(b' ');
    long[1025 - tail.len()..].copy_from_slice(tail);
    assert_eq!(xml(&long), None);
}
/// Big5, EUC-JP and ISO-2022-JP by their labels, and each pointer of
/// Big5's and both JIS indexes as the Encoding Standard's decoders read
/// it: Big5's four two-scalar pointers, EUC-JP's halfwidth katakana and
/// JIS X 0212 after 0x8F, a byte that ends no character read again when
/// ASCII.
#[test]
fn big5_and_euc_jp_decode_every_pointer() {
    assert_eq!(Encoding::for_label(b"big5-hkscs"), Some(Encoding::Big5));
    assert_eq!(Encoding::for_label(b"x-euc-jp"), Some(Encoding::EucJp));
    assert_eq!(
        Encoding::for_label(b"csiso2022jp"),
        Some(Encoding::Iso2022Jp)
    );
    check(Encoding::Big5, b"\xa4\xa4 ok", "中 ok", false);
    check(
        Encoding::Big5,
        b"\x88\x62\x88\xa5",
        "\u{ca}\u{304}\u{ea}\u{30c}",
        false,
    );
    check(Encoding::Big5, b"\x81\x30\x80", "\u{fffd}0\u{fffd}", true);
    check(Encoding::Big5, b"a\xa4", "a\u{fffd}", true);
    check(Encoding::EucJp, b"\xa4\xa2\x8e\xb1", "あｱ", false);
    check(
        Encoding::EucJp,
        b"\x8e\x30\x8f\xa2\x30",
        "\u{fffd}0\u{fffd}0",
        true,
    );
    check(Encoding::EucJp, b"\x8f\x30\xa4", "\u{fffd}0\u{fffd}", true);
    // A high byte that ends no character is consumed with the lead: after
    // 0x8E one, after 0x8F and a row byte the three.
    check(Encoding::EucJp, b"\x8e\xe0a", "\u{fffd}a", true);
    check(Encoding::EucJp, b"\x8f\xa1\x80a", "\u{fffd}a", true);
    check(
        Encoding::EucJp,
        b"\x8f\xa1\x8e\xb1",
        "\u{fffd}\u{fffd}",
        true,
    );
    // Big5's trail bounds: 0x7F (read again), 0x80, 0xA0 and 0xFF.
    check(Encoding::Big5, b"\xa4\x7f", "\u{fffd}\u{7f}", true);
    check(
        Encoding::Big5,
        b"\xa4\x80\xa4\xa0",
        "\u{fffd}\u{fffd}",
        true,
    );
    check(Encoding::Big5, b"\xa4\xffa", "\u{fffd}a", true);
    let big5 = include_bytes!("../data/big5.bin").as_slice();
    for pointer in 0..126 * 157usize {
        let (lead, col) = (pointer / 157 + 0x81, pointer % 157);
        let trail = col + if col < 63 { 0x40 } else { 0x62 };
        let (expected, n) = match pointer {
            1133 => (['\u{ca}', '\u{304}'], 2),
            1135 => (['\u{ca}', '\u{30c}'], 2),
            1164 => (['\u{ea}', '\u{304}'], 2),
            1166 => (['\u{ea}', '\u{30c}'], 2),
            _ => match entry(big5, pointer) {
                Some(value) => ([value, '\0'], 1),
                None if trail < 128 => (['�', char::from(trail as u8)], 2),
                None => (['�', '\0'], 1),
            },
        };
        let decoded = decode(&UNLIMITED, Encoding::Big5, &[lead as u8, trail as u8], 8).unwrap();
        assert!(
            decoded.text.chars().eq(expected[..n].iter().copied())
                && decoded.had_errors == (expected[0] == '�'),
            "Big5 pointer {pointer}: {}",
            decoded.text
        );
    }
    for (table, prefix) in [
        (include_bytes!("../data/jis0208.bin").as_slice(), None),
        (include_bytes!("../data/jis0212.bin").as_slice(), Some(0x8f)),
    ] {
        for pointer in 0..94 * 94usize {
            let pair = [(pointer / 94 + 0xa1) as u8, (pointer % 94 + 0xa1) as u8];
            let bytes = match prefix {
                Some(lead) => &[lead, pair[0], pair[1]][..],
                None => &pair[..],
            };
            let value = entry(table, pointer);
            let decoded = decode(&UNLIMITED, Encoding::EucJp, bytes, 8).unwrap();
            assert!(
                decoded.text.chars().eq([value.unwrap_or('�')])
                    && decoded.had_errors == value.is_none(),
                "EUC-JP {prefix:?} pointer {pointer}: {}",
                decoded.text
            );
        }
    }
}
/// ISO-2022-JP's escapes choose its mode, held from byte to byte as each
/// is pushed: ASCII, JIS X 0201 Roman (yen sign and overline), halfwidth
/// katakana and JIS X 0208 pairs. Two escapes with nothing between are
/// an error; an escape it does not know is an error for its ESC, the
/// rest read again; an ESC in place of a trail byte makes the lead an
/// error; shift out and in are errors; and a stream ending in an escape
/// or a lead is an error, an escape's second byte read in the mode.
#[test]
fn iso_2022_jp_escapes_choose_its_modes() {
    let iso = Encoding::Iso2022Jp;
    check(iso, b"a\x1b$B$\"\x1b(Bb", "aあb", false);
    check(iso, b"\x1b(J\\~\x1b(B\\", "¥‾\\", false);
    check(iso, b"\x1b(I1\x1b(B", "ｱ", false);
    check(iso, b"\x1b$@$\"", "あ", false);
    check(iso, b"\x1b(B\x1b(Ba", "\u{fffd}a", true);
    check(iso, b"\x1b(Xa", "\u{fffd}(Xa", true);
    check(iso, b"\x1bAb", "\u{fffd}Ab", true);
    check(iso, b"\x1b$B$\x1b(Ba", "\u{fffd}a", true);
    check(iso, b"\x1b$B$\x80", "\u{fffd}", true);
    check(iso, b"a\x0eb\x80", "a\u{fffd}b\u{fffd}", true);
    check(iso, b"a\x1b", "a\u{fffd}", true);
    check(iso, b"a\x1b$", "a\u{fffd}$", true);
    check(iso, b"\x1b$B$", "\u{fffd}", true);
    check(iso, b"\x1b$B\x1b$", "\u{fffd}\u{fffd}", true);
    check(iso, b"\x1b(I\x1b(", "\u{fffd}\u{ff68}", true);
    // JIS X 0208's mode: a byte no lead (space, line feed) is an error;
    // a pair the index lacks is one error for both.
    check(iso, b"\x1b$B \n", "\u{fffd}\u{fffd}", true);
    check(iso, b"\x1b$B\"/a", "\u{fffd}\u{fffd}", true);
    // Katakana past 0x5F, and shift out and in in Roman, are errors.
    check(iso, b"\x1b(I`", "\u{fffd}", true);
    check(iso, b"\x1b(J\x0e\x0f", "\u{fffd}\u{fffd}", true);
    // An unknown escape is an error for its ESC, the rest read again.
    check(iso, b"\x1b(B\x1b(X\x1b(Ba", "\u{fffd}(Xa", true);
    // A failed escape clears the output flag: an escape straight after
    // it, nothing read again between, is not a second error.
    check(iso, b"\x1b(B\x1b\x1b(Ba", "\u{fffd}a", true);
}
