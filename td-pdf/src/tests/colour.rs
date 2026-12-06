//! Colour spaces to the colour a device is given, and functions on their
//! own, each against a value worked out by hand.

use super::content::{page, record, Call};
use super::*;
use crate::function::Context;
use crate::{Missing, Rgba, Value};

/// The fill colour of the page's one fill of `content` after `space` is
/// named `/S` in its resources.
fn fill(space: &str, colour: &str, extra: &[(u32, &str)]) -> (Rgba, Missing) {
    let content = format!("/S cs {colour} 0 0 1 1 re f");
    let (calls, missing) = record(&page(
        8,
        content.as_bytes(),
        &format!("/ColorSpace << /S {space} >>"),
        extra,
    ));
    match &calls[..] {
        [Call::Fill(_, _, _, c)] => (*c, missing),
        other => panic!("{other:?}"),
    }
}

fn near(c: Rgba, rgb: [f32; 3]) -> bool {
    (c.r - rgb[0]).abs() < 2e-3 && (c.g - rgb[1]).abs() < 2e-3 && (c.b - rgb[2]).abs() < 2e-3
}

#[test]
fn cal_spaces_are_their_device_spaces() {
    let (c, missing) = fill(
        "[/CalRGB << /WhitePoint [0.95 1 1.09] >>]",
        "0.2 0.4 0.6 sc",
        &[],
    );
    assert!(
        near(c, [0.2, 0.4, 0.6]) && missing.is_none(),
        "{c:?} {missing:?}"
    );
    let (c, _) = fill("[/CalGray << /WhitePoint [0.95 1 1.09] >>]", "0.3 sc", &[]);
    assert!(near(c, [0.3; 3]));
}

#[test]
fn icc_based_reads_its_alternate_else_its_component_count() {
    let icc = |dict: &str| (5, format!("stream:{dict}|profile")).1;
    let extra = [(5, icc("/N 3").leak() as &str)];
    let (c, _) = fill("[/ICCBased 5 0 R]", "0.1 0.2 0.3 sc", &extra);
    assert!(near(c, [0.1, 0.2, 0.3]));
    let extra = [(5, icc("/N 1 /Alternate /DeviceGray").leak() as &str)];
    let (c, _) = fill("[/ICCBased 5 0 R]", "0.7 sc", &extra);
    assert!(near(c, [0.7; 3]));
    // An alternate of the wrong count is passed over for /N's space.
    let extra = [(5, icc("/N 4 /Alternate /DeviceRGB").leak() as &str)];
    let (c, _) = fill("[/ICCBased 5 0 R]", "0 0 0 1 sc", &extra);
    assert!(near(c, [0.0; 3]));
    // An /N that is not 1, 3 or 4 is no space.
    let extra = [(5, icc("/N 2").leak() as &str)];
    let (_, missing) = fill("[/ICCBased 5 0 R]", "0 0 sc", &extra);
    assert!(missing.contains(Missing::COLOUR));
}

#[test]
fn lab_is_drawn_through_xyz() {
    // L* 100 is the white point, white; 0 is black; 50 with neither a*
    // nor b* is the grey whose luminance is 0.1842, 0.4664 encoded.
    let lab = "[/Lab << /WhitePoint [0.9642 1 0.8249] >>]";
    let (white, _) = fill(lab, "100 0 0 sc", &[]);
    assert!(near(white, [1.0; 3]), "{white:?}");
    let (black, _) = fill(lab, "0 0 0 sc", &[]);
    assert!(near(black, [0.0; 3]), "{black:?}");
    let (grey, _) = fill(lab, "50 0 0 sc", &[]);
    assert!(near(grey, [0.4664; 3]), "{grey:?}");
    // A positive a* is red over green; b* past the range is held to it.
    let (red, _) = fill(lab, "50 80 0 sc", &[]);
    assert!(red.r > grey.r && red.g < grey.g, "{red:?}");
    let (held, _) = fill(
        "[/Lab << /WhitePoint [0.9642 1 0.8249] /Range [-10 10 -10 10] >>]",
        "50 0 99 sc",
        &[],
    );
    let (ten, _) = fill(lab, "50 0 10 sc", &[]);
    assert!(near(held, [ten.r, ten.g, ten.b]));
}

