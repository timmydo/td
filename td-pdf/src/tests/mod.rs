//! Documents written here byte by byte, opened whole, broken, cut short
//! and mutated.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]

use super::*;
use core::sync::atomic::AtomicBool;
use td_alloc::Budget;

mod cff_fonts;
mod colour;
mod content;
mod image;
mod text;

/// A document writer that records where each object starts.
struct Pdf {
    out: Vec<u8>,
    offsets: Vec<(u32, usize)>,
}

impl Pdf {
    fn new() -> Self {
        Self {
            out: b"%PDF-1.7\n%\xe2\xe3\xcf\xd3\n".to_vec(),
            offsets: Vec::new(),
        }
    }

    fn obj(&mut self, num: u32, body: &str) -> &mut Self {
        self.obj_bytes(num, body.as_bytes())
    }

    fn obj_bytes(&mut self, num: u32, body: &[u8]) -> &mut Self {
        self.offsets.push((num, self.out.len()));
        self.out
            .extend_from_slice(format!("{num} 0 obj\n").as_bytes());
        self.out.extend_from_slice(body);
        self.out.extend_from_slice(b"\nendobj\n");
        self
    }

    fn stream(&mut self, num: u32, dict: &str, data: &[u8]) -> &mut Self {
        let mut body = format!("<< {dict} /Length {} >>\nstream\n", data.len()).into_bytes();
        body.extend_from_slice(data);
        body.extend_from_slice(b"\nendstream");
        self.obj_bytes(num, &body)
    }

    /// A table of every object written since `from`, a trailer and
    /// `startxref`; the table's offset.
    fn table(&mut self, trailer: &str, from: usize) -> usize {
        let at = self.out.len();
        let mut entries: Vec<_> = self.offsets[from..].to_vec();
        entries.sort();
        let mut text = String::from("xref\n");
        if from == 0 {
            let max = entries.last().map_or(0, |e| e.0);
            text += &format!("0 {}\n0000000000 65535 f\r\n", max + 1);
            for num in 1..=max {
                match entries.iter().find(|e| e.0 == num) {
                    Some((_, offset)) => text += &format!("{offset:010} 00000 n\r\n"),
                    None => text += "0000000000 00000 f\r\n",
                }
            }
        } else {
            for (num, offset) in &entries {
                text += &format!("{num} 1\n{offset:010} 00000 n\r\n");
            }
        }
        text += &format!("trailer\n{trailer}\nstartxref\n{at}\n%%EOF\n");
        self.out.extend_from_slice(text.as_bytes());
        at
    }
}

/// Two pages under a pages node that gives the first its media box and
/// rotation; the second has its own crop box.
fn two_pages() -> Pdf {
    let mut pdf = Pdf::new();
    pdf.obj(1, "<< /Type /Catalog /Pages 2 0 R >>")
        .obj(
            2,
            "<< /Type /Pages /Kids [3 0 R 4 0 R] /Count 2 /MediaBox [0 0 200 100] /Rotate -90 /Resources << /Font << >> >> >>",
        )
        .obj(3, "<< /Type /Page /Parent 2 0 R /Contents 5 0 R >>")
        .obj(
            4,
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 300 400] /CropBox [10 10 500 50] /Rotate 450 >>",
        )
        .stream(5, "", b"0 0 m 10 10 l S");
    pdf.table("<< /Size 6 /Root 1 0 R >>", 0);
    pdf
}

fn open(data: &[u8]) -> Result<Document<'_>, Error> {
    let budget = Budget::new(64 << 20).unwrap();
    let cancel = AtomicBool::new(false);
    let mut effort = Effort::new(1 << 32, &cancel);
    Document::open(data, &budget, 16 << 20, &mut effort)
}

fn effort(cancel: &AtomicBool) -> Effort<'_> {
    Effort::new(1 << 32, cancel)
}

fn check_two_pages(doc: &Document) {
    assert_eq!(doc.page_count(), 2);
    let first = doc.page(0).unwrap();
    assert_eq!(
        first.media_box,
        Rect {
            x0: 0.0,
            y0: 0.0,
            x1: 200.0,
            y1: 100.0
        }
    );
    assert_eq!(first.crop_box, first.media_box);
    assert_eq!(first.rotate, 270);
    assert!(matches!(doc.object(first.resources), Object::Dict(_)));
    let second = doc.page(1).unwrap();
    assert_eq!(
        second.media_box,
        Rect {
            x0: 0.0,
            y0: 0.0,
            x1: 300.0,
            y1: 400.0
        }
    );
    assert_eq!(
        second.crop_box,
        Rect {
            x0: 10.0,
            y0: 10.0,
            x1: 300.0,
            y1: 50.0
        }
    );
    assert_eq!(second.rotate, 90);
}

#[test]
fn a_document_with_a_table_and_two_pages() {
    let pdf = two_pages();
    let mut doc = open(&pdf.out).unwrap();
    assert!(!doc.repaired());
    check_two_pages(&doc);
    let cancel = AtomicBool::new(false);
    let mut effort = effort(&cancel);
    let page = doc.page(0).unwrap();
    let contents = doc.get(page.dict, b"Contents", &mut effort).unwrap();
    let data = doc
        .stream(contents, 1 << 20, &scratch(), &mut effort)
        .unwrap()
        .unwrap();
    assert_eq!(data.bytes(), b"0 0 m 10 10 l S");
    assert_eq!(data.image, None);
}

#[test]
fn a_broken_startxref_is_repaired() {
    let mut pdf = two_pages();
    let at = pdf.out.windows(9).rposition(|w| w == b"startxref").unwrap();
    pdf.out.truncate(at);
    pdf.out.extend_from_slice(b"startxref\n99999\n%%EOF\n");
    let doc = open(&pdf.out).unwrap();
    assert!(doc.repaired());
    check_two_pages(&doc);
}

#[test]
fn offsets_shifted_by_a_prefix_are_repaired() {
    let pdf = two_pages();
    let mut shifted = b"garbage before the header\n".to_vec();
    // After the header and its binary comment, before object 1.
    shifted.extend_from_slice(&pdf.out[..15]);
    shifted.extend_from_slice(b"% an inserted comment\n");
    shifted.extend_from_slice(&pdf.out[15..]);
    let doc = open(&shifted).unwrap();
    assert!(doc.repaired());
    check_two_pages(&doc);
}

#[test]
fn a_missing_cross_reference_is_rebuilt_with_its_trailer() {
    let pdf = two_pages();
    let at = pdf.out.windows(4).rposition(|w| w == b"xref").unwrap();
    let mut cut = pdf.out[..at].to_vec();
    cut.extend_from_slice(b"trailer\n<< /Root 1 0 R >>\n%%EOF\n");
    let doc = open(&cut).unwrap();
    assert!(doc.repaired());
    check_two_pages(&doc);
    // And with no trailer at all, from the catalog.
    let doc = open(&pdf.out[..at]).unwrap();
    check_two_pages(&doc);
}

