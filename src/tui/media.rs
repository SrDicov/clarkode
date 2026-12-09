//! Media previews: a minimal, bounded PNG decoder painted with half blocks,
//! and a metadata card for everything else.
//!
//! Hard rule: a decompression bomb must be impossible. The IDAT stream is
//! capped while inflating (16 MiB), the image is capped before allocating
//! (4096x4096 px), and only non-interlaced 8-bit gray/RGB/gray-alpha/RGBA PNG
//! is accepted. Everything else degrades to a card, never to an error.

use std::path::Path;

use super::markdown::{Span, StyledLine};
use super::theme::Style;

/// Hard limits.
pub const MAX_INFLATED: usize = 16 << 20;
pub const MAX_SIDE: u32 = 4096;
pub const MAX_PIXELS: u64 = 4096 * 4096;
/// A file bigger than this is not worth decoding.
const MAX_FILE: u64 = 64 << 20;

/// What a media path produced.
pub enum Preview {
    Lines(Vec<StyledLine>),
    Card(String),
}

const PNG_SIGNATURE: &[u8] = b"\x89PNG\r\n\x1a\n";

/// Decode a file into paintable lines or a one-line card.
pub fn preview(path: &Path, cols: usize, rows: usize) -> Preview {
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| path.display().to_string());
    let meta = match std::fs::metadata(path) {
        Ok(m) => m,
        Err(e) => return Preview::Card(format!("▧ {name} · {e}")),
    };
    if !meta.is_file() {
        return Preview::Card(format!("▧ {name} · not a file"));
    }
    if meta.len() > MAX_FILE {
        return Preview::Card(format!("▧ {name} · {} B · too big to preview", meta.len()));
    }
    let bytes = match std::fs::read(path) {
        Ok(b) => b,
        Err(e) => return Preview::Card(format!("▧ {name} · {e}")),
    };
    if !bytes.starts_with(PNG_SIGNATURE) {
        return Preview::Card(format!("▧ {name} · {} B · no inline preview", meta.len()));
    }
    match decode_png(&bytes) {
        Ok((w, h, rgb)) => Preview::Lines(half_blocks(&rgb, w, h, cols, rows.saturating_sub(1))),
        Err(reason) => Preview::Card(format!("▧ {name} · {} B · {reason}", meta.len())),
    }
}

// ---------------------------------------------------------------------------
// Inflate (RFC 1951) with a hard output cap

struct Bits<'a> {
    data: &'a [u8],
    pos: usize,
    acc: u32,
    left: u32,
}

impl<'a> Bits<'a> {
    fn new(data: &'a [u8]) -> Bits<'a> {
        Bits {
            data,
            pos: 0,
            acc: 0,
            left: 0,
        }
    }

    fn bit(&mut self) -> Result<u32, &'static str> {
        if self.left == 0 {
            let b = *self.data.get(self.pos).ok_or("truncated deflate")?;
            self.pos += 1;
            self.acc = b as u32;
            self.left = 8;
        }
        let b = self.acc & 1;
        self.acc >>= 1;
        self.left -= 1;
        Ok(b)
    }

    fn bits(&mut self, n: u32) -> Result<u32, &'static str> {
        let mut v = 0;
        for i in 0..n {
            v |= self.bit()? << i;
        }
        Ok(v)
    }

    fn align(&mut self) {
        self.left = 0;
    }
}

struct Huff {
    counts: [u16; 16],
    symbols: Vec<u16>,
}

fn huffman(lengths: &[u16]) -> Huff {
    let mut counts = [0u16; 16];
    for &l in lengths {
        counts[l as usize] += 1;
    }
    counts[0] = 0;
    let mut offs = [0u16; 16];
    for i in 1..16 {
        offs[i] = offs[i - 1] + counts[i - 1];
    }
    let mut symbols = vec![0u16; lengths.len()];
    for (sym, &l) in lengths.iter().enumerate() {
        if l != 0 {
            symbols[offs[l as usize] as usize] = sym as u16;
            offs[l as usize] += 1;
        }
    }
    Huff { counts, symbols }
}