#[test]
fn indexed_reads_its_table_by_index() {
    // Two RGB entries: red, then blue.
    let space = "[/Indexed /DeviceRGB 1 <ff0000 0000ff>]";
    let (first, _) = fill(space, "0 sc", &[]);
    let (second, _) = fill(space, "1 sc", &[]);
    let (clamped, _) = fill(space, "7 sc", &[]);
    assert!(near(first, [1.0, 0.0, 0.0]) && near(second, [0.0, 0.0, 1.0]));
    assert_eq!(clamped, second);
    // The table in a stream, and its first entry the initial colour.
    let extra = [(5, "stream:/Filter /ASCIIHexDecode|00ff00 ffffff>")];
    let (c, _) = fill("[/Indexed /DeviceRGB 1 5 0 R]", "1 sc", &extra);
    assert!(near(c, [1.0; 3]));
    let (calls, _) = record(&page(
        8,
        b"/S cs 0 0 1 1 re f",
        "/ColorSpace << /S [/Indexed /DeviceRGB 1 5 0 R] >>",
        &extra,
    ));
    assert!(matches!(&calls[..], [Call::Fill(_, _, _, c)] if near(*c, [0.0, 1.0, 0.0])));
    // Over Lab: bytes onto L* 0..100 and a* and b* onto the range.
    let (c, _) = fill(
        "[/Indexed [/Lab << /WhitePoint [0.9642 1 0.8249] >>] 0 <ff8080>]",
        "0 sc",
        &[],
    );
    // 0x80 is a* and b* of 0.39, a hair from neutral: near white.
    assert!(c.r > 0.99 && c.g > 0.99 && c.b > 0.99, "{c:?}");
    // A table too short for its index is no colour.
    let (_, missing) = fill("[/Indexed /DeviceRGB 3 <ff0000>]", "2 sc", &[]);
    assert!(missing.contains(Missing::COLOUR));
}

#[test]
fn separation_and_device_n_go_through_their_tint_transforms() {
    // Black ink by a type 2 function into CMYK: half tint is half grey.
    let ink = "<< /FunctionType 2 /Domain [0 1] /C0 [0 0 0 0] /C1 [0 0 0 1] /N 1 >>";
    let space = format!("[/Separation /Black /DeviceCMYK {ink}]");
    let (half, missing) = fill(&space, "0.5 sc", &[]);
    assert!(
        near(half, [0.5; 3]) && missing.is_none(),
        "{half:?} {missing:?}"
    );
    // The initial tint is full: black.
    let (calls, _) = record(&page(
        8,
        b"/S cs 0 0 1 1 re f",
        &format!("/ColorSpace << /S {space} >>"),
        &[],
    ));
    assert!(matches!(&calls[..], [Call::Fill(_, _, _, c)] if near(*c, [0.0; 3])));
    // Two colorants by a calculator into RGB: red from the first, blue
    // from the second.
    let extra = [(
        5,
        "stream:/FunctionType 4 /Domain [0 1 0 1] /Range [0 1 0 1 0 1]|{ 0 exch }",
    )];
    let (c, _) = fill(
        "[/DeviceN [/A /B] /DeviceRGB 5 0 R]",
        "0.25 0.75 scn",
        &extra,
    );
    assert!(near(c, [0.25, 0.0, 0.75]), "{c:?}");
    // A transform whose outputs are not the alternate's is no colour.
    let (_, missing) = fill(
        "[/Separation /X /DeviceRGB << /FunctionType 2 /Domain [0 1] /N 1 >>]",
        "1 sc",
        &[],
    );
    assert!(missing.contains(Missing::COLOUR));
    // The wrong number of components skips the operator.
    let (_, missing) = fill(&space, "0.5 0.5 sc", &[]);
    assert!(missing.contains(Missing::OPERATOR));
}

#[test]
fn a_space_within_itself_ends_at_its_bound() {
    let extra = [(5, "[/Indexed 5 0 R 0 <00>]")];
    let (_, missing) = fill("5 0 R", "0 sc", &extra);
    assert!(missing.contains(Missing::COLOUR));
}

// ----------------------------------------------------------- functions