#[test]
fn an_incremental_update_wins_over_the_original() {
    let mut pdf = two_pages();
    let first = pdf.out.windows(9).rposition(|w| w == b"startxref").unwrap();
    let prev: usize = std::str::from_utf8(&pdf.out[first + 10..])
        .unwrap()
        .lines()
        .next()
        .unwrap()
        .parse()
        .unwrap();
    let from = pdf.offsets.len();
    pdf.obj(4, "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 50 60] >>");
    pdf.table(&format!("<< /Size 6 /Root 1 0 R /Prev {prev} >>"), from);
    let doc = open(&pdf.out).unwrap();
    assert!(!doc.repaired());
    assert_eq!(doc.page(1).unwrap().media_box.x1, 50.0);
    assert_eq!(doc.page(1).unwrap().rotate, 270);
}

/// Objects 2 to 4 in an object stream, the index a cross-reference
/// stream, optionally beside a table that marks them free.
fn compressed(hybrid: bool) -> Vec<u8> {
    compressed_with(hybrid, "")
}

/// As `compressed`, with `extra` in the cross-reference stream's
/// dictionary.
fn compressed_with(hybrid: bool, extra: &str) -> Vec<u8> {
    object_stream(hybrid, extra, false)
}

fn object_stream(hybrid: bool, extra: &str, protected: bool) -> Vec<u8> {
    let mut pdf = Pdf::new();
    pdf.obj(1, "<< /Type /Catalog /Pages 2 0 R >>");
    let members = [
        "<< /Type /Pages /Kids [3 0 R 4 0 R] /Count 2 >>",
        "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 10 20] /Label (plain) >>",
        "<< /Type /Page /Parent 2 0 R >>",
    ];
    let mut header = String::new();
    let mut body = String::new();
    for (i, member) in members.iter().enumerate() {
        header += &format!("{} {} ", i + 2, body.len());
        body += member;
        body += "\n";
    }
    let first = header.len();
    let mut data = format!("{header}{body}").into_bytes();
    if protected {
        let pad = (16 - data.len() % 16) as u8;
        data.splice(0..0, [0; 16]);
        data.extend(std::iter::repeat_n(pad, pad as usize));
    }
    pdf.stream(5, &format!("/Type /ObjStm /N 3 /First {first}"), &data);
    let xref_at = pdf.out.len();
    let mut rows = Vec::new();
    let mut row = |kind: u8, a: usize, b: u8| {
        rows.push(kind);
        rows.extend_from_slice(&(a as u32).to_be_bytes()[1..]);
        rows.push(b);
    };
    row(0, 0, 255);
    row(1, pdf.offsets[0].1, 0);
    for i in 0..3 {
        row(2, 5, i);
    }
    row(1, pdf.offsets[1].1, 0);
    row(1, xref_at, 0);
    let hex: String = rows.iter().map(|b| format!("{b:02x}")).collect();
    pdf.stream(
        6,
        &format!("/Type /XRef /Size 7 /W [1 3 1] /Root 1 0 R /Filter /ASCIIHexDecode {extra}"),
        hex.as_bytes(),
    );
    if hybrid {
        let mut text = format!(
            "xref\n0 7\n0000000000 65535 f\r\n{:010} 00000 n\r\n",
            pdf.offsets[0].1
        );
        for _ in 0..3 {
            text += "0000000000 00000 f\r\n";
        }
        text += &format!("{:010} 00000 n\r\n", pdf.offsets[1].1);
        text += "0000000000 00000 f\r\n";
        let at = pdf.out.len();
        text += &format!(
            "trailer\n<< /Size 7 /Root 1 0 R /XRefStm {xref_at} >>\nstartxref\n{at}\n%%EOF\n"
        );
        pdf.out.extend_from_slice(text.as_bytes());
    } else {
        pdf.out
            .extend_from_slice(format!("startxref\n{xref_at}\n%%EOF\n").as_bytes());
    }
    pdf.out
}

#[test]
fn a_protected_object_stream_decrypts_only_its_container() {
    // A test-only identity cipher leaves the IV and padding visible.
    struct Identity;
    impl Authenticate for Identity {
        fn authenticate(&self, _: &Credentials<'_>, _: &mut Effort) -> Result<FileKey, Error> {
            Ok(FileKey::new([0; 32], |_, _, _| {}, false))
        }
    }
    let extra=format!("/ID [(x) (y)] /Encrypt << /Filter /Standard /V 5 /R 6 /P -20 /U <{0}> /O <{0}> /UE <{1}> /OE <{1}> /Perms <{2}> /CF << /StdCF << /CFM /AESV3 >> >> /StrF /StdCF /StmF /StdCF >>","00".repeat(48),"00".repeat(32),"00".repeat(16));
    let bytes = object_stream(false, &extra, true);
    assert_eq!(open(&bytes).err(), Some(Error::Encrypted));
    let cancel = AtomicBool::new(false);
    let mut work = effort(&cancel);
    let budget = scratch();
    let mut doc =
        Document::open_with(&bytes, &budget, 1 << 20, &mut work, Some(&Identity)).unwrap();
    assert!(!doc.copy_allowed());
    let page = doc.page(0).unwrap();
    let label = doc.get(page.dict, b"Label", &mut work).unwrap();
    assert_eq!(doc.object(label), Object::String(b"plain"));
    let bad = object_stream(false, &extra, false);
    assert_eq!(
        Document::open_with(&bad, &budget, 1 << 20, &mut work, Some(&Identity)).err(),
        Some(Error::Encrypted)
    );
    // A damaged offset of the encryption dictionary must not trigger
    // the repair scans. Give the index room, but less than one scan.
    let mut broken = Pdf::new();
    broken
        .obj(1, "<< /Type /Catalog >>")
        .obj(2, "<< /Filter /Standard >>");
    broken.offsets[1].1 = broken.offsets[0].1;
    broken.out.resize(1 << 20, b' ');
    broken.table("<< /Size 3 /Root 1 0 R /Encrypt 2 0 R >>", 0);
    let mut short = Effort::new(1 << 16, &cancel);
    assert_eq!(
        Document::open_with(&broken.out, &budget, 4096, &mut short, Some(&Identity)).err(),
        Some(Error::Encrypted)
    );
    let conflicting = object_stream(true, &extra, true);
    assert_eq!(
        Document::open_with(&conflicting, &budget, 1 << 20, &mut work, Some(&Identity)).err(),
        Some(Error::Encrypted)
    );
}