fn decode(b: &mut Bits<'_>, h: &Huff) -> Result<u16, &'static str> {
    let mut code = 0i32;
    let mut first = 0i32;
    let mut index = 0i32;
    for len in 1..=15 {
        code |= b.bit()? as i32;
        let count = h.counts[len] as i32;
        if code - first < count {
            return Ok(h.symbols[(index + code - first) as usize]);
        }
        index += count;
        first = (first + count) << 1;
        code <<= 1;
    }
    Err("bad huffman code")
}

const LEN_BASE: [u16; 29] = [
    3, 4, 5, 6, 7, 8, 9, 10, 11, 13, 15, 17, 19, 23, 27, 31, 35, 43, 51, 59, 67, 83, 99, 115, 131,
    163, 195, 227, 258,
];
const LEN_EXTRA: [u8; 29] = [
    0, 0, 0, 0, 0, 0, 0, 0, 1, 1, 1, 1, 2, 2, 2, 2, 3, 3, 3, 3, 4, 4, 4, 4, 5, 5, 5, 5, 0,
];
const DIST_BASE: [u16; 30] = [
    1, 2, 3, 4, 5, 7, 9, 13, 17, 25, 33, 49, 65, 97, 129, 193, 257, 385, 513, 769, 1025, 1537,
    2049, 3073, 4097, 6145, 8193, 12289, 16385, 24577,
];
const DIST_EXTRA: [u8; 30] = [
    0, 0, 0, 0, 1, 1, 2, 2, 3, 3, 4, 4, 5, 5, 6, 6, 7, 7, 8, 8, 9, 9, 10, 10, 11, 11, 12, 12, 13,
    13,
];

fn inflate_block(
    b: &mut Bits<'_>,
    out: &mut Vec<u8>,
    lit: &Huff,
    dist: &Huff,
    max: usize,
) -> Result<(), &'static str> {
    loop {
        let sym = decode(b, lit)?;
        if sym < 256 {
            if out.len() >= max {
                return Err("deflate output too large");
            }
            out.push(sym as u8);
            continue;
        }
        if sym == 256 {
            return Ok(());
        }
        let li = sym as usize - 257;
        if li >= LEN_BASE.len() {
            return Err("bad length symbol");
        }
        let len = LEN_BASE[li] as usize + b.bits(LEN_EXTRA[li] as u32)? as usize;
        let ds = decode(b, dist)? as usize;
        if ds >= DIST_BASE.len() {
            return Err("bad distance symbol");
        }
        let d = DIST_BASE[ds] as usize + b.bits(DIST_EXTRA[ds] as u32)? as usize;
        if d > out.len() {
            return Err("distance before start");
        }
        if out.len() + len > max {
            return Err("deflate output too large");
        }
        for _ in 0..len {
            let v = out[out.len() - d];
            out.push(v);
        }
    }
}

fn inflate(data: &[u8], max: usize) -> Result<Vec<u8>, &'static str> {
    let mut b = Bits::new(data);
    let mut out = Vec::new();
    loop {
        let last = b.bit()?;
        match b.bits(2)? {
            0 => {
                b.align();
                let len = b.bits(16)? as usize;
                let nlen = b.bits(16)? as usize;
                if len != (!nlen & 0xffff) {
                    return Err("bad stored length");
                }
                if out.len() + len > max {
                    return Err("deflate output too large");
                }
                for _ in 0..len {
                    out.push(b.bits(8)? as u8);
                }
            }
            1 => {
                let mut l = [0u16; 288];
                for (i, v) in l.iter_mut().enumerate() {
                    *v = match i {
                        0..=143 => 8,
                        144..=255 => 9,
                        256..=279 => 7,
                        _ => 8,
                    };
                }
                let lit = huffman(&l);
                let dist = huffman(&[5u16; 30]);
                inflate_block(&mut b, &mut out, &lit, &dist, max)?;
            }
            2 => {
                let hlit = b.bits(5)? as usize + 257;
                let hdist = b.bits(5)? as usize + 1;
                let hclen = b.bits(4)? as usize + 4;
                const ORDER: [usize; 19] = [
                    16, 17, 18, 0, 8, 7, 9, 6, 10, 5, 11, 4, 12, 3, 13, 2, 14, 1, 15,
                ];
                let mut cl = [0u16; 19];
                for &o in ORDER.iter().take(hclen) {
                    cl[o] = b.bits(3)? as u16;
                }
                let clh = huffman(&cl);
                let mut lens = Vec::with_capacity(hlit + hdist);
                while lens.len() < hlit + hdist {
                    match decode(&mut b, &clh)? {
                        n @ 0..=15 => lens.push(n),
                        16 => {
                            let prev = *lens.last().ok_or("repeat with no previous")?;
                            for _ in 0..3 + b.bits(2)? {
                                lens.push(prev);
                            }
                        }
                        17 => {
                            let n = 3 + b.bits(3)? as usize;
                            lens.extend(std::iter::repeat_n(0, n));
                        }
                        _ => {
                            let n = 11 + b.bits(7)? as usize;
                            lens.extend(std::iter::repeat_n(0, n));
                        }
                    }
                }
                lens.truncate(hlit + hdist);
                let lit = huffman(&lens[..hlit]);
                let dist = huffman(&lens[hlit..]);
                inflate_block(&mut b, &mut out, &lit, &dist, max)?;
            }
            _ => return Err("bad block type"),
        }
        if last == 1 {
            return Ok(out);
        }
    }
}