/// A document holding `function` as object 5, and its value.
fn function_doc(function: &str) -> Vec<u8> {
    let mut pdf = Pdf::new();
    pdf.obj(1, "<< /Type /Catalog /Pages 2 0 R /F 5 0 R /S 7 0 R >>")
        .obj(2, "<< /Type /Pages /Kids [3 0 R] /Count 1 >>")
        .obj(3, "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 8 8] >>");
    if let Some(rest) = function.strip_prefix("stream:") {
        let (dict, data) = rest.split_once('|').unwrap();
        pdf.stream(5, dict, data.as_bytes());
    } else {
        pdf.obj(5, function);
    }
    pdf.obj(
        6,
        "<< /FunctionType 2 /Domain [0 1] /C0 [0] /C1 [10] /N 1 >>",
    )
    .obj(
        7,
        "<< /FunctionType 3 /Domain [0 1] /Functions [7 0 R] /Encode [0 1] >>",
    );
    pdf.table("<< /Size 8 /Root 1 0 R >>", 0);
    pdf.out
}

/// The catalog's `key`, resolved: the functions are named there.
fn named(cx: &mut Context<'_, '_>, key: &[u8], effort: &mut Effort) -> Value {
    let catalog = cx.doc.catalog().unwrap();
    cx.doc.get(catalog, key, effort).unwrap()
}

fn evaluate(function: &str, inputs: &[f64]) -> Option<Vec<f64>> {
    let data = function_doc(function);
    let mut doc = open(&data).unwrap();
    let cancel = AtomicBool::new(false);
    let budget = scratch();
    let mut cx = Context {
        doc: &mut doc,
        budget: &budget,
        limit: 1 << 20,
    };
    let mut effort = effort(&cancel);
    let value = named(&mut cx, b"F", &mut effort);
    cx.evaluate(value, inputs, 0, &mut effort)
        .unwrap()
        .map(|out| out.as_slice().to_vec())
}

fn close(actual: Option<Vec<f64>>, expected: &[f64]) {
    let actual = actual.unwrap_or_else(|| panic!("no result for {expected:?}"));
    assert_eq!(actual.len(), expected.len(), "{actual:?}");
    for (a, e) in actual.iter().zip(expected) {
        assert!((a - e).abs() < 1e-9, "{actual:?} vs {expected:?}");
    }
}

#[test]
fn exponential_functions() {
    let f = "<< /FunctionType 2 /Domain [0 1] /C0 [1 0] /C1 [3 4] /N 2 >>";
    close(evaluate(f, &[0.5]), &[1.5, 1.0]);
    // Inputs are held to the domain, outputs to the range.
    close(evaluate(f, &[7.0]), &[3.0, 4.0]);
    let ranged = "<< /FunctionType 2 /Domain [0 1] /Range [0 2 0 2] /C0 [1 0] /C1 [3 4] /N 1 >>";
    close(evaluate(ranged, &[1.0]), &[2.0, 2.0]);
    // C0 and C1 default to 0 and 1.
    close(
        evaluate("<< /FunctionType 2 /Domain [0 1] /N 1 >>", &[0.25]),
        &[0.25],
    );
    // Mismatched C0 and C1, or a second input, are no function.
    assert_eq!(
        evaluate(
            "<< /FunctionType 2 /Domain [0 1] /C0 [0 0] /C1 [1] /N 1 >>",
            &[0.5]
        ),
        None
    );
    assert_eq!(
        evaluate("<< /FunctionType 2 /Domain [0 1 0 1] /N 1 >>", &[0.5, 0.5]),
        None
    );
}

