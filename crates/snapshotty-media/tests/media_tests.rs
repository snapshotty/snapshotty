use std::io::Cursor;
use std::path::Path;
use std::process::Command;

use gif::{Encoder, Frame, Repeat};
use image::{DynamicImage, GenericImageView, Rgb, Rgba, RgbaImage};
use snapshotty_config::{CustomOcrModel, ImageFormatOption};
use snapshotty_core::Rect;
use snapshotty_media::{
    ForegroundAutoCropDecision, ForegroundAutoCropPolicy, ForegroundCutoutService, GifConverter,
    GifResizer, ImageEncoder, ImageEncoderSupport, ImageOptimizer, MediaError, OcrEngine, OcrLine,
    OcrLinkDetector, OcrProviderConfig, OcrQrPayloadComposer, OcrService, OcrTextLayoutFormatter,
    OcrWord, QrCodeService, QrPayloadClassification, RemoteBlockTranslator, SensitiveCategory,
    SensitiveDataDetector, TranslationEngineResolver, TranslationEngineSelection,
    TranslationLanguage, TranslationTextSegments, VisualRedactionDetector,
};
use uuid::Uuid;

/// Minimal deterministic ISO-18004 Version 1-L (21x21) QR encoder for ASCII payloads <= 17 bytes.
fn render_qr_v1_l(payload: &str, module_px: u32, quiet_modules: u32) -> RgbaImage {
    let bytes = payload.as_bytes();
    assert!(bytes.len() <= 17, "V1-L supports up to 17 byte-mode bytes");

    // 1. Encode byte-mode bit stream into 19 data codewords (152 bits)
    let mut bits: Vec<bool> = Vec::new();
    let push_bits = |bits: &mut Vec<bool>, val: u32, count: usize| {
        for i in (0..count).rev() {
            bits.push(((val >> i) & 1) != 0);
        }
    };
    push_bits(&mut bits, 0b0100, 4); // Byte mode indicator
    push_bits(&mut bits, bytes.len() as u32, 8); // Character count (V1: 8 bits)
    for &b in bytes {
        push_bits(&mut bits, b as u32, 8);
    }
    let terminator = (152 - bits.len()).min(4);
    push_bits(&mut bits, 0, terminator);
    while !bits.len().is_multiple_of(8) {
        bits.push(false);
    }
    let mut codewords = Vec::with_capacity(26);
    for chunk in bits.as_chunks::<8>().0 {
        let mut byte = 0u8;
        for (i, &bit) in chunk.iter().enumerate() {
            if bit {
                byte |= 1 << (7 - i);
            }
        }
        codewords.push(byte);
    }
    let mut pad_toggle = true;
    while codewords.len() < 19 {
        codewords.push(if pad_toggle { 0xEC } else { 0x11 });
        pad_toggle = !pad_toggle;
    }

    // 2. Reed-Solomon GF(256) with primitive poly 0x11D and 7 EC codewords
    // Generator poly for n_ec=7: (x-a^0)...(x-a^6)
    let mut gf_exp = [0u8; 512];
    let mut gf_log = [0u8; 256];
    let mut x = 1u16;
    for (i, exp_slot) in gf_exp.iter_mut().enumerate().take(255) {
        *exp_slot = x as u8;
        gf_log[x as usize] = i as u8;
        x <<= 1;
        if x & 0x100 != 0 {
            x ^= 0x11D;
        }
    }
    for i in 255..512 {
        gf_exp[i] = gf_exp[i - 255];
    }
    let gf_mul = |a: u8, b: u8| -> u8 {
        if a == 0 || b == 0 {
            0
        } else {
            gf_exp[gf_log[a as usize] as usize + gf_log[b as usize] as usize]
        }
    };

    let mut gen_poly = vec![1u8];
    for i in 0..7u8 {
        let factor = gf_exp[i as usize];
        let mut next = vec![0u8; gen_poly.len() + 1];
        for (j, &c) in gen_poly.iter().enumerate() {
            next[j] ^= c;
            next[j + 1] ^= gf_mul(c, factor);
        }
        gen_poly = next;
    }

    let mut rem = vec![0u8; 7];
    for &b in &codewords {
        let lead = b ^ rem[0];
        for k in 0..6 {
            rem[k] = rem[k + 1] ^ gf_mul(gen_poly[k + 1], lead);
        }
        rem[6] = gf_mul(gen_poly[7], lead);
    }
    codewords.extend_from_slice(&rem);

    // 3. Place function patterns in 21x21 matrix
    const N: usize = 21;
    let mut modules = [[false; N]; N];
    let mut is_func = [[false; N]; N];

    let mut set_func = |r: isize, c: isize, val: bool| {
        if r >= 0 && r < N as isize && c >= 0 && c < N as isize {
            modules[r as usize][c as usize] = val;
            is_func[r as usize][c as usize] = true;
        }
    };

    let draw_finder = |set_func: &mut dyn FnMut(isize, isize, bool), r0: isize, c0: isize| {
        for dr in -1..=7 {
            for dc in -1..=7 {
                let dark = (0..=6).contains(&dr)
                    && (0..=6).contains(&dc)
                    && (dr == 0
                        || dr == 6
                        || dc == 0
                        || dc == 6
                        || ((2..=4).contains(&dr) && (2..=4).contains(&dc)));
                set_func(r0 + dr, c0 + dc, dark);
            }
        }
    };
    draw_finder(&mut set_func, 0, 0);
    draw_finder(&mut set_func, 0, 14);
    draw_finder(&mut set_func, 14, 0);

    for i in 8..13 {
        set_func(6, i, i % 2 == 0);
        set_func(i, 6, i % 2 == 0);
    }
    set_func(13, 8, true); // Dark module

    // Reserve format info cells
    for (i, row_flags) in is_func.iter_mut().enumerate().take(9) {
        if i != 6 {
            row_flags[8] = true;
        }
    }
    for (i, flag) in is_func[8].iter_mut().enumerate().take(9) {
        if i != 6 {
            *flag = true;
        }
    }
    for i in 0..8 {
        is_func[8][N - 1 - i] = true;
        is_func[N - 1 - i][8] = true;
    }

    // 4. Place data bits zig-zag + mask 0: (r + c) % 2 == 0
    let mut bit_idx = 0usize;
    let mut col = (N as isize) - 1;
    let mut upward = true;
    while col > 0 {
        if col == 6 {
            col -= 1;
        }
        for step in 0..N {
            let row = if upward { N - 1 - step } else { step };
            for dx in [0isize, -1] {
                let c = (col + dx) as usize;
                if !is_func[row][c] {
                    let bit = if bit_idx < codewords.len() * 8 {
                        ((codewords[bit_idx / 8] >> (7 - (bit_idx % 8))) & 1) != 0
                    } else {
                        false
                    };
                    bit_idx += 1;
                    let mask = (row + c).is_multiple_of(2);
                    modules[row][c] = bit ^ mask;
                }
            }
        }
        upward = !upward;
        col -= 2;
    }

    // 5. Write format bits for EC=L (01), Mask=0 (000) -> 0x77C4 (MSB first)
    let fmt: u16 = 0b111_0111_1100_0100;
    let copy1 = [
        (8usize, 0usize),
        (8, 1),
        (8, 2),
        (8, 3),
        (8, 4),
        (8, 5),
        (8, 7),
        (8, 8),
        (7, 8),
        (5, 8),
        (4, 8),
        (3, 8),
        (2, 8),
        (1, 8),
        (0, 8),
    ];
    let copy2 = [
        (N - 1, 8usize),
        (N - 2, 8),
        (N - 3, 8),
        (N - 4, 8),
        (N - 5, 8),
        (N - 6, 8),
        (N - 7, 8),
        (8, N - 8),
        (8, N - 7),
        (8, N - 6),
        (8, N - 5),
        (8, N - 4),
        (8, N - 3),
        (8, N - 2),
        (8, N - 1),
    ];
    for idx in 0..15 {
        let dark = ((fmt >> (14 - idx)) & 1) != 0;
        let (r1, c1) = copy1[idx];
        modules[r1][c1] = dark;
        let (r2, c2) = copy2[idx];
        modules[r2][c2] = dark;
    }

    // 6. Render RGBA image with white quiet zone
    let total_modules = N as u32 + quiet_modules * 2;
    let side = total_modules * module_px;
    let mut img = RgbaImage::from_pixel(side, side, Rgba([255, 255, 255, 255]));
    for (r, row_vals) in modules.iter().enumerate() {
        for (c, &dark) in row_vals.iter().enumerate() {
            if dark {
                let x0 = (quiet_modules + c as u32) * module_px;
                let y0 = (quiet_modules + r as u32) * module_px;
                for py in y0..y0 + module_px {
                    for px in x0..x0 + module_px {
                        img.put_pixel(px, py, Rgba([0, 0, 0, 255]));
                    }
                }
            }
        }
    }
    img
}

