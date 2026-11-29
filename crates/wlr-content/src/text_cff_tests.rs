//! Synthetic CFF/CFF2 OpenType fonts for rasterizer tests. No font files from
//! wallpapers or host directories: every table is generated here.
use super::*;

/// Type 2 charstring number operand.
fn num(value: i32) -> Vec<u8> {
    match value {
        -107..=107 => vec![(value + 139) as u8],
        108..=1131 => {
            let v = value - 108;
            vec![(v / 256 + 247) as u8, (v % 256) as u8]
        }
        -1131..=-108 => {
            let v = -value - 108;
            vec![(v / 256 + 251) as u8, (v % 256) as u8]
        }
        _ => {
            let v = i16::try_from(value).expect("test operand fits shortint");
            let [a, b] = v.to_be_bytes();
            vec![28, a, b]
        }
    }
}

/// Charstring from numeric operands and operator bytes (`op(..)`).
fn program(tokens: &[Token]) -> Vec<u8> {
    let mut out = Vec::new();
    for token in tokens {
        match token {
            Token::N(value) => out.extend(num(*value)),
            Token::Op(bytes) => out.extend_from_slice(bytes),
        }
    }
    out
}

#[derive(Clone, Copy)]
enum Token {
    N(i32),
    Op(&'static [u8]),
}
use Token::{N, Op};

const RMOVETO: Token = Op(&[21]);
const RLINETO: Token = Op(&[5]);
const HLINETO: Token = Op(&[6]);
const VLINETO: Token = Op(&[7]);
const RRCURVETO: Token = Op(&[8]);
const CALLSUBR: Token = Op(&[10]);
const RETURN: Token = Op(&[11]);
const ENDCHAR: Token = Op(&[14]);
const CALLGSUBR: Token = Op(&[29]);
const ROLL: Token = Op(&[12, 30]);
const DROP: Token = Op(&[12, 18]);

/// Subroutine bias for fewer than 1240 subroutines.
const BIAS: i32 = 107;

fn dict_int(value: usize) -> Vec<u8> {
    let mut out = vec![29];
    out.extend_from_slice(&i32::try_from(value).unwrap().to_be_bytes());
    out
}

fn index(items: &[Vec<u8>], cff2: bool) -> Vec<u8> {
    let mut out = Vec::new();
    if cff2 {
        out.extend_from_slice(&u32::try_from(items.len()).unwrap().to_be_bytes());
    } else {
        out.extend_from_slice(&u16::try_from(items.len()).unwrap().to_be_bytes());
    }
    if items.is_empty() {
        return out;
    }
    out.push(4);
    let mut offset = 1u32;
    out.extend_from_slice(&offset.to_be_bytes());
    for item in items {
        offset += u32::try_from(item.len()).unwrap();
        out.extend_from_slice(&offset.to_be_bytes());
    }
    for item in items {
        out.extend_from_slice(item);
    }
    out
}

/// Private DICT, optionally followed by its local Subrs INDEX.
fn private(local: &[Vec<u8>], cff2: bool) -> (Vec<u8>, Vec<u8>) {
    if local.is_empty() {
        // StdHW 0: a harmless non-empty private dictionary.
        let mut dict = dict_int(0);
        dict.push(10);
        return (dict, Vec::new());
    }
    let mut dict = dict_int(6);
    dict.push(19);
    (dict, index(local, cff2))
}

/// A CFF (version 1) table with ISOAdobe charset and a single Private DICT.
fn cff1(charstrings: &[Vec<u8>], global: &[Vec<u8>], local: &[Vec<u8>]) -> Vec<u8> {
    let header = [1u8, 0, 4, 4];
    let name = index(&[b"Synthetic".to_vec()], false);
    let strings = index(&[], false);
    let globals = index(global, false);
    let chars = index(charstrings, false);
    let (private_dict, subrs) = private(local, false);
    // Top DICT: CharStrings (17) and Private (18); fixed 17 bytes.
    let top_len = 2 + 1 + 8 + 17;
    let charstrings_at = header.len() + name.len() + top_len + strings.len() + globals.len();
    let private_at = charstrings_at + chars.len();
    let mut top = dict_int(charstrings_at);
    top.push(17);
    top.extend(dict_int(private_dict.len()));
    top.extend(dict_int(private_at));
    top.push(18);
    let top = index(&[top], false);
    assert_eq!(top.len(), top_len);
    let mut out = header.to_vec();
    for part in [name, top, strings, globals, chars, private_dict, subrs] {
        out.extend(part);
    }
    out
}

/// A CFF2 table with one Font DICT and no variation store.
fn cff2(charstrings: &[Vec<u8>], global: &[Vec<u8>], local: &[Vec<u8>]) -> Vec<u8> {
    // Top DICT: CharStrings (17) and FDArray (12 36); fixed 13 bytes.
    let top_len = 13;
    let globals = index(global, true);
    let chars = index(charstrings, true);
    let (private_dict, subrs) = private(local, true);
    let charstrings_at = 5 + top_len + globals.len();
    let fd_array_at = charstrings_at + chars.len();
    // FDArray INDEX with one 11-byte Font DICT.
    let fd_array_len = 4 + 1 + 8 + 11;
    let private_at = fd_array_at + fd_array_len;
    let mut font_dict = dict_int(private_dict.len());
    font_dict.extend(dict_int(private_at));
    font_dict.push(18);
    let fd_array = index(&[font_dict], true);
    assert_eq!(fd_array.len(), fd_array_len);
    let mut top = dict_int(charstrings_at);
    top.push(17);
    top.extend(dict_int(fd_array_at));
    top.extend_from_slice(&[12, 36]);
    assert_eq!(top.len(), top_len);
    let mut out = vec![2u8, 0, 5];
    out.extend_from_slice(&u16::try_from(top_len).unwrap().to_be_bytes());
    for part in [top, globals, chars, fd_array, private_dict, subrs] {
        out.extend(part);
    }
    out
}

fn be16(out: &mut Vec<u8>, value: u16) {
    out.extend_from_slice(&value.to_be_bytes());
}

/// Format 4 cmap with one single-code segment per mapped character.
fn cmap(map: &[(char, u16)]) -> Vec<u8> {
    let mut map = map.to_vec();
    map.sort();
    let segments = map.len() + 1;
    let mut sub = Vec::new();
    be16(&mut sub, 4);
    be16(&mut sub, 0); // length, patched below
    be16(&mut sub, 0);
    be16(&mut sub, (segments * 2) as u16);
    let range = 2 * (1 << segments.ilog2());
    be16(&mut sub, range as u16);
    be16(&mut sub, segments.ilog2() as u16);
    be16(&mut sub, (segments * 2 - range) as u16);
    for (c, _) in &map {
        be16(&mut sub, *c as u16);
    }
    be16(&mut sub, 0xffff);
    be16(&mut sub, 0);
    for (c, _) in &map {
        be16(&mut sub, *c as u16);
    }
    be16(&mut sub, 0xffff);
    for (c, glyph) in &map {
        be16(&mut sub, glyph.wrapping_sub(*c as u16));
    }
    be16(&mut sub, 1);
    for _ in 0..segments {
        be16(&mut sub, 0);
    }
    let len = sub.len() as u16;
    sub[2..4].copy_from_slice(&len.to_be_bytes());
    let mut out = Vec::new();
    be16(&mut out, 0);
    be16(&mut out, 1);
    be16(&mut out, 3);
    be16(&mut out, 1);
    out.extend_from_slice(&12u32.to_be_bytes());
    out.extend(sub);
    out
}

/// Minimal OpenType font (`OTTO`) around a generated CFF or CFF2 table.
fn otf(tag: &[u8; 4], outlines: Vec<u8>, glyphs: u16, map: &[(char, u16)]) -> Vec<u8> {
    let mut head = Vec::new();
    be16(&mut head, 1);
    be16(&mut head, 0);
    head.extend_from_slice(&0x0001_0000u32.to_be_bytes());
    head.extend_from_slice(&0u32.to_be_bytes());
    head.extend_from_slice(&0x5F0F_3CF5u32.to_be_bytes());
    be16(&mut head, 0);
    be16(&mut head, 1000);
    head.extend_from_slice(&[0; 16]);
    for value in [0i16, -200, 1000, 800] {
        head.extend_from_slice(&value.to_be_bytes());
    }
    be16(&mut head, 0);
    be16(&mut head, 8);
    for value in [2i16, 0, 0] {
        head.extend_from_slice(&value.to_be_bytes());
    }
    assert_eq!(head.len(), 54);
    let mut hhea = Vec::new();
    hhea.extend_from_slice(&0x0001_0000u32.to_be_bytes());
    for value in [800i16, -200, 0] {
        hhea.extend_from_slice(&value.to_be_bytes());
    }
    be16(&mut hhea, 600);
    for value in [0i16, 0, 1000, 1, 0, 0, 0, 0, 0, 0, 0] {
        hhea.extend_from_slice(&value.to_be_bytes());
    }
    be16(&mut hhea, glyphs);
    assert_eq!(hhea.len(), 36);
    let mut maxp = 0x0000_5000u32.to_be_bytes().to_vec();
    be16(&mut maxp, glyphs);
    let mut hmtx = Vec::new();
    for _ in 0..glyphs {
        be16(&mut hmtx, 600);
        be16(&mut hmtx, 0);
    }
    let mut tables: Vec<([u8; 4], Vec<u8>)> = vec![
        (*tag, outlines),
        (*b"cmap", cmap(map)),
        (*b"head", head),
        (*b"hhea", hhea),
        (*b"hmtx", hmtx),
        (*b"maxp", maxp),
    ];
    tables.sort_by_key(|(tag, _)| *tag);
    let mut out = b"OTTO".to_vec();
    let count = tables.len();
    be16(&mut out, count as u16);
    let range = 16 * (1 << count.ilog2());
    be16(&mut out, range as u16);
    be16(&mut out, count.ilog2() as u16);
    be16(&mut out, (count * 16 - range) as u16);
    let mut offset = 12 + 16 * count;
    let mut data = Vec::new();
    for (tag, table) in &tables {
        out.extend_from_slice(tag);
        out.extend_from_slice(&0u32.to_be_bytes());
        out.extend_from_slice(&(offset as u32).to_be_bytes());
        out.extend_from_slice(&(table.len() as u32).to_be_bytes());
        data.extend_from_slice(table);
        while data.len() % 4 != 0 {
            data.push(0);
        }
        offset = 12 + 16 * count + data.len();
    }
    out.extend(data);
    out
}

/// Glyphs: .notdef, `A` square (lines), `B` cubic, space, `C` = `A` via a
/// local subroutine, `D` = `A` via a global subroutine.
/// Charstrings, global subroutines and local subroutines.
type Programs = (Vec<Vec<u8>>, Vec<Vec<u8>>, Vec<Vec<u8>>);

fn glyph_set(cff2: bool) -> Programs {
    // CFF2 has no endchar and no width operand.
    let end: &[Token] = if cff2 { &[] } else { &[ENDCHAR] };
    let with_end = |tokens: &[Token]| {
        let mut all = tokens.to_vec();
        all.extend_from_slice(end);
        program(&all)
    };
    let square = [N(400), HLINETO, N(700), VLINETO, N(-400), HLINETO];
    let mut a = vec![N(100), N(0), RMOVETO];
    a.extend_from_slice(&square);
    let b = [
        N(100),
        N(0),
        RMOVETO,
        N(0),
        N(400),
        N(300),
        N(300),
        N(300),
        N(0),
        RRCURVETO,
        N(0),
        N(-700),
        RLINETO,
    ];
    let mut subr = square.to_vec();
    if !cff2 {
        // CFF2 subroutines end at their data; `return` is not an operator.
        subr.push(RETURN);
    }
    let c = [N(100), N(0), RMOVETO, N(-BIAS), CALLSUBR];
    let d = [N(100), N(0), RMOVETO, N(-BIAS), CALLGSUBR];
    // Two contours: a 600x700 box and a clockwise 200x300 hole. The second
    // moveto must close the first contour for the hole to stay empty.
    let ring = [
        N(0),
        N(0),
        RMOVETO,
        N(600),
        HLINETO,
        N(700),
        VLINETO,
        N(-600),
        HLINETO,
        N(200),
        N(-500),
        RMOVETO,
        N(0),
        N(300),
        RLINETO,
        N(200),
        N(0),
        RLINETO,
        N(0),
        N(-300),
        RLINETO,
    ];
    let charstrings = vec![
        with_end(&[]),
        with_end(&a),
        with_end(&b),
        with_end(&[]),
        with_end(&c),
        with_end(&d),
        with_end(&ring),
    ];
    (charstrings, vec![program(&subr)], vec![program(&subr)])
}

const MAP: &[(char, u16)] = &[('A', 1), ('B', 2), (' ', 3), ('C', 4), ('D', 5), ('O', 6)];

fn font(cff2_table: bool) -> Vec<u8> {
    let (charstrings, global, local) = glyph_set(cff2_table);
    if cff2_table {
        otf(b"CFF2", cff2(&charstrings, &global, &local), 7, MAP)
    } else {
        otf(b"CFF ", cff1(&charstrings, &global, &local), 7, MAP)
    }
}

#[test]
fn synthetic_cff_and_cff2_glyphs_rasterize_with_lines_curves_and_subroutines() {
    let limits = Limits::default();
    for cff2_table in [false, true] {
        let bytes = font(cff2_table);
        let a = rasterize_text("A", &bytes, 100.0, limits).unwrap();
        // 400x700 font units at 100 px / 1000 units: a 40x70 px solid box.
        assert_eq!(
            (a.image.width, a.image.height),
            (40, 70),
            "cff2={cff2_table}"
        );
        assert_eq!(a.ink_origin, [10, -70]);
        assert_eq!(a.advance, [60.0, 0.0]);
        assert!(a.image.rgba.chunks(4).all(|pixel| pixel[3] == 255));
        // Local and global subroutines expand to exactly the same outline.
        for text in ["C", "D"] {
            assert_eq!(rasterize_text(text, &bytes, 100.0, limits).unwrap(), a);
        }
        let b = rasterize_text("B", &bytes, 100.0, limits).unwrap();
        assert_eq!((b.image.width, b.image.height), (60, 70));
        let alpha = |x: u32, y: u32| b.image.rgba[((y * b.image.width + x) * 4 + 3) as usize];
        assert_eq!(alpha(55, 35), 255, "inside the cubic region");
        assert_eq!(alpha(2, 2), 0, "outside the cubic bulge");
        assert!((1..255).contains(&alpha(10, 30)) || alpha(10, 30) == 0);
        let ring = rasterize_text("O", &bytes, 100.0, limits).unwrap();
        assert_eq!((ring.image.width, ring.image.height), (60, 70));
        let alpha = |x: u32, y: u32| ring.image.rgba[((y * 60 + x) * 4 + 3) as usize];
        assert_eq!(alpha(30, 35), 0, "hole of the second contour");
        assert_eq!(alpha(10, 35), 255, "outer contour ink");
        let spaced = rasterize_text("A B", &bytes, 100.0, limits).unwrap();
        assert_eq!(spaced.glyph_count, 3);
        assert_eq!(spaced.advance, [180.0, 0.0]);
        let layout =
            rasterize_text_layout("AB\nCD", &bytes, 50.0, TextLayout::default(), limits).unwrap();
        assert_eq!(layout.lines.len(), 2);
    }
    assert_eq!(
        rasterize_text("AB C", &font(false), 64.0, limits).unwrap(),
        rasterize_text("AB C", &font(true), 64.0, limits).unwrap(),
        "CFF and CFF2 encodings of the same outlines rasterize identically"
    );
    check_font(&font(false)).unwrap();
    check_font(&font(true)).unwrap();
}

#[test]
fn space_fallback_glyph_rasterizes_in_line_and_paragraph() {
    let (mut charstrings, global, local) = glyph_set(false);
    charstrings.push(program(&[ENDCHAR]));
    let bytes = otf(
        b"CFF ",
        cff1(&charstrings, &global, &local),
        8,
        &[('A', 1), ('B', 2), (' ', 3), ('X', 7)],
    );
    let face = Face::from_slice(&bytes, 0).unwrap();
    let limits = Limits::default();

    for space in ['\u{2009}', '\u{202f}'] {
        assert_eq!(face.glyph_index(space), None);
        // The empty glyph for X is neither this character's glyph nor the space fallback.
        assert!(!is_space_glyph(&face, Some(space), GlyphId(7)));

        let input = format!("A{space}B");
        let line = rasterize_text(&input, &bytes, 100.0, limits).unwrap();
        let paragraph =
            rasterize_text_layout(&input, &bytes, 100.0, TextLayout::default(), limits).unwrap();
        assert_eq!(line.glyph_count, 3);
        assert!(line.advance[0] > 120.0, "the space advances the pen");
        assert_eq!(paragraph.lines[0].glyph_count, 3);
        assert_eq!(paragraph.lines[0].advance, line.advance[0]);
        for (image, origin_x) in [
            (&line.image, line.ink_origin[0]),
            (&paragraph.image, paragraph.image_origin[0]),
        ] {
            // A occupies x=10..50. B starts after A's 60 px advance and the space.
            let mut ink = [false; 2];
            for (index, pixel) in image.rgba.as_chunks::<4>().0.iter().enumerate() {
                let x = (index % image.width as usize) as i32 + origin_x;
                ink[usize::from(x >= 60)] |= pixel[3] != 0;
            }
            assert_eq!(ink, [true, true], "both letters draw in {input:?}");
        }
    }
    assert!(rasterize_text("AXB", &bytes, 100.0, limits).is_err());
    assert!(rasterize_text_layout("AXB", &bytes, 100.0, TextLayout::default(), limits).is_err());
}

/// `depth` levels of subroutines, each calling the next `fanout` times; the
/// innermost one runs `leaf`. Unbounded evaluation would be fanout^depth leaves.
fn bomb(depth: usize, fanout: usize, leaf: &[Token]) -> Vec<Vec<u8>> {
    let mut subrs = Vec::new();
    for level in 0..depth {
        let mut tokens = Vec::new();
        if level + 1 == depth {
            tokens.extend_from_slice(leaf);
        } else {
            for _ in 0..fanout {
                tokens.push(N(level as i32 + 1 - BIAS));
                tokens.push(CALLSUBR);
            }
        }
        tokens.push(RETURN);
        subrs.push(program(&tokens));
    }
    subrs
}

fn bomb_font(leaf: &[Token], prefix: &[Token]) -> Vec<u8> {
    let (mut charstrings, global, _) = glyph_set(false);
    let local = bomb(10, 8, leaf);
    // `prefix` follows the stack-clearing moveto so its operands reach the leaf.
    let mut tokens = vec![N(100), N(0), RMOVETO];
    tokens.extend_from_slice(prefix);
    tokens.extend_from_slice(&[N(-BIAS), CALLSUBR, N(400), HLINETO, ENDCHAR]);
    charstrings[1] = program(&tokens);
    otf(b"CFF ", cff1(&charstrings, &global, &local), 7, MAP)
}

#[test]
fn subroutine_bombs_stop_at_the_charstring_operation_cap() {
    let limits = Limits::default();
    // 8^9 leaves of a cheap operator pair, and of the costliest stack
    // operator (`roll` over a deep stack): both exceed the per-glyph cap.
    let deep = vec![N(0); 500];
    let cases = [
        bomb_font(&[N(1), DROP], &[]),
        bomb_font(&[N(500), N(1), ROLL], &deep),
    ];
    for bytes in cases {
        let started = std::time::Instant::now();
        let error = rasterize_text("A", &bytes, 32.0, limits).unwrap_err();
        eprintln!("bomb: {:?} {error}", started.elapsed());
        assert!(matches!(error, ContentError::Invalid { .. }), "{error}");
    }
}

#[test]
fn many_costly_glyphs_under_the_operation_cap_stop_at_the_time_budget() {
    // Each glyph: 4^8 leaves of `roll` over a 500-deep stack, about 371k
    // operations (under the 1M per-evaluation cap) but slow by construction.
    let count = 200u16;
    let deep = vec![N(0); 500];
    let mut glyph = vec![N(0), N(0), RMOVETO];
    glyph.extend_from_slice(&deep);
    glyph.extend_from_slice(&[N(-BIAS), CALLSUBR, N(100), N(100), RLINETO, ENDCHAR]);
    let glyph = program(&glyph);
    let mut charstrings = vec![program(&[ENDCHAR])];
    charstrings.extend((0..count).map(|_| glyph.clone()));
    let local = bomb(9, 4, &[N(500), N(1), ROLL]);
    let map: Vec<(char, u16)> = (0..count)
        .map(|i| (char::from_u32(0x4e00 + u32::from(i)).unwrap(), i + 1))
        .collect();
    let bytes = otf(b"CFF ", cff1(&charstrings, &[], &local), count + 1, &map);
    let one = map[0].0.to_string();
    let started = std::time::Instant::now();
    rasterize_text(&one, &bytes, 8.0, Limits::default()).expect("one costly glyph fits");
    eprintln!("costly glyph: {:?}", started.elapsed());
    let text: String = map.iter().map(|(c, _)| *c).collect();
    let started = std::time::Instant::now();
    let error = rasterize_text(&text, &bytes, 8.0, Limits::default()).unwrap_err();
    eprintln!("costly text: {:?} {error}", started.elapsed());
    assert!(error.to_string().contains("evaluation time"), "{error}");
}

#[test]
fn distinct_charstring_evaluations_are_budgeted_and_repeats_are_cached() {
    let limits = Limits::default();
    // Glyph i + 1 is a square mapped from U+4E00 + i (Han runs are admitted).
    let count = 600u16;
    let square = program(&[
        N(0),
        N(0),
        RMOVETO,
        N(500),
        HLINETO,
        N(500),
        VLINETO,
        N(-500),
        HLINETO,
        ENDCHAR,
    ]);
    let mut charstrings = vec![program(&[ENDCHAR])];
    charstrings.extend((0..count).map(|_| square.clone()));
    let map: Vec<(char, u16)> = (0..count)
        .map(|i| (char::from_u32(0x4e00 + u32::from(i)).unwrap(), i + 1))
        .collect();
    let bytes = otf(b"CFF ", cff1(&charstrings, &[], &[]), count + 1, &map);
    let text = |n: usize| map[..n].iter().map(|(c, _)| *c).collect::<String>();
    assert!(rasterize_text(&text(512), &bytes, 4.0, limits).is_ok());
    let error = rasterize_text(&text(513), &bytes, 4.0, limits).unwrap_err();
    assert!(
        error.to_string().contains("charstring glyph evaluations"),
        "{error}"
    );
    // Thousands of occurrences of one glyph are one evaluation.
    let repeated = map[0].0.to_string().repeat(4000);
    let raster = rasterize_text(&repeated, &bytes, 1.0, limits).unwrap();
    assert_eq!(raster.glyph_count, 4000);
}