#[test]
fn stitching_functions() {
    // Below 0.5 the first function over Encode [1 0], from 0.5 the
    // second over [0 1].
    let f = "<< /FunctionType 3 /Domain [0 1] /Functions [6 0 R 6 0 R] /Bounds [0.5] /Encode [1 0 0 1] >>";
    close(evaluate(f, &[0.0]), &[10.0]);
    close(evaluate(f, &[0.25]), &[5.0]);
    close(evaluate(f, &[0.5]), &[0.0]);
    close(evaluate(f, &[1.0]), &[10.0]);
    // Bounds and Encode of the wrong length are no function; one that
    // stitches itself ends at the depth bound.
    assert_eq!(
        evaluate(
            "<< /FunctionType 3 /Domain [0 1] /Functions [6 0 R 6 0 R] /Encode [0 1 0 1] >>",
            &[0.5]
        ),
        None
    );
    let data = function_doc("<< /FunctionType 2 /Domain [0 1] /N 1 >>");
    let mut doc = open(&data).unwrap();
    let cancel = AtomicBool::new(false);
    let budget = scratch();
    let mut cx = Context {
        doc: &mut doc,
        budget: &budget,
        limit: 1 << 20,
    };
    let mut effort = effort(&cancel);
    let seven = named(&mut cx, b"S", &mut effort);
    assert!(cx
        .evaluate(seven, &[0.5], 0, &mut effort)
        .unwrap()
        .is_none());
}

#[test]
fn sampled_functions() {
    // Three 8-bit samples, 0, 128 and 255, over 0..1.
    let one = "stream:/FunctionType 0 /Domain [0 1] /Range [0 1] /Size [3] /BitsPerSample 8 /Filter /ASCIIHexDecode|0080ff>";
    close(evaluate(one, &[0.0]), &[0.0]);
    close(evaluate(one, &[0.25]), &[64.0 / 255.0]);
    close(evaluate(one, &[1.0]), &[1.0]);
    // Two inputs, 2x2 samples of 4 bits: bilinear at the centre.
    let two = "stream:/FunctionType 0 /Domain [0 1 0 1] /Range [0 15] /Size [2 2] /BitsPerSample 4 /Decode [0 15] /Filter /ASCIIHexDecode|0f3c>";
    close(
        evaluate(two, &[0.5, 0.5]),
        &[(0.0 + 15.0 + 3.0 + 12.0) / 4.0],
    );
    close(evaluate(two, &[1.0, 0.0]), &[15.0]);
    close(evaluate(two, &[0.0, 1.0]), &[3.0]);
    // Encode and Decode reshape the axes.
    let encoded = "stream:/FunctionType 0 /Domain [0 1] /Range [0 1] /Size [3] /BitsPerSample 8 /Encode [2 0] /Decode [1 0] /Filter /ASCIIHexDecode|0080ff>";
    close(evaluate(encoded, &[0.0]), &[0.0]);
    close(evaluate(encoded, &[1.0]), &[1.0]);
    // Too few samples for the table, or a size of zero, are no function.
    let short = "stream:/FunctionType 0 /Domain [0 1] /Range [0 1] /Size [4] /BitsPerSample 8 /Filter /ASCIIHexDecode|0080ff>";
    assert_eq!(evaluate(short, &[0.5]), None);
    let zero = "stream:/FunctionType 0 /Domain [0 1] /Range [0 1] /Size [0] /BitsPerSample 8|x";
    assert_eq!(evaluate(zero, &[0.5]), None);
}

fn calc(program: &str, inputs: &[f64], outputs: usize) -> Option<Vec<f64>> {
    let domain = "0 1 ".repeat(inputs.len());
    let range = "-10000 10000 ".repeat(outputs);
    evaluate(
        &format!("stream:/FunctionType 4 /Domain [{domain}] /Range [{range}]|{program}"),
        inputs,
    )
}

#[test]
fn calculator_operators() {
    for (program, expected) in [
        ("{ pop 2 3 add 4 mul 1 sub }", 19.0),
        ("{ pop 7 2 div }", 3.5),
        ("{ pop 7 2 idiv }", 3.0),
        ("{ pop -7 2 mod }", -1.0),
        ("{ pop -2.5 abs 3 neg add }", -0.5),
        ("{ pop 2.5 round 2.4 round add }", 5.0),
        ("{ pop -2.5 round }", -2.0),
        ("{ pop 2.7 truncate -2.7 floor add 2.2 ceiling add }", 2.0),
        ("{ pop 2.9 cvi }", 2.0),
        ("{ pop 16 sqrt }", 4.0),
        ("{ pop 30 sin }", 0.5),
        ("{ pop 60 cos }", 0.5),
        ("{ pop 1 1 atan }", 45.0),
        ("{ pop -1 0 atan }", 270.0),
        ("{ pop 2 10 exp }", 1024.0),
        ("{ pop 1000 log }", 3.0),
        ("{ pop 1 ln }", 0.0),
        ("{ pop 1 4 bitshift -1 bitshift }", 8.0),
        ("{ pop 6 3 and 1 or 4 xor }", 7.0),
        ("{ pop 1 2 3 3 1 roll pop pop }", 3.0),
        ("{ pop 1 2 3 2 index add add add }", 7.0),
        ("{ pop 1 2 2 copy add add add }", 6.0),
        ("{ pop 1 2 exch sub }", 1.0),
        ("{ 0.5 gt { 10 } { 20 } ifelse }", 20.0),
        ("{ 0.5 le { 10 } if }", 10.0),
        ("{ pop 1 2 eq true eq not { 5 } { 6 } ifelse }", 5.0),
    ] {
        close(calc(program, &[0.25], 1), &[expected]);
    }
}