/// 5x7 crisp bitmap font renderer for synthetic OCR test PNGs.
fn glyph_5x7(ch: char) -> [u8; 7] {
    match ch.to_ascii_uppercase() {
        'A' => [
            0b01110, 0b10001, 0b10001, 0b11111, 0b10001, 0b10001, 0b10001,
        ],
        'B' => [
            0b11110, 0b10001, 0b10001, 0b11110, 0b10001, 0b10001, 0b11110,
        ],
        'C' => [
            0b01110, 0b10001, 0b10000, 0b10000, 0b10000, 0b10001, 0b01110,
        ],
        'D' => [
            0b11110, 0b10001, 0b10001, 0b10001, 0b10001, 0b10001, 0b11110,
        ],
        'E' => [
            0b11111, 0b10000, 0b10000, 0b11110, 0b10000, 0b10000, 0b11111,
        ],
        'F' => [
            0b11111, 0b10000, 0b10000, 0b11110, 0b10000, 0b10000, 0b10000,
        ],
        'G' => [
            0b01110, 0b10001, 0b10000, 0b10111, 0b10001, 0b10001, 0b01110,
        ],
        'H' => [
            0b10001, 0b10001, 0b10001, 0b11111, 0b10001, 0b10001, 0b10001,
        ],
        'I' => [
            0b01110, 0b00100, 0b00100, 0b00100, 0b00100, 0b00100, 0b01110,
        ],
        'J' => [
            0b00111, 0b00010, 0b00010, 0b00010, 0b10010, 0b10010, 0b01100,
        ],
        'K' => [
            0b10001, 0b10010, 0b10100, 0b11000, 0b10100, 0b10010, 0b10001,
        ],
        'L' => [
            0b10000, 0b10000, 0b10000, 0b10000, 0b10000, 0b10000, 0b11111,
        ],
        'M' => [
            0b10001, 0b11011, 0b10101, 0b10101, 0b10001, 0b10001, 0b10001,
        ],
        'N' => [
            0b10001, 0b11001, 0b10101, 0b10011, 0b10001, 0b10001, 0b10001,
        ],
        'O' => [
            0b01110, 0b10001, 0b10001, 0b10001, 0b10001, 0b10001, 0b01110,
        ],
        'P' => [
            0b11110, 0b10001, 0b10001, 0b11110, 0b10000, 0b10000, 0b10000,
        ],
        'Q' => [
            0b01110, 0b10001, 0b10001, 0b10001, 0b10101, 0b10010, 0b01101,
        ],
        'R' => [
            0b11110, 0b10001, 0b10001, 0b11110, 0b10100, 0b10010, 0b10001,
        ],
        'S' => [
            0b01111, 0b10000, 0b10000, 0b01110, 0b00001, 0b00001, 0b11110,
        ],
        'T' => [
            0b11111, 0b00100, 0b00100, 0b00100, 0b00100, 0b00100, 0b00100,
        ],
        'U' => [
            0b10001, 0b10001, 0b10001, 0b10001, 0b10001, 0b10001, 0b01110,
        ],
        'V' => [
            0b10001, 0b10001, 0b10001, 0b10001, 0b10001, 0b01010, 0b00100,
        ],
        'W' => [
            0b10001, 0b10001, 0b10001, 0b10101, 0b10101, 0b11011, 0b10001,
        ],
        'X' => [
            0b10001, 0b10001, 0b01010, 0b00100, 0b01010, 0b10001, 0b10001,
        ],
        'Y' => [
            0b10001, 0b10001, 0b01010, 0b00100, 0b00100, 0b00100, 0b00100,
        ],
        'Z' => [
            0b11111, 0b00001, 0b00010, 0b00100, 0b01000, 0b10000, 0b11111,
        ],
        '0' => [
            0b01110, 0b10011, 0b10101, 0b10101, 0b11001, 0b10001, 0b01110,
        ],
        '1' => [
            0b00100, 0b01100, 0b00100, 0b00100, 0b00100, 0b00100, 0b01110,
        ],
        '2' => [
            0b01110, 0b10001, 0b00001, 0b00110, 0b01000, 0b10000, 0b11111,
        ],
        '3' => [
            0b11110, 0b00001, 0b00001, 0b01110, 0b00001, 0b00001, 0b11110,
        ],
        '4' => [
            0b00010, 0b00110, 0b01010, 0b10010, 0b11111, 0b00010, 0b00010,
        ],
        '5' => [
            0b11111, 0b10000, 0b10000, 0b11110, 0b00001, 0b00001, 0b11110,
        ],
        '6' => [
            0b01110, 0b10000, 0b10000, 0b11110, 0b10001, 0b10001, 0b01110,
        ],
        '7' => [
            0b11111, 0b00001, 0b00010, 0b00100, 0b01000, 0b01000, 0b01000,
        ],
        '8' => [
            0b01110, 0b10001, 0b10001, 0b01110, 0b10001, 0b10001, 0b01110,
        ],
        '9' => [
            0b01110, 0b10001, 0b10001, 0b01111, 0b00001, 0b00001, 0b01110,
        ],
        '.' => [
            0b00000, 0b00000, 0b00000, 0b00000, 0b00000, 0b01100, 0b01100,
        ],
        ':' => [
            0b00000, 0b01100, 0b01100, 0b00000, 0b01100, 0b01100, 0b00000,
        ],
        '/' => [
            0b00001, 0b00010, 0b00010, 0b00100, 0b01000, 0b01000, 0b10000,
        ],
        '-' => [
            0b00000, 0b00000, 0b00000, 0b11111, 0b00000, 0b00000, 0b00000,
        ],
        _ => [0b00000; 7],
    }
}