#[test]
fn a_cross_reference_stream_and_an_object_stream() {
    let data = compressed(false);
    let doc = open(&data).unwrap();
    assert!(!doc.repaired());
    assert_eq!(doc.page_count(), 2);
    assert_eq!(doc.page(0).unwrap().media_box.y1, 20.0);
    assert_eq!(doc.page(1).unwrap().media_box, Rect::LETTER);
}

#[test]
fn a_hybrid_file_reads_its_stream_over_its_table() {
    let data = compressed(true);
    let doc = open(&data).unwrap();
    assert!(!doc.repaired());
    assert_eq!(doc.page_count(), 2);
}

#[test]
fn object_streams_are_found_by_repair() {
    let mut data = compressed(false);
    let at = data.windows(9).rposition(|w| w == b"startxref").unwrap();
    data.truncate(at);
    let doc = open(&data).unwrap();
    assert!(doc.repaired());
    assert_eq!(doc.page_count(), 2);
    assert_eq!(doc.page(0).unwrap().media_box.y1, 20.0);
}

#[test]
fn a_wrong_or_indirect_length_is_found_by_endstream() {
    for length in ["3", "999999", "7 0 R", "8 0 R"] {
        let mut pdf = Pdf::new();
        pdf.obj(1, "<< /Type /Catalog /Pages 2 0 R >>")
            .obj(2, "<< /Type /Pages /Kids [3 0 R] /Count 1 >>")
            .obj(3, "<< /Type /Page /Parent 2 0 R /Contents 4 0 R >>")
            .obj_bytes(
                4,
                format!("<< /Length {length} >>\nstream\r\nBT ET q Q\r\nendstream").as_bytes(),
            )
            .obj(7, "9")
            .obj(8, "8 0 R");
        pdf.table("<< /Size 9 /Root 1 0 R >>", 0);
        let mut doc = open(&pdf.out).unwrap();
        let cancel = AtomicBool::new(false);
        let mut effort = effort(&cancel);
        let page = doc.page(0).unwrap();
        let contents = doc.get(page.dict, b"Contents", &mut effort).unwrap();
        let data = doc
            .stream(contents, 1 << 20, &scratch(), &mut effort)
            .unwrap()
            .unwrap();
        assert_eq!(data.bytes(), b"BT ET q Q", "/Length {length}");
    }
}

#[test]
fn filter_chains_and_image_filters() {
    let mut pdf = Pdf::new();
    pdf.obj(1, "<< /Type /Catalog /Pages 2 0 R >>")
        .obj(2, "<< /Type /Pages /Kids [] /Count 0 >>")
        .stream(3, "/Filter [/AHx /RL]", b"02616263FE78 80>")
        .stream(
            4,
            "/Filter [/AHx /DCTDecode] /DecodeParms [null << /ColorTransform 0 >>]",
            b"FFD8>",
        )
        .stream(5, "/F (other.bin)", b"")
        .stream(6, "/Filter /Unheard", b"")
        .stream(
            7,
            "/Filter [/AHx /AHx /AHx /AHx /AHx /AHx /AHx /AHx /AHx]",
            b"",
        );
    pdf.table("<< /Size 8 /Root 1 0 R >>", 0);
    let mut doc = open(&pdf.out).unwrap();
    assert_eq!(doc.page_count(), 0);
    let cancel = AtomicBool::new(false);
    let mut effort = effort(&cancel);
    let mut stream = |doc: &mut Document, num: u32| {
        let value = doc.resolve_ref(num, &mut effort).unwrap();
        doc.stream(value, 1 << 20, &scratch(), &mut effort)
            .map(|d| {
                let d = d.unwrap();
                (d.bytes().to_vec(), d.image.map(|i| i.0))
            })
    };
    assert_eq!(stream(&mut doc, 3), Ok((b"abcxxx".to_vec(), None)));
    assert_eq!(
        stream(&mut doc, 4),
        Ok((vec![0xff, 0xd8], Some(ImageFilter::Dct)))
    );
    assert_eq!(
        stream(&mut doc, 5),
        Err(Error::Filter(FilterError::External))
    );
    assert_eq!(
        stream(&mut doc, 6),
        Err(Error::Filter(FilterError::Unknown))
    );
    assert_eq!(stream(&mut doc, 7), Err(Error::Bound(Bound::Filters)));
}

#[test]
fn an_encrypted_document_is_refused_by_name() {
    let mut pdf = Pdf::new();
    pdf.obj(1, "<< /Type /Catalog /Pages 2 0 R >>")
        .obj(2, "<< /Type /Pages /Kids [] /Count 0 >>")
        .obj(3, "<< /Filter /Standard /V 2 /R 3 >>");
    pdf.table("<< /Size 4 /Root 1 0 R /Encrypt 3 0 R >>", 0);
    assert_eq!(open(&pdf.out).err(), Some(Error::Encrypted));
}

#[test]
fn not_a_pdf() {
    assert_eq!(open(b"GIF89a").err(), Some(Error::NotPdf));
    let mut late = vec![b' '; 1024];
    late.extend_from_slice(&two_pages().out);
    assert_eq!(open(&late).err(), Some(Error::NotPdf));
    assert_eq!(open(b"%PDF-1.4\n").err(), Some(Error::Structure));
}

#[test]
fn cycles_in_the_page_tree_and_references_end() {
    let mut pdf = Pdf::new();
    pdf.obj(1, "<< /Type /Catalog /Pages 2 0 R >>")
        .obj(2, "<< /Type /Pages /Kids [3 0 R 2 0 R 5 0 R 3 0 R] >>")
        .obj(3, "<< /Type /Page /Parent 2 0 R /MediaBox 4 0 R >>")
        .obj(4, "4 0 R")
        .obj(5, "<< /Kids [2 0 R 6 0 R] >>")
        .obj(6, "<< /MediaBox [0 0 1 1] >>");
    pdf.table("<< /Size 7 /Root 1 0 R >>", 0);
    let doc = open(&pdf.out).unwrap();
    assert_eq!(doc.page_count(), 2);
    assert_eq!(doc.page(0).unwrap().media_box, Rect::LETTER);
    assert_eq!(doc.page(1).unwrap().media_box.x1, 1.0);
}

#[test]
fn a_deep_page_tree_is_held_to_its_bound() {
    let mut pdf = Pdf::new();
    pdf.obj(1, "<< /Type /Catalog /Pages 2 0 R >>");
    let levels = MAX_TREE_DEPTH as u32 + 5;
    for level in 0..levels {
        let num = level + 2;
        pdf.obj(num, &format!("<< /Type /Pages /Kids [{} 0 R] >>", num + 1));
    }
    pdf.obj(levels + 2, "<< /Type /Page >>");
    pdf.table(&format!("<< /Size {} /Root 1 0 R >>", levels + 3), 0);
    let doc = open(&pdf.out).unwrap();
    assert_eq!(doc.page_count(), 0);
}