/// zlib wrapper: 2-byte header, deflate, adler32 (not verified).
fn zlib_inflate(data: &[u8], max: usize) -> Result<Vec<u8>, &'static str> {
    if data.len() < 2 {
        return Err("truncated zlib");
    }
    let (cmf, flg) = (data[0], data[1]);
    if cmf & 0x0f != 8 || !((cmf as u16) * 256 + flg as u16).is_multiple_of(31) {
        return Err("bad zlib header");
    }
    inflate(&data[2..], max)
}

// ---------------------------------------------------------------------------
// PNG

/// Decode a PNG into (width, height, RGB8 pixels). Bounded at every step.
pub fn decode_png(data: &[u8]) -> Result<(u32, u32, Vec<u8>), &'static str> {
    if !data.starts_with(PNG_SIGNATURE) {
        return Err("not a png");
    }
    let mut pos = PNG_SIGNATURE.len();
    let (mut w, mut h, mut channels) = (0u32, 0u32, 0usize);
    let mut idat = Vec::new();
    let mut seen_ihdr = false;
    while pos + 8 <= data.len() {
        let len = u32::from_be_bytes(data[pos..pos + 4].try_into().unwrap()) as usize;
        let kind = &data[pos + 4..pos + 8];
        let body = pos + 8;
        if body + len > data.len() {
            return Err("truncated chunk");
        }
        match kind {
            b"IHDR" => {
                if len < 13 {
                    return Err("short IHDR");
                }
                let d = &data[body..body + 13];
                w = u32::from_be_bytes(d[0..4].try_into().unwrap());
                h = u32::from_be_bytes(d[4..8].try_into().unwrap());
                if w == 0
                    || h == 0
                    || w > MAX_SIDE
                    || h > MAX_SIDE
                    || w as u64 * h as u64 > MAX_PIXELS
                {
                    return Err("image too large");
                }
                if d[8] != 8 {
                    return Err("only 8-bit png");
                }
                channels = match d[9] {
                    0 => 1,
                    2 => 3,
                    4 => 2,
                    6 => 4,
                    _ => return Err("unsupported color type"),
                };
                if d[12] != 0 {
                    return Err("interlaced png");
                }
                seen_ihdr = true;
            }
            b"IDAT" => {
                if idat.len() + len > MAX_INFLATED {
                    return Err("png data too large");
                }
                idat.extend_from_slice(&data[body..body + len]);
            }
            b"IEND" => break,
            _ => {}
        }
        pos = body + len + 4;
    }
    if !seen_ihdr || idat.is_empty() {
        return Err("missing IHDR or IDAT");
    }
    let stride = w as usize * channels;
    let expected = h as usize * (1 + stride);
    if expected > MAX_INFLATED {
        return Err("image too large");
    }
    let raw = zlib_inflate(&idat, expected)?;
    if raw.len() < expected {
        return Err("short image data");
    }
    // Unfilter in place, row by row.
    let mut prev = vec![0u8; stride];
    let mut pixels = vec![0u8; stride * h as usize];
    for y in 0..h as usize {
        let src = &raw[y * (1 + stride)..(y + 1) * (1 + stride)];
        let filter = src[0];
        let row = &mut pixels[y * stride..(y + 1) * stride];
        row.copy_from_slice(&src[1..]);
        for x in 0..stride {
            let a = if x >= channels { row[x - channels] } else { 0 };
            let b = prev[x];
            let c = if x >= channels { prev[x - channels] } else { 0 };
            let v = match filter {
                0 => 0,
                1 => a,
                2 => b,
                3 => ((a as u16 + b as u16) / 2) as u8,
                4 => paeth(a, b, c),
                _ => return Err("bad png filter"),
            };
            row[x] = row[x].wrapping_add(v);
        }
        prev.copy_from_slice(row);
    }
    // Normalize to RGB over black.
    let mut rgb = Vec::with_capacity(w as usize * h as usize * 3);
    for px in pixels.chunks_exact(channels) {
        let (r, g, b) = match channels {
            1 => (px[0], px[0], px[0]),
            2 => {
                let a = px[1] as u16;
                (
                    (px[0] as u16 * a / 255) as u8,
                    (px[0] as u16 * a / 255) as u8,
                    (px[0] as u16 * a / 255) as u8,
                )
            }
            3 => (px[0], px[1], px[2]),
            _ => {
                let a = px[3] as u16;
                (
                    (px[0] as u16 * a / 255) as u8,
                    (px[1] as u16 * a / 255) as u8,
                    (px[2] as u16 * a / 255) as u8,
                )
            }
        };
        rgb.extend_from_slice(&[r, g, b]);
    }
    Ok((w, h, rgb))
}