fn draw_text(img: &mut RgbaImage, text: &str, origin_x: u32, origin_y: u32, scale: u32) {
    let mut cx = origin_x;
    for ch in text.chars() {
        let rows = glyph_5x7(ch);
        for (ry, &bits) in rows.iter().enumerate() {
            for rx in 0..5u32 {
                if ((bits >> (4 - rx)) & 1) != 0 {
                    for dy in 0..scale {
                        for dx in 0..scale {
                            let px = cx + rx * scale + dx;
                            let py = origin_y + ry as u32 * scale + dy;
                            if px < img.width() && py < img.height() {
                                img.put_pixel(px, py, Rgba([0, 0, 0, 255]));
                            }
                        }
                    }
                }
            }
        }
        cx += 7 * scale;
    }
}

#[test]
fn qr_generation_detection_and_passive_composer() {
    let payload = "https://snap.li";
    let qr_img = render_qr_v1_l(payload, 8, 4);
    let dyn_img = DynamicImage::ImageRgba8(qr_img);

    let detected = QrCodeService::detect(&dyn_img);
    assert_eq!(detected, vec![payload.to_string()]);

    let detailed = QrCodeService::detect_detailed(&dyn_img);
    assert_eq!(detailed.len(), 1);
    assert_eq!(
        detailed[0].classification,
        QrPayloadClassification::WebUrl {
            scheme: "https".to_string(),
            host: Some("snap.li".to_string()),
        }
    );

    // Passive deduped merge
    let composed = OcrQrPayloadComposer::compose(
        Some("Scan code"),
        &[payload.to_string(), payload.to_string()],
        "QR Codes",
    );
    assert_eq!(
        composed.as_deref(),
        Some("Scan code\n\nQR Codes:\nhttps://snap.li")
    );
    // Already contained in OCR text -> no duplication
    let deduped = OcrQrPayloadComposer::compose(
        Some("Visit https://snap.li today"),
        &[payload.to_string()],
        "QR Codes",
    );
    assert_eq!(deduped.as_deref(), Some("Visit https://snap.li today"));
}