/// Each step of an allowance from nothing: refused as the bound it is
/// until it is enough, then the document reads as it does unbounded.
#[test]
fn every_refused_reservation_charge_and_unit_of_work_is_named() {
    for data in [two_pages().out, compressed(false), compressed(true)] {
        let cancel = AtomicBool::new(false);
        let mut attempts = 0;
        loop {
            let budget = Budget::with_reservation_limit(64 << 20, attempts).unwrap();
            let mut effort = Effort::new(u64::MAX, &cancel);
            match Document::open(&data, &budget, 1 << 20, &mut effort) {
                Ok(doc) => {
                    assert_eq!(doc.page_count(), 2);
                    break;
                }
                Err(error) => assert_eq!(error, Error::Resources, "{attempts} attempts"),
            }
            attempts += 1;
        }
        assert!(attempts > 3);
        let mut bytes = 0;
        loop {
            let Ok(budget) = Budget::new(bytes) else {
                bytes += 64;
                continue;
            };
            let mut effort = Effort::new(u64::MAX, &cancel);
            match Document::open(&data, &budget, 1 << 20, &mut effort) {
                Ok(doc) => {
                    assert_eq!(doc.page_count(), 2);
                    break;
                }
                Err(error) => assert_eq!(error, Error::Resources, "{bytes} bytes"),
            }
            bytes += 64;
        }
        let budget = Budget::new(64 << 20).unwrap();
        let unused = budget.used();
        let mut work = 0;
        loop {
            let mut effort = Effort::new(work, &cancel);
            match Document::open(&data, &budget, 1 << 20, &mut effort) {
                Ok(doc) => {
                    assert_eq!(doc.page_count(), 2);
                    break;
                }
                Err(error) => assert_eq!(error, Error::Work, "{work} work"),
            }
            work += 16;
        }
        assert_eq!(budget.used(), unused, "every charge returned");
        let cancelled = AtomicBool::new(true);
        let mut effort = Effort::new(u64::MAX, &cancelled);
        assert_eq!(
            Document::open(&data, &budget, 1 << 20, &mut effort).err(),
            Some(Error::Cancelled)
        );
    }
}

/// Every prefix of each document, and many single-byte changes to it,
/// open or are refused, and neither panics nor exceeds its bounds.
#[test]
fn cut_and_mutated_documents_end() {
    let mut seed = 0x9e37_79b9_7f4a_7c15u64;
    let mut next = || {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        seed
    };
    for data in [two_pages().out, compressed(false), compressed(true)] {
        for len in 0..data.len() {
            let _ = open(&data[..len]);
        }
        for _ in 0..3000 {
            let mut mutated = data.clone();
            for _ in 0..1 + next() % 4 {
                let at = (next() % mutated.len() as u64) as usize;
                mutated[at] = match next() % 4 {
                    0 => b' ',
                    1 => b'0' + (next() % 10) as u8,
                    2 => b"<>[]()/R"[(next() % 8) as usize],
                    _ => next() as u8,
                };
            }
            if let Ok(mut doc) = open(&mutated) {
                let cancel = AtomicBool::new(false);
                let mut effort = Effort::new(1 << 24, &cancel);
                for i in 0..doc.page_count() {
                    let page = doc.page(i).unwrap();
                    if let Ok(contents) = doc.get(page.dict, b"Contents", &mut effort) {
                        let _ = doc.stream(contents, 1 << 16, &scratch(), &mut effort);
                    }
                }
            }
        }
    }
}

#[test]
fn a_broken_entry_met_in_the_page_walk_repairs_and_walks_again() {
    let mut pdf = two_pages();
    // Point object 4's entry at object 3: the catalog and pages node
    // read, and the walk meets the broken entry on the second page.
    let at3 = pdf.offsets.iter().find(|e| e.0 == 3).unwrap().1;
    let at4 = pdf.offsets.iter().find(|e| e.0 == 4).unwrap().1;
    let from = format!("{at4:010} 00000 n");
    let to = format!("{at3:010} 00000 n");
    let table = pdf.out.windows(5).position(|w| w == b"xref\n").unwrap();
    let pos = table
        + pdf.out[table..]
            .windows(from.len())
            .position(|w| w == from.as_bytes())
            .unwrap();
    pdf.out[pos..pos + to.len()].copy_from_slice(to.as_bytes());
    let doc = open(&pdf.out).unwrap();
    assert!(doc.repaired());
    check_two_pages(&doc);
}

#[test]
fn a_cross_reference_stream_reads_a_reference_in_its_dictionary_as_null() {
    let mut data = compressed(false);
    let at = data
        .windows(19)
        .position(|w| w == b"/Filter /ASCIIHexDe")
        .unwrap();
    data.splice(
        at..at + 29,
        b"/Filter 9 0 R                ".iter().copied(),
    );
    let doc = open(&data).unwrap();
    assert!(doc.repaired());
    assert_eq!(doc.page_count(), 2);
}

#[test]
fn encryption_is_found_before_an_unreadable_catalog() {
    let mut data = compressed(false);
    let at = data.windows(6).position(|w| w == b"/Root ").unwrap();
    data.splice(at..at, b"/Encrypt 99 0 R ".iter().copied());
    // The stream's length moved; repair finds it by endstream either way.
    assert_eq!(open(&data).err(), Some(Error::Encrypted));
}

#[test]
fn undecoded_bytes_are_held_to_the_limit_and_charged() {
    let mut pdf = Pdf::new();
    pdf.obj(1, "<< /Type /Catalog /Pages 2 0 R >>")
        .obj(2, "<< /Type /Pages /Kids [] >>")
        .stream(3, "", &[b'x'; 5000])
        .stream(4, "/Filter /DCTDecode", &[b'x'; 5000]);
    pdf.table("<< /Size 5 /Root 1 0 R >>", 0);
    let mut doc = open(&pdf.out).unwrap();
    let cancel = AtomicBool::new(false);
    for num in [3, 4] {
        let mut effort = effort(&cancel);
        let value = doc.resolve_ref(num, &mut effort).unwrap();
        assert_eq!(
            doc.stream(value, 4999, &scratch(), &mut effort).err(),
            Some(Error::Filter(FilterError::Limit))
        );
        let mut effort = Effort::new(4000, &cancel);
        assert_eq!(
            doc.stream(value, 5000, &scratch(), &mut effort).err(),
            Some(Error::Work)
        );
        let mut effort = Effort::new(5100, &cancel);
        assert_eq!(
            doc.stream(value, 5000, &scratch(), &mut effort)
                .unwrap()
                .unwrap()
                .bytes()
                .len(),
            5000
        );
    }
}