#[test]
fn calculator_errors_are_no_result() {
    for program in [
        "{ pop 1 0 div }",
        "{ pop 1.5 2 idiv }",
        "{ pop -1 sqrt }",
        "{ pop 0 ln }",
        "{ pop 0 0 atan }",
        "{ pop add }",
        "{ pop true }",
        "{ pop 1 frobnicate }",
        "{ pop 1 } 2",
        "{ pop 1",
        "pop 1 }",
        "{ pop 1 true { 2 } }",
    ] {
        assert_eq!(calc(program, &[0.5], 1), None, "{program}");
    }
    // A stack past MAX_CALC_STACK, and steps past MAX_CALC_STEPS.
    let deep = format!("{{ {} }}", "1 ".repeat(crate::MAX_CALC_STACK + 1));
    assert_eq!(calc(&deep, &[0.5], 1), None);
    let long = format!("{{ {} }}", "1 pop ".repeat(crate::MAX_CALC_STEPS));
    assert_eq!(calc(&long, &[0.5], 1), None);
    let just = format!("{{ {} }}", "1 pop ".repeat(crate::MAX_CALC_STEPS / 2 - 1));
    close(calc(&just, &[0.5], 1), &[0.5]);
}

#[test]
fn mutated_programs_end() {
    let program = "{ dup 0.5 gt { 2 mul 1 exch sub } { 3 1 roll pop } ifelse 4 copy pop pop pop 1 2 index atan sin }";
    let mut seed = 0x9e37_79b9u64;
    for _ in 0..3000 {
        let mut bytes = program.as_bytes().to_vec();
        for _ in 0..3 {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            let at = (seed % bytes.len() as u64) as usize;
            let table = b"{}0123456789.- abdegilmnoprstux";
            bytes[at] = table[(seed >> 32) as usize % table.len()];
        }
        let _ = calc(&String::from_utf8_lossy(&bytes), &[0.75], 2);
    }
}

#[test]
fn budget_and_work_refuse_colour_by_name() {
    let resources = "/ColorSpace << /S [/Separation /Ink /DeviceGray 5 0 R] /N [/DeviceN [/A /B] /DeviceRGB 6 0 R] >>";
    let extra = [
        (5, "stream:/FunctionType 0 /Domain [0 1] /Range [0 1] /Size [3] /BitsPerSample 8 /Filter /ASCIIHexDecode|0080ff>"),
        (6, "stream:/FunctionType 4 /Domain [0 1 0 1] /Range [0 1 0 1 0 1]|{ 2 copy add 3 1 roll }"),
    ];
    let data = page(
        8,
        b"/S cs 0.5 sc /N CS 0.2 0.4 SCN 0 0 1 1 re B",
        resources,
        &extra,
    );
    let mut doc = open(&data).unwrap();
    let page = doc.page(0).unwrap();
    let cancel = AtomicBool::new(false);
    let mut bytes = 1;
    loop {
        let Ok(budget) = Budget::new(bytes) else {
            bytes += 1;
            continue;
        };
        let mut recorder = super::content::Recorder::default();
        match doc.draw_page(&page, &mut recorder, &budget, 1 << 20, &mut effort(&cancel)) {
            Ok(missing) => {
                assert!(missing.is_none(), "{missing:?}");
                break;
            }
            Err(e) => assert_eq!(e, Error::Resources, "at {bytes}"),
        }
        bytes += 1;
    }
    let mut work = 0;
    loop {
        let mut recorder = super::content::Recorder::default();
        match doc.draw_page(
            &page,
            &mut recorder,
            &scratch(),
            1 << 20,
            &mut Effort::new(work, &cancel),
        ) {
            Ok(_) => break,
            Err(e) => assert_eq!(e, Error::Work, "at {work}"),
        }
        work += 1;
    }
}