#[test]
fn tesseract_ocr_on_synthetic_png_with_text_and_qr() {
    if !Path::new("/usr/bin/tesseract").is_file()
        && Command::new("tesseract").arg("--version").output().is_err()
    {
        eprintln!("skipping tesseract test: binary missing");
        return;
    }

    let mut canvas = RgbaImage::from_pixel(960, 480, Rgba([255, 255, 255, 255]));
    draw_text(&mut canvas, "HELLO SNAPSHOTTY 2026", 40, 40, 6);
    draw_text(&mut canvas, "OCR PIPELINE", 40, 120, 6);

    let qr = render_qr_v1_l("https://snap.li", 6, 4);
    for y in 0..qr.height() {
        for x in 0..qr.width() {
            canvas.put_pixel(40 + x, 210 + y, *qr.get_pixel(x, y));
        }
    }

    let tmp = tempfile::Builder::new().suffix(".png").tempfile().unwrap();
    canvas.save(tmp.path()).unwrap();
    let loaded = image::open(tmp.path()).unwrap();

    let result = OcrService::recognize(&loaded, Some("en"), &OcrProviderConfig::default(), true)
        .expect("tesseract OCR should succeed");

    assert_eq!(result.engine, OcrEngine::Builtin);
    let upper = result.text.to_ascii_uppercase();
    assert!(
        upper.contains("HELLO") || upper.contains("SNAPSHOTTY") || upper.contains("OCR"),
        "expected recognized text to contain rendered tokens, got: {:?}",
        result.text
    );
    assert!(
        result.qr_payloads.contains(&"https://snap.li".to_string()),
        "expected QR payload in OcrResult, got: {:?}",
        result.qr_payloads
    );
    assert!(!result.lines.is_empty());
    assert!(!result.words.is_empty());
    assert!(!result.blocks.is_empty());
}