/// A fixed-Huffman DEFLATE stream: one literal and `matches` copies of
/// 258 bytes at distance 1.
fn deflate_bomb(matches: usize) -> Vec<u8> {
    let mut out = Vec::new();
    let (mut acc, mut bits) = (0u32, 0u32);
    let mut put = |value: u32, count: u32, msb_first: bool| {
        for i in 0..count {
            let bit = if msb_first {
                value >> (count - 1 - i) & 1
            } else {
                value >> i & 1
            };
            acc |= bit << bits;
            bits += 1;
            if bits == 8 {
                out.push(acc as u8);
                acc = 0;
                bits = 0;
            }
        }
    };
    put(1, 1, false);
    put(1, 2, false);
    put(0x30 + u32::from(b'a'), 8, true);
    for _ in 0..matches {
        put(0xC0 + 5, 8, true);
        put(0, 5, true);
    }
    put(0, 7, true);
    put(0, 7, false);
    out
}

#[test]
fn inflating_stops_at_the_work_left() {
    let budget = Budget::new(64 << 20).unwrap();
    let mut pdf = Pdf::new();
    pdf.obj(1, "<< /Type /Catalog /Pages 2 0 R >>")
        .obj(2, "<< /Type /Pages /Kids [] >>")
        .stream(3, "/Filter /FlateDecode", &deflate_bomb(4000));
    pdf.table("<< /Size 4 /Root 1 0 R >>", 0);
    let cancel = AtomicBool::new(false);
    let mut effort = Effort::new(1 << 32, &cancel);
    let mut doc = Document::open(&pdf.out, &budget, 1 << 20, &mut effort).unwrap();
    let value = doc.resolve_ref(3, &mut effort).unwrap();
    let decoded = doc
        .stream(value, 4 << 20, &budget, &mut effort)
        .unwrap()
        .unwrap();
    assert_eq!(decoded.bytes().len(), 1 + 258 * 4000);
    drop(decoded);
    let used = budget.used();
    let mut effort = Effort::new(100_000, &cancel);
    assert_eq!(
        doc.stream(value, 4 << 20, &budget, &mut effort).err(),
        Some(Error::Work)
    );
    assert_eq!(budget.used(), used);
}

#[test]
fn a_predictor_row_is_sized_by_the_data_not_the_parameters() {
    let mut pdf = Pdf::new();
    pdf.obj(1, "<< /Type /Catalog /Pages 2 0 R >>")
        .obj(2, "<< /Type /Pages /Kids [] >>")
        .stream(
            3,
            "/Filter [/AHx /FlateDecode] /DecodeParms [null << /Predictor 12 /Colors 32 /BitsPerComponent 16 /Columns 16777216 >>]",
            b"010500faff0001020304>",
        );
    pdf.table("<< /Size 4 /Root 1 0 R >>", 0);
    let budget = Budget::new(1 << 20).unwrap();
    let cancel = AtomicBool::new(false);
    let mut effort = Effort::new(1 << 32, &cancel);
    let mut doc = Document::open(&pdf.out, &budget, 1 << 16, &mut effort).unwrap();
    let value = doc.resolve_ref(3, &mut effort).unwrap();
    let decoded = doc
        .stream(value, 1 << 16, &budget, &mut effort)
        .unwrap()
        .unwrap();
    assert_eq!(decoded.bytes(), [1, 2, 3, 4]);
}

#[test]
fn a_hybrid_section_naming_itself_is_a_cycle() {
    let mut data = compressed(true);
    let table = data.windows(5).rposition(|w| w == b"xref\n").unwrap();
    let key = data.windows(8).rposition(|w| w == b"XRefStm ").unwrap() + 8;
    let end = key + data[key..].iter().position(|&b| b == b' ').unwrap();
    let mut patched = data[..key].to_vec();
    patched.extend_from_slice(table.to_string().as_bytes());
    patched.extend_from_slice(&data[end..]);
    data = patched;
    let doc = open(&data).unwrap();
    assert!(doc.repaired());
    assert_eq!(doc.page_count(), 2);
}

#[test]
fn repair_takes_the_last_catalog_in_the_file_whatever_its_number() {
    let mut pdf = Pdf::new();
    pdf.obj(9, "<< /Type /Catalog /Pages 10 0 R >>")
        .obj(10, "<< /Type /Pages /Kids [] >>")
        .obj(1, "<< /Type /Catalog /Pages 2 0 R >>")
        .obj(2, "<< /Type /Pages /Kids [3 0 R] >>")
        .obj(3, "<< /Type /Page >>");
    let doc = open(&pdf.out).unwrap();
    assert!(doc.repaired());
    assert_eq!(doc.page_count(), 1);
}

#[test]
fn only_pages_are_pages_and_boxes_are_finite() {
    // Past f64's range a real is f64::MAX, and a side from -MAX to MAX is
    // infinite. (PDF has no exponent: 1e308 is not a number.)
    let huge = format!("{}.0", "9".repeat(310));
    let mut pdf = Pdf::new();
    pdf.obj(1, "<< /Type /Catalog /Pages 2 0 R >>")
        .obj(2, "<< /Type /Pages /Kids [3 0 R 4 0 R 5 0 R] >>")
        .obj(
            3,
            &format!("<< /Type /Page /MediaBox [-{huge} 0 {huge} 10] >>"),
        )
        .obj(4, "<< /Type /Font /Subtype /Type1 >>")
        .obj(5, "<< /MediaBox [0 0 1 1] >>");
    pdf.table("<< /Size 6 /Root 1 0 R >>", 0);
    let doc = open(&pdf.out).unwrap();
    assert_eq!(doc.page_count(), 2);
    assert_eq!(doc.page(0).unwrap().media_box, Rect::LETTER);
    assert_eq!(doc.page(1).unwrap().media_box.x1, 1.0);
}

#[test]
fn a_table_whose_count_runs_past_its_entries() {
    let mut pdf = Pdf::new();
    pdf.obj(1, "<< /Type /Catalog /Pages 2 0 R >>")
        .obj(2, "<< /Type /Pages /Kids [] >>");
    let at = pdf.out.len();
    let text = format!(
        "xref\n0 9\n0000000000 65535 f\r\n{:010} 00000 n\r\n{:010} 00000 n\r\ntrailer\n<< /Size 3 /Root 1 0 R >>\nstartxref\n{at}\n%%EOF\n",
        pdf.offsets[0].1, pdf.offsets[1].1
    );
    pdf.out.extend_from_slice(text.as_bytes());
    let doc = open(&pdf.out).unwrap();
    assert!(!doc.repaired());
}

/// A budget for what a caller decodes, apart from the document's.
fn scratch() -> Budget {
    Budget::new(64 << 20).unwrap()
}