#[test]
fn arrays_of_functions_take_one_output_each() {
    let two = "[<< /FunctionType 2 /Domain [0 1] /N 1 >> << /FunctionType 2 /Domain [0 1] /C0 [1] /C1 [0] /N 1 >>]";
    close(evaluate(two, &[0.25]), &[0.25, 0.75]);
    // A part of two outputs, and an empty array, are no function.
    let wide = "[<< /FunctionType 2 /Domain [0 1] /C0 [0 0] /C1 [1 1] /N 1 >>]";
    assert_eq!(evaluate(wide, &[0.5]), None);
    assert_eq!(evaluate("[]", &[0.5]), None);
}

#[test]
fn optional_arrays_that_are_there_are_read_whole() {
    for f in [
        // A range that is not pairs of numbers.
        "<< /FunctionType 2 /Domain [0 1] /Range [0 /x] /N 1 >>",
        // A range of the wrong length.
        "<< /FunctionType 2 /Domain [0 1] /Range [0 1 0 1] /N 1 >>",
        // C0 that is not an array.
        "<< /FunctionType 2 /Domain [0 1] /C0 1 /N 1 >>",
        // Bounds out of order, and outside the domain.
        "<< /FunctionType 3 /Domain [0 1] /Functions [6 0 R 6 0 R 6 0 R] /Bounds [0.6 0.4] /Encode [0 1 0 1 0 1] >>",
        "<< /FunctionType 3 /Domain [0 1] /Functions [6 0 R 6 0 R] /Bounds [2] /Encode [0 1 0 1] >>",
        // Bounds given to one function must be none.
        "<< /FunctionType 3 /Domain [0 1] /Functions [6 0 R] /Bounds [0.5] /Encode [0 1] >>",
    ] {
        assert_eq!(evaluate(f, &[0.5]), None, "{f}");
    }
    // Forty functions stitched: past 32, as a shading's stops are.
    let functions = "6 0 R ".repeat(40);
    let bounds: Vec<String> = (1..40)
        .map(|i| format!("{}", f64::from(i) / 40.0))
        .collect();
    let encode = "0 1 ".repeat(40);
    let many = format!(
        "<< /FunctionType 3 /Domain [0 1] /Functions [{functions}] /Bounds [{}] /Encode [{encode}] >>",
        bounds.join(" ")
    );
    close(evaluate(&many, &[0.5125]), &[5.0]);
}

#[test]
fn samples_of_every_width_are_read() {
    // Two samples at each width: 0 and the largest, so the midpoint is
    // half the range.
    for (bits, hex) in [
        (1, "40"),
        (2, "30"),
        (4, "0f"),
        (12, "000fff"),
        (16, "0000ffff"),
        (24, "000000ffffff"),
        (32, "00000000ffffffff"),
    ] {
        let f = format!(
            "stream:/FunctionType 0 /Domain [0 1] /Range [0 1] /Size [2] /BitsPerSample {bits} /Filter /ASCIIHexDecode|{hex}>"
        );
        close(evaluate(&f, &[0.0]), &[0.0]);
        close(evaluate(&f, &[1.0]), &[1.0]);
        close(evaluate(&f, &[0.5]), &[0.5]);
    }
}