fn paeth(a: u8, b: u8, c: u8) -> u8 {
    let p = a as i16 + b as i16 - c as i16;
    let (pa, pb, pc) = (
        (p - a as i16).abs(),
        (p - b as i16).abs(),
        (p - c as i16).abs(),
    );
    if pa <= pb && pa <= pc {
        a
    } else if pb <= pc {
        b
    } else {
        c
    }
}

/// Paint RGB pixels as `▀` cells: foreground is the top pixel, background the
/// bottom one.
fn half_blocks(rgb: &[u8], w: u32, h: u32, cols: usize, max_rows: usize) -> Vec<StyledLine> {
    let (w, h) = (w as usize, h as usize);
    let max_cols = cols.max(1);
    let max_rows = max_rows.max(1);
    // Integer nearest-neighbour downscale; never upscale.
    let sx = w.div_ceil(max_cols).max(1);
    let sy = h.div_ceil(max_rows * 2).max(1);
    let out_w = (w / sx).max(1);
    let out_h = (h / sy).max(1);
    let px = |x: usize, y: usize| -> (u8, u8, u8) {
        let i = (y.min(h - 1) * w + x.min(w - 1)) * 3;
        (rgb[i], rgb[i + 1], rgb[i + 2])
    };
    let mut lines = Vec::new();
    let mut y = 0;
    while y < out_h {
        let mut spans = Vec::with_capacity(out_w);
        for x in 0..out_w {
            let top = px(x, y);
            let bottom = if y + 1 < out_h { px(x, y + 1) } else { top };
            spans.push(Span {
                link: None,
                style: Style::Cell {
                    fg: top,
                    bg: bottom,
                },
                text: "▀".into(),
            });
        }
        lines.push(StyledLine { spans });
        y += 2;
    }
    lines
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A valid 2x2 RGB PNG with a stored (uncompressed) deflate block.
    fn tiny_png() -> Vec<u8> {
        let raw: [u8; 14] = [
            0, 255, 0, 0, 0, 255, 0, // row 0: filter 0, red, green
            0, 0, 0, 255, 255, 255, 255, // row 1: filter 0, blue, white
        ];
        let mut z = vec![0x78, 0x01, 0x01, raw.len() as u8, 0x00, 0xf1, 0xff];
        z.extend_from_slice(&raw);
        z.extend_from_slice(&[0, 0, 0, 0]); // adler32 is not verified
        let mut png = PNG_SIGNATURE.to_vec();
        let mut chunk = |kind: &[u8], body: &[u8]| {
            png.extend_from_slice(&(body.len() as u32).to_be_bytes());
            png.extend_from_slice(kind);
            png.extend_from_slice(body);
            png.extend_from_slice(&[0, 0, 0, 0]); // crc is not verified
        };
        let mut ihdr = Vec::new();
        ihdr.extend_from_slice(&2u32.to_be_bytes());
        ihdr.extend_from_slice(&2u32.to_be_bytes());
        ihdr.extend_from_slice(&[8, 2, 0, 0, 0]);
        chunk(b"IHDR", &ihdr);
        chunk(b"IDAT", &z);
        chunk(b"IEND", &[]);
        png
    }

    #[test]
    fn decodes_a_tiny_png() {
        let (w, h, rgb) = decode_png(&tiny_png()).unwrap();
        assert_eq!((w, h), (2, 2));
        assert_eq!(rgb, [255, 0, 0, 0, 255, 0, 0, 0, 255, 255, 255, 255]);
    }

    #[test]
    fn paints_half_blocks() {
        let (w, h, rgb) = decode_png(&tiny_png()).unwrap();
        let lines = half_blocks(&rgb, w, h, 80, 10);
        assert_eq!(lines.len(), 1, "2 pixel rows = 1 cell row");
        assert_eq!(lines[0].spans.len(), 2);
        assert_eq!(lines[0].spans[0].text, "▀");
        assert_eq!(
            lines[0].spans[0].style,
            Style::Cell {
                fg: (255, 0, 0),
                bg: (0, 0, 255)
            },
            "top pixel is the foreground"
        );
    }

    #[test]
    fn rejects_without_panicking() {
        assert!(decode_png(b"not a png").is_err());
        // Interlaced
        let mut png = tiny_png();
        let ihdr = PNG_SIGNATURE.len() + 8;
        png[ihdr + 12] = 1;
        assert_eq!(decode_png(&png), Err("interlaced png"));
        // 16-bit
        let mut png = tiny_png();
        png[ihdr + 8] = 16;
        assert_eq!(decode_png(&png), Err("only 8-bit png"));
        // Absurd dimensions are rejected before any allocation.
        let mut png = tiny_png();
        png[ihdr..ihdr + 4].copy_from_slice(&100_000u32.to_be_bytes());
        assert_eq!(decode_png(&png), Err("image too large"));
        // Truncated
        let png = tiny_png();
        assert!(decode_png(&png[..png.len() / 2]).is_err());
    }

    #[test]
    fn inflate_respects_the_cap() {
        // zlib header + stored block of 1000 bytes, capped at 10.
        let mut z = vec![0x78, 0x01, 0x01, 0xe8, 0x03, 0x17, 0xfc];
        z.extend(std::iter::repeat_n(b'a', 1000));
        assert!(zlib_inflate(&z, 10).is_err());
        assert_eq!(zlib_inflate(&z, 1000).unwrap().len(), 1000);
    }

    #[test]
    fn preview_cards_unsupported_files() {
        let dir = std::env::temp_dir().join(format!("clarkode-media-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let jpg = dir.join("foto.jpg");
        std::fs::write(&jpg, [0xff, 0xd8, 0xff, 0xe0]).unwrap();
        match preview(&jpg, 80, 20) {
            Preview::Card(c) => assert!(
                c.contains("foto.jpg") && c.contains("no inline preview"),
                "{c}"
            ),
            _ => panic!("a jpeg must be a card"),
        }
        let png = dir.join("ok.png");
        std::fs::write(&png, tiny_png()).unwrap();
        match preview(&png, 80, 20) {
            Preview::Lines(l) => assert_eq!(l.len(), 1),
            Preview::Card(c) => panic!("valid png became a card: {c}"),
        }
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn fuzz_png_never_panics() {
        let mut st = 0xfeed_face_0000_1234u64;
        for _ in 0..5000 {
            let len = (crate::core::test_rand(&mut st) % 512) as usize;
            let bytes: Vec<u8> = (0..len)
                .map(|_| (crate::core::test_rand(&mut st) & 0xff) as u8)
                .collect();
            let _ = decode_png(&bytes);
        }
    }
}