#[test]
fn null_is_the_one_null_and_absent() {
    let mut pdf = Pdf::new();
    pdf.obj(1, "<< /Type /Catalog /Pages 2 0 R >>")
        .obj(2, "<< /Type /Pages /Kids [3 0 R] >>")
        .obj(3, "<< /Type /Page /Contents 4 0 R /UserUnit 2.5 >>")
        .stream(4, "/Filter null /DecodeParms null /F null", b"q Q");
    pdf.table("<< /Size 5 /Root 1 0 R /Encrypt null >>", 0);
    let mut doc = open(&pdf.out).unwrap();
    let cancel = AtomicBool::new(false);
    let mut effort = effort(&cancel);
    let page = doc.page(0).unwrap();
    assert_eq!(page.user_unit, 2.5);
    let contents = doc.get(page.dict, b"Contents", &mut effort).unwrap();
    let data = doc
        .stream(contents, 1 << 20, &scratch(), &mut effort)
        .unwrap()
        .unwrap();
    assert_eq!(data.bytes(), b"q Q");
}

#[test]
fn a_stray_value_in_a_dictionary_drops_alone() {
    let mut pdf = Pdf::new();
    pdf.obj(1, "<< /Type /Catalog /Pages 2 0 R >>")
        .obj(2, "<< /Type /Pages /Bad 99999999999 0 R /Kids [3 0 R] >>")
        .obj(3, "<< /Type /Page >>");
    pdf.table("<< /Size 4 /Root 1 0 R >>", 0);
    let doc = open(&pdf.out).unwrap();
    assert_eq!(doc.page_count(), 1);
}

#[test]
fn an_older_trailer_naming_encryption_is_enough() {
    let mut pdf = Pdf::new();
    pdf.obj(1, "<< /Type /Catalog /Pages 2 0 R >>")
        .obj(2, "<< /Type /Pages /Kids [] >>")
        .obj(3, "<< /Filter /Standard >>");
    let first = pdf.table("<< /Size 4 /Root 1 0 R /Encrypt 3 0 R >>", 0);
    let from = pdf.offsets.len();
    pdf.obj(2, "<< /Type /Pages /Kids [] /Count 0 >>");
    pdf.table(&format!("<< /Size 4 /Root 1 0 R /Prev {first} >>"), from);
    assert_eq!(open(&pdf.out).err(), Some(Error::Encrypted));
}

#[test]
fn a_repair_met_seeking_the_catalog_reads_its_new_root() {
    // The table's trailer names object 9, whose entry points at object
    // 1; a later trailer, appended with no section, names object 1.
    let mut pdf = Pdf::new();
    pdf.obj(1, "<< /Type /Catalog /Pages 2 0 R >>")
        .obj(2, "<< /Type /Pages /Kids [3 0 R] >>")
        .obj(3, "<< /Type /Page >>");
    let at1 = pdf.offsets[0].1;
    let at = pdf.out.len();
    let mut text = String::from("xref\n0 10\n0000000000 65535 f\r\n");
    for num in 1..10 {
        let offset = match num {
            1..=3 => pdf.offsets[num - 1].1,
            9 => at1,
            _ => 0,
        };
        let kind = if offset == 0 { 'f' } else { 'n' };
        text += &format!("{offset:010} 00000 {kind}\r\n");
    }
    text += &format!("trailer\n<< /Size 10 /Root 9 0 R >>\nstartxref\n{at}\n%%EOF\n");
    text += "trailer\n<< /Root 1 0 R >>\n";
    pdf.out.extend_from_slice(text.as_bytes());
    let doc = open(&pdf.out).unwrap();
    assert!(doc.repaired());
    assert_eq!(doc.page_count(), 1);
}

#[test]
fn a_repair_stopped_by_work_can_be_made_again() {
    let mut pdf = two_pages();
    // Object 5's entry points at object 3; nothing reads 5 at open.
    let at3 = pdf.offsets.iter().find(|e| e.0 == 3).unwrap().1;
    let at5 = pdf.offsets.iter().find(|e| e.0 == 5).unwrap().1;
    let from = format!("{at5:010} 00000 n");
    let table = pdf.out.windows(5).position(|w| w == b"xref\n").unwrap();
    let pos = table
        + pdf.out[table..]
            .windows(from.len())
            .position(|w| w == from.as_bytes())
            .unwrap();
    pdf.out[pos..pos + from.len()].copy_from_slice(format!("{at3:010} 00000 n").as_bytes());
    let mut doc = open(&pdf.out).unwrap();
    assert!(!doc.repaired());
    let cancel = AtomicBool::new(false);
    let mut short = Effort::new(50, &cancel);
    assert_eq!(doc.resolve_ref(5, &mut short).err(), Some(Error::Work));
    assert!(!doc.repaired());
    let mut effort = effort(&cancel);
    let value = doc.resolve_ref(5, &mut effort).unwrap();
    assert!(doc.repaired());
    let data = doc
        .stream(value, 1 << 20, &scratch(), &mut effort)
        .unwrap()
        .unwrap();
    assert_eq!(data.bytes(), b"0 0 m 10 10 l S");
    check_two_pages(&doc);
}

#[test]
fn encryption_a_repair_finds_in_the_page_walk_refuses_the_document() {
    let mut pdf = two_pages();
    // Object 4's entry points at object 3, and a trailer appended with no
    // section names /Encrypt: the walk's repair finds it.
    let at3 = pdf.offsets.iter().find(|e| e.0 == 3).unwrap().1;
    let at4 = pdf.offsets.iter().find(|e| e.0 == 4).unwrap().1;
    let from = format!("{at4:010} 00000 n");
    let table = pdf.out.windows(5).position(|w| w == b"xref\n").unwrap();
    let pos = table
        + pdf.out[table..]
            .windows(from.len())
            .position(|w| w == from.as_bytes())
            .unwrap();
    pdf.out[pos..pos + from.len()].copy_from_slice(format!("{at3:010} 00000 n").as_bytes());
    pdf.out
        .extend_from_slice(b"trailer\n<< /Root 1 0 R /Encrypt << /Filter /Standard >> >>\n");
    assert_eq!(open(&pdf.out).err(), Some(Error::Encrypted));
}

#[test]
fn a_null_root_falls_back_to_an_older_trailer() {
    let mut pdf = two_pages();
    let first = pdf.out.windows(9).rposition(|w| w == b"startxref").unwrap();
    let prev: usize = std::str::from_utf8(&pdf.out[first + 10..])
        .unwrap()
        .lines()
        .next()
        .unwrap()
        .parse()
        .unwrap();
    let from = pdf.offsets.len();
    pdf.obj(6, "(unused)");
    pdf.table(&format!("<< /Size 7 /Root null /Prev {prev} >>"), from);
    let doc = open(&pdf.out).unwrap();
    assert!(!doc.repaired());
    check_two_pages(&doc);
}

#[test]
fn a_hybrid_files_stream_naming_encryption_refuses_it() {
    let data = compressed_with(true, "/Encrypt << /Filter /Standard >>");
    assert_eq!(open(&data).err(), Some(Error::Encrypted));
    let data = compressed_with(false, "/Encrypt << /Filter /Standard >>");
    assert_eq!(open(&data).err(), Some(Error::Encrypted));
}