#[test]
fn calculator_kinds_and_edges() {
    for (program, expected) in [
        // Logical right shift: a negative value shifted right is positive.
        ("{ pop -8 -1 bitshift 0 gt { 1 } { 0 } ifelse }", 1.0),
        // Integer arithmetic that overflows goes real; exponent literals.
        (
            "{ pop 9223372036854775807 1 add 1e18 gt { 1 } { 0 } ifelse }",
            1.0,
        ),
        ("{ pop 2.5E-1 }", 0.25),
        // Integers past 2^53 stay exact through cvi and comparison.
        ("{ pop 9007199254740993 cvi 9007199254740992 sub }", 1.0),
        (
            "{ pop 9007199254740993 9007199254740992 gt { 1 } { 0 } ifelse }",
            1.0,
        ),
        // A boolean beside a number is unequal, not an error.
        ("{ pop true 1 eq { 1 } { 0 } ifelse }", 0.0),
        ("{ pop true 1 ne { 1 } { 0 } ifelse }", 1.0),
        ("{ pop 2 cvr 1 ge 1 2 lt and { 1 } { 0 } ifelse }", 1.0),
        (
            "{ pop true false or false xor not { 1 } { 0 } ifelse }",
            0.0,
        ),
        // Half up, without rounding twice.
        // The double below 0.5, made in the calculator: the PDF lexer
        // reads long decimals to fewer digits.
        ("{ pop 0.5 6e-17 sub round }", 0.0),
        // A tiny negative angle is 0, not 360.
        ("{ pop -1e-20 1 atan }", 0.0),
    ] {
        close(calc(program, &[0.25], 1), &[expected]);
    }
    // An index past the stack is no result, whatever its size.
    assert_eq!(calc("{ pop 1 4294967295 index }", &[0.5], 1), None);
    assert_eq!(calc("{ pop 1 9223372036854775807 index }", &[0.5], 1), None);
    // Procedures nested past MAX_NESTING are no program.
    let deep = format!(
        "{{ pop {} 1 {} }}",
        "true { ".repeat(crate::MAX_NESTING + 2),
        "} if ".repeat(crate::MAX_NESTING + 2)
    );
    assert_eq!(calc(&deep, &[0.5], 1), None);
}

#[test]
fn colours_past_binary64_and_special_alternates_are_no_colour() {
    // A Lab range past what binary64 holds overflows: no colour, not NaN.
    // PDF has no exponent notation: the numbers are written out.
    let huge = format!("{}.0", "9".repeat(300));
    let (_, missing) = fill(
        &format!(
            "[/Lab << /WhitePoint [0.9642 1 0.8249] /Range [-{huge} {huge} -{huge} {huge}] >>]"
        ),
        &format!("50 {huge} -{huge} sc"),
        &[],
    );
    assert!(missing.contains(Missing::COLOUR), "{missing:?}");
    let (_, missing) = fill(
        &format!("[/Indexed [/Lab << /WhitePoint [0.9642 1 0.8249] /Range [-{huge} {huge} -{huge} {huge}] >>] 0 <000000>]"),
        "0 sc",
        &[],
    );
    assert!(missing.contains(Missing::COLOUR), "{missing:?}");
    // A Separation whose alternate is Indexed, and an Indexed over
    // Indexed, are no colour.
    let ink = "<< /FunctionType 2 /Domain [0 1] /N 1 >>";
    let (_, missing) = fill(
        &format!("[/Separation /X [/Indexed /DeviceGray 1 <00ff>] {ink}]"),
        "1 sc",
        &[],
    );
    assert!(missing.contains(Missing::COLOUR));
    let (_, missing) = fill(
        "[/Indexed [/Indexed /DeviceGray 1 <00ff>] 0 <00>]",
        "0 sc",
        &[],
    );
    assert!(missing.contains(Missing::COLOUR));
}

#[test]
fn an_icc_based_base_takes_its_range() {
    // Bytes onto /Range [0 0.5]: 255 is 0.5, drawn as grey.
    let extra = [(5, "stream:/N 1 /Range [0 0.5]|profile")];
    let (c, _) = fill("[/Indexed [/ICCBased 5 0 R] 0 <ff>]", "0 sc", &extra);
    assert!(near(c, [0.5; 3]), "{c:?}");
}