#[test]
fn ocr_layout_formatter_and_link_detector() {
    let lines = vec![
        OcrLine {
            text: "Left column header".to_string(),
            bounds: Rect::new(20.0, 20.0, 180.0, 20.0),
            confidence: 0.95,
            words: vec![],
        },
        OcrLine {
            text: "Right column header".to_string(),
            bounds: Rect::new(400.0, 20.0, 190.0, 20.0),
            confidence: 0.95,
            words: vec![],
        },
        OcrLine {
            text: "Left body line one".to_string(),
            bounds: Rect::new(20.0, 50.0, 180.0, 20.0),
            confidence: 0.95,
            words: vec![],
        },
    ];
    let formatter = OcrTextLayoutFormatter::new(800.0, 600.0, false);
    let blocks = formatter.blocks(&lines);
    assert!(
        blocks
            .iter()
            .any(|b| b.text.contains("Right column header")),
        "right column should remain a separate block: {blocks:?}"
    );
    assert!(
        !blocks.iter().any(
            |b| b.text.contains("Left column header") && b.text.contains("Right column header")
        ),
        "columns must not merge into one block"
    );

    let links = OcrLinkDetector::detect_web_links(
        "Docs: https://SNAPSHOTTY.app/guide/ and http://snapshotty.app/a https://example.com/1 https://example.com/2 https://example.com/3",
        OcrLinkDetector::MAX_DETECTED_LINKS,
    );
    assert_eq!(links.len(), 3);
    assert_eq!(
        OcrLinkDetector::display_string("https://github.com/snapshotty/snapshotty/"),
        "github.com/snapshotty/snapshotty"
    );
}