#[test]
fn a_repair_that_does_not_finish_leaves_no_objects_behind() {
    let mut pdf = two_pages();
    let at3 = pdf.offsets.iter().find(|e| e.0 == 3).unwrap().1;
    let at5 = pdf.offsets.iter().find(|e| e.0 == 5).unwrap().1;
    let from = format!("{at5:010} 00000 n");
    let table = pdf.out.windows(5).position(|w| w == b"xref\n").unwrap();
    let pos = table
        + pdf.out[table..]
            .windows(from.len())
            .position(|w| w == from.as_bytes())
            .unwrap();
    pdf.out[pos..pos + from.len()].copy_from_slice(format!("{at3:010} 00000 n").as_bytes());
    let budget = Budget::new(64 << 20).unwrap();
    let cancel = AtomicBool::new(false);
    let mut effort = Effort::new(1 << 32, &cancel);
    let mut doc = Document::open(&pdf.out, &budget, 1 << 20, &mut effort).unwrap();
    // Enough to scan the file and read some objects, not to finish:
    // the same failure again and again holds no more than the first.
    let mut held = None;
    for _ in 0..20 {
        let mut short = Effort::new(1000, &cancel);
        assert_eq!(doc.resolve_ref(5, &mut short).err(), Some(Error::Work));
        assert!(!doc.repaired());
        let used = budget.used();
        assert!(
            held.is_none_or(|first| used <= first),
            "{used} past {held:?}"
        );
        held.get_or_insert(used);
    }
    let value = doc.resolve_ref(5, &mut effort).unwrap();
    assert!(matches!(doc.object(value), Object::Stream(_)));
}

#[test]
fn a_catalog_whose_pages_entry_is_freed_repairs() {
    let mut pdf = two_pages();
    let at2 = pdf.offsets.iter().find(|e| e.0 == 2).unwrap().1;
    let from = format!("{at2:010} 00000 n");
    let table = pdf.out.windows(5).position(|w| w == b"xref\n").unwrap();
    let pos = table
        + pdf.out[table..]
            .windows(from.len())
            .position(|w| w == from.as_bytes())
            .unwrap();
    pdf.out[pos..pos + from.len()].copy_from_slice(b"0000000000 00000 f");
    let doc = open(&pdf.out).unwrap();
    assert!(doc.repaired());
    check_two_pages(&doc);
}

#[test]
fn a_resolution_stopped_by_work_keeps_nothing() {
    // A stream whose length is wrong, so reading it searches for its end.
    let mut pdf = Pdf::new();
    pdf.obj(1, "<< /Type /Catalog /Pages 2 0 R >>")
        .obj(2, "<< /Type /Pages /Kids [] >>");
    let text = "t".repeat(3000);
    let mut body = format!("<< /Length 1 /A ({text}) /B [1 2 3] >>\nstream\n").into_bytes();
    body.extend_from_slice(&[b'x'; 4000]);
    body.extend_from_slice(b"\nendstream");
    pdf.obj_bytes(3, &body);
    pdf.table("<< /Size 4 /Root 1 0 R >>", 0);
    let budget = Budget::new(64 << 20).unwrap();
    let cancel = AtomicBool::new(false);
    let mut effort = Effort::new(1 << 32, &cancel);
    let mut doc = Document::open(&pdf.out, &budget, 1 << 20, &mut effort).unwrap();
    let mut held = None;
    for _ in 0..20 {
        let mut short = Effort::new(4000, &cancel);
        assert_eq!(doc.resolve_ref(3, &mut short).err(), Some(Error::Work));
        let used = budget.used();
        assert!(
            held.is_none_or(|first| used <= first),
            "{used} past {held:?}"
        );
        held.get_or_insert(used);
    }
    let value = doc.resolve_ref(3, &mut effort).unwrap();
    let Object::Stream(stream) = doc.object(value) else {
        panic!("not a stream")
    };
    assert_eq!(stream.raw_len(), 4000);
    assert_eq!(
        doc.get(stream.dict(), b"Length", &mut effort)
            .map(|v| doc.number(v)),
        Ok(Some(1.0))
    );
}

#[test]
fn encryption_found_after_open_stops_every_later_read() {
    let mut pdf = two_pages();
    let at3 = pdf.offsets.iter().find(|e| e.0 == 3).unwrap().1;
    let at5 = pdf.offsets.iter().find(|e| e.0 == 5).unwrap().1;
    let from = format!("{at5:010} 00000 n");
    let table = pdf.out.windows(5).position(|w| w == b"xref\n").unwrap();
    let pos = table
        + pdf.out[table..]
            .windows(from.len())
            .position(|w| w == from.as_bytes())
            .unwrap();
    pdf.out[pos..pos + from.len()].copy_from_slice(format!("{at3:010} 00000 n").as_bytes());
    pdf.out
        .extend_from_slice(b"trailer\n<< /Root 1 0 R /Encrypt << /Filter /Standard >> >>\n");
    let mut doc = open(&pdf.out).unwrap();
    let cancel = AtomicBool::new(false);
    let mut effort = effort(&cancel);
    let page = doc.page(0).unwrap();
    let resources = page.resources;
    assert_eq!(
        doc.resolve_ref(5, &mut effort).err(),
        Some(Error::Encrypted)
    );
    assert_eq!(
        doc.resolve(resources, &mut effort).err(),
        Some(Error::Encrypted)
    );
    assert_eq!(
        doc.get(page.dict, b"Contents", &mut effort).err(),
        Some(Error::Encrypted)
    );
    // An absent key is no way past it either.
    assert_eq!(
        doc.get(page.dict, b"NoSuchKey", &mut effort).err(),
        Some(Error::Encrypted)
    );
}

#[test]
fn a_broken_entry_met_inside_another_read_is_not_cached_as_null() {
    // Stream 3's /Length is object 9, whose entry points at object 1.
    // Reading 3 meets 9 inside it and finds its end by `endstream`; 9
    // itself, asked for afterwards, still repairs rather than reading as
    // a null cached on the way.
    let mut pdf = Pdf::new();
    pdf.obj(1, "<< /Type /Catalog /Pages 2 0 R >>")
        .obj(2, "<< /Type /Pages /Kids [] >>")
        .obj_bytes(3, b"<< /Length 9 0 R >>\nstream\nq Q\nendstream")
        .obj(9, "3");
    let at1 = pdf.offsets[0].1;
    pdf.offsets.retain(|e| e.0 != 9);
    pdf.offsets.push((9, at1));
    pdf.table("<< /Size 10 /Root 1 0 R >>", 0);
    let mut doc = open(&pdf.out).unwrap();
    assert!(!doc.repaired());
    let cancel = AtomicBool::new(false);
    let mut effort = effort(&cancel);
    let stream = doc.resolve_ref(3, &mut effort).unwrap();
    let data = doc
        .stream(stream, 1 << 20, &scratch(), &mut effort)
        .unwrap()
        .unwrap();
    assert_eq!(data.bytes(), b"q Q");
    let length = doc.resolve_ref(9, &mut effort).unwrap();
    assert!(doc.repaired());
    assert_eq!(doc.object(length), Object::Int(3));
}