#[test]
fn none_colorants_mark_nothing() {
    let ink = "<< /FunctionType 2 /Domain [0 1] /N 1 >>";
    let resources = format!(
        "/ColorSpace << /S [/Separation /None /DeviceGray {ink}] /N [/DeviceN [/None /None] /DeviceGray 5 0 R] >>"
    );
    let extra = [(
        5,
        "stream:/FunctionType 4 /Domain [0 1 0 1] /Range [0 1]|{ pop }",
    )];
    // A fill, a stroke and a clip in each: only the clip reaches the device.
    for space in ["/S cs /S CS 1 sc 1 SC", "/N cs /N CS 1 1 sc 1 1 SC"] {
        let content = format!("{space} 0 0 1 1 re B q 0 0 2 2 re W n Q");
        let (calls, missing) = record(&page(8, content.as_bytes(), &resources, &extra));
        assert!(missing.is_none(), "{missing:?}");
        assert!(
            matches!(&calls[..], [Call::Push(..), Call::Pop]),
            "{calls:?}"
        );
    }
}

#[test]
fn spans_past_binary64_keep_results_within_it() {
    use crate::function::interpolate;
    let h = 1e308;
    // The middle of a domain whose width overflows.
    assert_eq!(interpolate(0.0, -h, h, 0.0, 1.0), 0.5);
    // A quarter along a range whose width overflows.
    assert_eq!(interpolate(0.25, 0.0, 1.0, -h, h), -0.5 * h);
    // A type 2 function across such a range gives the value inside it,
    // not the range's end an infinity clamps to. PDF writes no exponent:
    // the numbers are written out, near f64::MAX.
    let huge = format!("{}.0", "9".repeat(307));
    let f = format!("<< /FunctionType 2 /Domain [0 1] /Range [-{huge} {huge}] /C0 [-{huge}] /C1 [{huge}] /N 1 >>");
    let out = evaluate(&f, &[0.25]).unwrap();
    // 307 nines are 1e307: a quarter along is -0.5e307.
    assert!((out[0] / 1e306 + 5.0).abs() < 1e-9, "{out:?}");
}

#[test]
fn none_colorants_under_indexed_mark_nothing() {
    let ink = "<< /FunctionType 2 /Domain [0 1] /N 1 >>";
    let resources =
        format!("/ColorSpace << /S [/Indexed [/Separation /None /DeviceGray {ink}] 1 <00ff>] >>");
    let (calls, missing) = record(&page(8, b"/S cs 1 sc 0 0 1 1 re f", &resources, &[]));
    assert!(
        missing.is_none() && calls.is_empty(),
        "{calls:?} {missing:?}"
    );
}

#[test]
fn a_procedure_is_compared_with_nothing() {
    assert_eq!(
        calc("{ pop { 1 } true eq { 1 } { 0 } ifelse }", &[0.5], 1),
        None
    );
    assert_eq!(
        calc("{ pop true { 1 } ne { 1 } { 0 } ifelse }", &[0.5], 1),
        None
    );
}

#[test]
fn extrapolation_and_invalid_bases_keep_their_colour() {
    // x = 2 over C0 1.5e308.., C1 0.5e308..: -0.5e308, inside binary64.
    let big = format!("{}.0", "15".to_string() + &"0".repeat(307));
    let half = format!("{}.0", "5".to_string() + &"0".repeat(307));
    let f = format!("<< /FunctionType 2 /Domain [0 2] /C0 [{big}] /C1 [{half}] /N 1 >>");
    let out = evaluate(&f, &[2.0]).unwrap();
    assert!((out[0] / 1e307 + 5.0).abs() < 1e-9, "{out:?}");
    // An Indexed over Indexed over /None is no colour, painted black as
    // a gap, not left unpainted.
    let ink = "<< /FunctionType 2 /Domain [0 1] /N 1 >>";
    let (c, missing) = fill(
        &format!("[/Indexed [/Indexed [/Separation /None /DeviceGray {ink}] 0 <00>] 0 <00>]"),
        "0 sc",
        &[],
    );
    assert!(missing.contains(Missing::COLOUR) && near(c, [0.0; 3]));
    // An ICCBased space whose alternate is /None marks nothing.
    let extra = [(5, "stream:/N 1 /Alternate [/Separation /None /DeviceGray << /FunctionType 2 /Domain [0 1] /N 1 >>]|p")];
    let (calls, _) = record(&page(
        8,
        b"/S cs 1 sc 0 0 1 1 re f",
        "/ColorSpace << /S [/ICCBased 5 0 R] >>",
        &extra,
    ));
    assert!(calls.is_empty(), "{calls:?}");
}