#[test]
fn sensitive_data_detector_and_visual_detector() {
    let line_cards = OcrLine {
        text: "Card: 4532 0151 1283 0366".to_string(),
        bounds: Rect::new(20.0, 20.0, 320.0, 24.0),
        confidence: 0.98,
        words: vec![
            OcrWord {
                text: "Card:".to_string(),
                bounds: Rect::new(20.0, 20.0, 60.0, 24.0),
                confidence: 0.98,
            },
            OcrWord {
                text: "4532".to_string(),
                bounds: Rect::new(90.0, 20.0, 55.0, 24.0),
                confidence: 0.98,
            },
            OcrWord {
                text: "0151".to_string(),
                bounds: Rect::new(150.0, 20.0, 55.0, 24.0),
                confidence: 0.98,
            },
            OcrWord {
                text: "1283".to_string(),
                bounds: Rect::new(210.0, 20.0, 55.0, 24.0),
                confidence: 0.98,
            },
            OcrWord {
                text: "0366".to_string(),
                bounds: Rect::new(270.0, 20.0, 55.0, 24.0),
                confidence: 0.98,
            },
        ],
    };
    let line_exp_label = OcrLine {
        text: "VALID THRU".to_string(),
        bounds: Rect::new(20.0, 60.0, 100.0, 20.0),
        confidence: 0.95,
        words: vec![],
    };
    let line_exp_val = OcrLine {
        text: "12/29".to_string(),
        bounds: Rect::new(135.0, 60.0, 55.0, 20.0),
        confidence: 0.95,
        words: vec![],
    };
    let line_holder = OcrLine {
        text: "JANE DOE".to_string(),
        bounds: Rect::new(20.0, 95.0, 140.0, 22.0),
        confidence: 0.95,
        words: vec![],
    };
    let line_tokens = OcrLine {
        text: "user@example.com  ghp_1234567890abcdefghij1234  separator_padding_text  eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxMjM0NTY3In0.signature1234".to_string(),
        bounds: Rect::new(20.0, 140.0, 920.0, 22.0),
        confidence: 0.97,
        words: vec![],
    };

    let categories = vec![
        SensitiveCategory::Emails,
        SensitiveCategory::PaymentCards,
        SensitiveCategory::Credentials,
    ];
    let card_words = line_cards.words.clone();
    let regions = SensitiveDataDetector::detect_from_ocr(
        &card_words,
        &[
            line_cards,
            line_exp_label,
            line_exp_val,
            line_holder,
            line_tokens,
        ],
        &categories,
    );

    let card_regions: Vec<_> = regions
        .iter()
        .filter(|r| r.category == SensitiveCategory::PaymentCards)
        .collect();
    let email_hits = regions
        .iter()
        .filter(|r| r.category == SensitiveCategory::Emails)
        .count();
    let cred_hits = regions
        .iter()
        .filter(|r| r.category == SensitiveCategory::Credentials)
        .count();

    assert!(
        !card_regions.is_empty(),
        "expected payment card regions, got {regions:?}"
    );
    let covers_card_exp_holder =
        card_regions.iter().any(|r| r.rect.max_y() >= 110.0) || card_regions.len() >= 3;
    assert!(
        covers_card_exp_holder,
        "expected card + expiry + cardholder coverage, got {card_regions:?}"
    );
    assert_eq!(email_hits, 1, "expected email detection");
    assert_eq!(
        cred_hits, 2,
        "expected GitHub token + JWT credential detections"
    );

    // Visual face/person detection on a synthetic skin-toned face with eye contrast
    let mut portrait = RgbaImage::from_pixel(240, 320, Rgba([240, 240, 245, 255]));
    for y in 40..100 {
        for x in 95..145 {
            let shade =
                if (58..66).contains(&y) && ((106..114).contains(&x) || (126..134).contains(&x)) {
                    Rgba([40, 30, 25, 255])
                } else {
                    Rgba([218, 162, 130, 255])
                };
            portrait.put_pixel(x, y, shade);
        }
    }
    let visual = VisualRedactionDetector::detect_visual(
        &DynamicImage::ImageRgba8(portrait),
        &[SensitiveCategory::Faces, SensitiveCategory::People],
        None,
    );
    assert!(
        visual
            .iter()
            .any(|r| r.category == SensitiveCategory::Faces),
        "expected synthetic face detection"
    );
    assert!(
        visual
            .iter()
            .any(|r| r.category == SensitiveCategory::People),
        "expected synthetic person detection"
    );
}

#[test]
fn foreground_auto_crop_policy_and_cutout() {
    // 1. Policy checks
    let empty = vec![0u8; 200 * 200];
    assert_eq!(
        ForegroundAutoCropPolicy::evaluate(&empty, 200, 200),
        ForegroundAutoCropDecision::Skipped("no_opaque_pixels")
    );

    let mut touches = vec![0u8; 200 * 200];
    for y in 0..80 {
        for x in 0..80 {
            touches[y * 200 + x] = 255;
        }
    }
    assert_eq!(
        ForegroundAutoCropPolicy::evaluate(&touches, 200, 200),
        ForegroundAutoCropDecision::Skipped("touches_edge")
    );

    // 2. Centered subject cutout (300x300 light background, 90x90 vivid blue subject in center)
    let mut scene = RgbaImage::from_pixel(300, 300, Rgba([242, 244, 248, 255]));
    for y in 105..195 {
        for x in 105..195 {
            scene.put_pixel(x, y, Rgba([24, 92, 210, 255]));
        }
    }
    let cutout =
        ForegroundCutoutService::extract_foreground(&DynamicImage::ImageRgba8(scene), None)
            .expect("cutout should extract centered subject");

    assert_eq!(
        cutout.image.get_pixel(5, 5)[3],
        0,
        "border pixel must be transparent"
    );
    assert!(
        cutout.image.get_pixel(150, 150)[3] > 240,
        "subject center must be opaque"
    );
    match cutout.auto_crop {
        ForegroundAutoCropDecision::Suggested(rect) => {
            assert!(
                rect.x >= 95.0 && rect.x <= 106.0,
                "unexpected crop x: {}",
                rect.x
            );
            assert!(
                rect.width >= 90.0 && rect.width <= 110.0,
                "unexpected crop width: {}",
                rect.width
            );
        }
        other => panic!("expected Suggested auto-crop rect, got {other:?}"),
    }
}