#[test]
fn a_cross_reference_stream_ending_at_an_image_filter_is_no_index() {
    // Hex-decoded, its rows would read; but a chain that ends at DCT is
    // an image's, and the reader parses no image as its own data.
    let mut data = compressed(false);
    let from = b"/Filter /ASCIIHexDecode";
    let at = data.windows(from.len()).position(|w| w == from).unwrap();
    data.splice(at..at + from.len(), b"/Filter [/AHx /DCT]".iter().copied());
    let doc = open(&data).unwrap();
    assert!(doc.repaired());
    assert_eq!(doc.page_count(), 2);
}

#[test]
fn a_page_reached_again_through_an_alias_is_one_page() {
    let mut pdf = Pdf::new();
    pdf.obj(1, "<< /Type /Catalog /Pages 2 0 R >>")
        .obj(2, "<< /Type /Pages /Kids [3 0 R 10 0 R 11 0 R] >>")
        .obj(3, "<< /Type /Page >>")
        .obj(10, "3 0 R")
        .obj(11, "2 0 R");
    pdf.table("<< /Size 12 /Root 1 0 R >>", 0);
    let doc = open(&pdf.out).unwrap();
    assert_eq!(doc.page_count(), 1);
}

#[test]
fn repair_takes_trailer_only_as_a_keyword() {
    let mut pdf = Pdf::new();
    pdf.obj(1, "<< /Type /Catalog /Pages 2 0 R >>")
        .obj(2, "<< /Type /Pages /Kids [3 0 R] >>")
        .obj(3, "<< /Type /Page >>")
        .obj(
            4,
            "<< /trailer << /Root 9 0 R /Encrypt << >> >> /x (atrailer<< /Encrypt 1 >>) >>",
        );
    let doc = open(&pdf.out).unwrap();
    assert!(doc.repaired());
    assert_eq!(doc.page_count(), 1);
}

#[test]
fn repair_finds_a_catalog_kept_in_an_object_stream() {
    let mut pdf = Pdf::new();
    let members = [
        "<< /Type /Catalog /Pages 2 0 R >>",
        "<< /Type /Pages /Kids [3 0 R] >>",
        "<< /Type /Page /MediaBox [0 0 7 7] >>",
    ];
    let mut header = String::new();
    let mut body = String::new();
    for (i, member) in members.iter().enumerate() {
        header += &format!("{} {} ", i + 1, body.len());
        body += member;
        body += "\n";
    }
    let first = header.len();
    pdf.stream(
        5,
        &format!("/Type /ObjStm /N 3 /First {first}"),
        format!("{header}{body}").as_bytes(),
    );
    let doc = open(&pdf.out).unwrap();
    assert!(doc.repaired());
    assert_eq!(doc.page_count(), 1);
    assert_eq!(doc.page(0).unwrap().media_box.x1, 7.0);
}

#[test]
fn an_external_file_entry_that_resolves_to_null_is_absent() {
    let mut pdf = Pdf::new();
    pdf.obj(1, "<< /Type /Catalog /Pages 2 0 R >>")
        .obj(2, "<< /Type /Pages /Kids [] >>")
        .stream(3, "/F 9 0 R", b"q Q")
        .obj(9, "null");
    pdf.table("<< /Size 10 /Root 1 0 R >>", 0);
    let mut doc = open(&pdf.out).unwrap();
    let cancel = AtomicBool::new(false);
    let mut effort = effort(&cancel);
    let value = doc.resolve_ref(3, &mut effort).unwrap();
    let data = doc
        .stream(value, 1 << 20, &scratch(), &mut effort)
        .unwrap()
        .unwrap();
    assert_eq!(data.bytes(), b"q Q");
}

#[test]
fn a_chain_of_as_many_references_as_the_bound_resolves() {
    let mut pdf = Pdf::new();
    pdf.obj(1, "<< /Type /Catalog /Pages 20 0 R >>");
    // 20 -> 21 -> ... -> 27, the pages node: eight references.
    for num in 20..27 {
        pdf.obj(num, &format!("{} 0 R", num + 1));
    }
    pdf.obj(27, "<< /Type /Pages /Kids [3 0 R] >>")
        .obj(3, "<< /Type /Page >>");
    pdf.table("<< /Size 28 /Root 1 0 R >>", 0);
    let doc = open(&pdf.out).unwrap();
    assert!(!doc.repaired());
    assert_eq!(doc.page_count(), 1);
}

#[test]
fn a_stream_typed_as_a_catalog_is_not_one() {
    let mut pdf = Pdf::new();
    pdf.obj(1, "<< /Type /Catalog /Pages 2 0 R >>")
        .obj(2, "<< /Type /Pages /Kids [3 0 R] >>")
        .obj(3, "<< /Type /Page >>")
        .stream(4, "/Type /Catalog", b"not a catalog");
    let doc = open(&pdf.out).unwrap();
    assert!(doc.repaired());
    assert_eq!(doc.page_count(), 1);
}

#[test]
fn filters_after_an_image_filter_and_other_predictors_are_not_read() {
    let mut pdf = Pdf::new();
    pdf.obj(1, "<< /Type /Catalog /Pages 2 0 R >>")
        .obj(2, "<< /Type /Pages /Kids [] >>")
        .stream(3, "/Filter [/DCTDecode /NoSuchFilter]", b"jpeg")
        .stream(
            4,
            "/Filter /FlateDecode /DecodeParms << /Predictor 5 /Colors 999 >>",
            &[1, 3, 0, 252, 255, b'a', b'b', b'c'],
        );
    pdf.table("<< /Size 5 /Root 1 0 R >>", 0);
    let mut doc = open(&pdf.out).unwrap();
    let cancel = AtomicBool::new(false);
    let mut effort = effort(&cancel);
    let value = doc.resolve_ref(3, &mut effort).unwrap();
    let image = doc
        .stream(value, 1 << 20, &scratch(), &mut effort)
        .unwrap()
        .unwrap();
    assert_eq!(image.image.map(|i| i.0), Some(ImageFilter::Dct));
    let value = doc.resolve_ref(4, &mut effort).unwrap();
    let data = doc
        .stream(value, 1 << 20, &scratch(), &mut effort)
        .unwrap()
        .unwrap();
    assert_eq!(data.bytes(), b"abc");
}