#[test]
fn png_phys_dpi_jpeg_webp_optimizer_and_avif_heic_errors() {
    let mut img = RgbaImage::from_pixel(120, 80, Rgba([0, 0, 0, 0]));
    for y in 10..70 {
        for x in 10..110 {
            img.put_pixel(x, y, Rgba([220, 40, 40, 255]));
        }
    }
    let dyn_img = DynamicImage::ImageRgba8(img);

    // PNG with scale_factor = 2.0 -> 144 DPI -> round(144 / 0.0254) = 5669 px/m
    let png_bytes = ImageEncoder::encode_to_bytes(&dyn_img, ImageFormatOption::Png, 1.0, 2.0, true)
        .expect("PNG encode");
    let phys_pos = png_bytes
        .windows(4)
        .position(|w| w == b"pHYs")
        .expect("pHYs chunk must exist");
    let x_ppm = u32::from_be_bytes(png_bytes[phys_pos + 4..phys_pos + 8].try_into().unwrap());
    let y_ppm = u32::from_be_bytes(png_bytes[phys_pos + 8..phys_pos + 12].try_into().unwrap());
    let unit = png_bytes[phys_pos + 12];
    assert_eq!(x_ppm, 5669);
    assert_eq!(y_ppm, 5669);
    assert_eq!(unit, 1);

    // JPEG flattens alpha onto white
    let jpg_bytes =
        ImageEncoder::encode_to_bytes(&dyn_img, ImageFormatOption::Jpeg, 0.9, 1.0, false)
            .expect("JPEG encode");
    let decoded_jpg = image::load_from_memory(&jpg_bytes).unwrap().to_rgb8();
    let corner = decoded_jpg.get_pixel(0, 0);
    assert_eq!(
        *corner,
        Rgb([255, 255, 255]),
        "transparent corner must flatten to white"
    );

    // WebP encode
    let webp_bytes =
        ImageEncoder::encode_to_bytes(&dyn_img, ImageFormatOption::Webp, 0.85, 1.0, false)
            .expect("WebP encode");
    assert_eq!(&webp_bytes[..4], b"RIFF");
    assert_eq!(&webp_bytes[8..12], b"WEBP");

    // Optimizer downscale + file size cap
    let (opt_bytes, opt_fmt) = ImageOptimizer::optimize(
        &dyn_img,
        ImageFormatOption::Jpeg,
        0.95,
        Some(60),
        None,
        Some(4),
    )
    .expect("optimize JPEG");
    assert_eq!(opt_fmt, ImageFormatOption::Jpeg);
    assert!(opt_bytes.len() <= 4096);
    let opt_decoded = image::load_from_memory(&opt_bytes).unwrap();
    assert_eq!(opt_decoded.dimensions(), (60, 40));

    // HEIC/AVIF: never silently write PNG bytes; return UnsupportedFormat when encoder unavailable
    if !ImageEncoderSupport::can_encode(ImageFormatOption::Heic) {
        let err = ImageEncoder::encode_to_bytes(&dyn_img, ImageFormatOption::Heic, 0.9, 1.0, false)
            .unwrap_err();
        assert!(matches!(err, MediaError::UnsupportedFormat(_)));
    }
    if ImageEncoderSupport::can_encode(ImageFormatOption::Avif) {
        let avif =
            ImageEncoder::encode_to_bytes(&dyn_img, ImageFormatOption::Avif, 0.8, 1.0, false)
                .expect("AVIF encode via ffmpeg");
        assert!(!avif.starts_with(b"\x89PNG"));
    }
}

#[test]
fn gif_resizer_preserves_delays_and_repeat_count() {
    let dir = tempfile::tempdir().unwrap();
    let in_path = dir.path().join("input.gif");
    let out_path = dir.path().join("resized.gif");

    // Create 2-frame GIF with distinct delays (70ms -> 7, 130ms -> 13) and Finite(3) repeat
    {
        let file = std::fs::File::create(&in_path).unwrap();
        let mut enc = Encoder::new(file, 40, 40, &[]).unwrap();
        enc.set_repeat(Repeat::Finite(3)).unwrap();

        let mut f1_px = vec![255u8; 40 * 40 * 4];
        let mut f1 = Frame::from_rgba_speed(40, 40, &mut f1_px, 10);
        f1.delay = 7;
        enc.write_frame(&f1).unwrap();

        let mut f2_px = vec![0u8; 40 * 40 * 4];
        for px in f2_px.as_chunks_mut::<4>().0 {
            px[0] = 200;
            px[3] = 255;
        }
        let mut f2 = Frame::from_rgba_speed(40, 40, &mut f2_px, 10);
        f2.delay = 13;
        enc.write_frame(&f2).unwrap();
    }

    GifResizer::resize_gif(&in_path, &out_path, 20, 20, None).expect("resize_gif");

    let out_bytes = std::fs::read(&out_path).unwrap();
    let mut dec_opts = gif::DecodeOptions::new();
    dec_opts.set_color_output(gif::ColorOutput::RGBA);
    let mut dec = dec_opts.read_info(Cursor::new(&out_bytes)).unwrap();
    assert_eq!(dec.width(), 20);
    assert_eq!(dec.height(), 20);
    assert_eq!(dec.repeat(), Repeat::Finite(3));

    let mut delays = Vec::new();
    while let Some(frame) = dec.read_next_frame().unwrap() {
        delays.push(frame.delay);
    }
    assert_eq!(delays, vec![7, 13]);

    // Also verify GifConverter on a missing video returns explicit error
    let missing_err = GifConverter::convert_video_to_gif(
        &dir.path().join("missing.mp4"),
        &dir.path().join("out.gif"),
        None,
        None,
        None,
    )
    .unwrap_err();
    assert!(matches!(missing_err, MediaError::GifConversionFailed(_)));
}

#[test]
fn translation_segments_and_remote_block_parsing() {
    let seg = TranslationTextSegments::new("Hello\n\nWorld\r\nThird");
    assert_eq!(seg.translatable_texts(), vec!["Hello", "World", "Third"]);
    assert_eq!(
        seg.rebuilt(&["Xin chao".into(), "The gioi".into(), "Ba".into()]),
        "Xin chao\n\nThe gioi\nBa"
    );

    let parsed = RemoteBlockTranslator::parse(
        "Here is the JSON:\n```json\n{\"items\":[{\"id\":1,\"text\":\"Bonjur\"},{\"id\":0,\"text\":\"Salut\"}]}\n```",
        2,
    );
    assert_eq!(
        parsed,
        vec![Some("Salut".to_string()), Some("Bonjur".to_string())]
    );

    assert_eq!(
        TranslationEngineSelection::from_persisted("builtin"),
        TranslationEngineSelection::Builtin
    );
    let id = Uuid::new_v4();
    assert_eq!(
        TranslationEngineSelection::from_persisted(&format!("custom:{id}")),
        TranslationEngineSelection::Custom(id)
    );
    assert!(TranslationLanguage::from_identifier("vi").is_some());

    // Custom selection with missing model must error explicitly (never fall back silently)
    let dummy_model: CustomOcrModel = serde_json::from_value(serde_json::json!({
        "id": Uuid::new_v4(),
        "name": "Unused",
        "baseURL": "https://example.invalid",
        "modelIdentifier": "m",
        "hasAPIKey": false
    }))
    .unwrap();
    let err = TranslationEngineResolver::translate_lines(
        &["hello".into()],
        "fr",
        &TranslationEngineSelection::Custom(id),
        &[dummy_model],
        None,
    )
    .unwrap_err();
    assert!(matches!(err, MediaError::CustomModelNotFound(_)));
}
