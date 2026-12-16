//! Baseline JPEG as Bun.Image writes `.jpeg({ quality })`: libjpeg's
//! defaults, so JFIF, the Annex K tables scaled by libjpeg's quality curve,
//! 4:2:0 chroma and the standard Huffman tables. Alpha is dropped.

const LUMA_QUANT: [u8; 64] = [
    16, 11, 10, 16, 24, 40, 51, 61, 12, 12, 14, 19, 26, 58, 60, 55, 14, 13, 16, 24, 40, 57, 69, 56, 14, 17, 22, 29, 51, 87, 80, 62,
    18, 22, 37, 56, 68, 109, 103, 77, 24, 35, 55, 64, 81, 104, 113, 92, 49, 64, 78, 87, 103, 121, 120, 101, 72, 92, 95, 98, 112,
    100, 103, 99,
];

const CHROMA_QUANT: [u8; 64] = [
    17, 18, 24, 47, 99, 99, 99, 99, 18, 21, 26, 66, 99, 99, 99, 99, 24, 26, 56, 99, 99, 99, 99, 99, 47, 66, 99, 99, 99, 99, 99, 99,
    99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99,
];

/// Raster index of each zigzag position.
const ZIGZAG: [usize; 64] = [
    0, 1, 8, 16, 9, 2, 3, 10, 17, 24, 32, 25, 18, 11, 4, 5, 12, 19, 26, 33, 40, 48, 41, 34, 27, 20, 13, 6, 7, 14, 21, 28, 35, 42,
    49, 56, 57, 50, 43, 36, 29, 22, 15, 23, 30, 37, 44, 51, 58, 59, 52, 45, 38, 31, 39, 46, 53, 60, 61, 54, 47, 55, 62, 63,
];

const LUMA_DC_BITS: [u8; 16] = [0, 1, 5, 1, 1, 1, 1, 1, 1, 0, 0, 0, 0, 0, 0, 0];
const CHROMA_DC_BITS: [u8; 16] = [0, 3, 1, 1, 1, 1, 1, 1, 1, 1, 1, 0, 0, 0, 0, 0];
const DC_VALUES: [u8; 12] = [0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11];
const LUMA_AC_BITS: [u8; 16] = [0, 2, 1, 3, 3, 2, 4, 3, 5, 5, 4, 4, 0, 0, 1, 0x7d];
const LUMA_AC_VALUES: [u8; 162] = [
    0x01, 0x02, 0x03, 0x00, 0x04, 0x11, 0x05, 0x12, 0x21, 0x31, 0x41, 0x06, 0x13, 0x51, 0x61, 0x07, 0x22, 0x71, 0x14, 0x32, 0x81,
    0x91, 0xa1, 0x08, 0x23, 0x42, 0xb1, 0xc1, 0x15, 0x52, 0xd1, 0xf0, 0x24, 0x33, 0x62, 0x72, 0x82, 0x09, 0x0a, 0x16, 0x17, 0x18,
    0x19, 0x1a, 0x25, 0x26, 0x27, 0x28, 0x29, 0x2a, 0x34, 0x35, 0x36, 0x37, 0x38, 0x39, 0x3a, 0x43, 0x44, 0x45, 0x46, 0x47, 0x48,
    0x49, 0x4a, 0x53, 0x54, 0x55, 0x56, 0x57, 0x58, 0x59, 0x5a, 0x63, 0x64, 0x65, 0x66, 0x67, 0x68, 0x69, 0x6a, 0x73, 0x74, 0x75,
    0x76, 0x77, 0x78, 0x79, 0x7a, 0x83, 0x84, 0x85, 0x86, 0x87, 0x88, 0x89, 0x8a, 0x92, 0x93, 0x94, 0x95, 0x96, 0x97, 0x98, 0x99,
    0x9a, 0xa2, 0xa3, 0xa4, 0xa5, 0xa6, 0xa7, 0xa8, 0xa9, 0xaa, 0xb2, 0xb3, 0xb4, 0xb5, 0xb6, 0xb7, 0xb8, 0xb9, 0xba, 0xc2, 0xc3,
    0xc4, 0xc5, 0xc6, 0xc7, 0xc8, 0xc9, 0xca, 0xd2, 0xd3, 0xd4, 0xd5, 0xd6, 0xd7, 0xd8, 0xd9, 0xda, 0xe1, 0xe2, 0xe3, 0xe4, 0xe5,
    0xe6, 0xe7, 0xe8, 0xe9, 0xea, 0xf1, 0xf2, 0xf3, 0xf4, 0xf5, 0xf6, 0xf7, 0xf8, 0xf9, 0xfa,
];
const CHROMA_AC_BITS: [u8; 16] = [0, 2, 1, 2, 4, 4, 3, 4, 7, 5, 4, 4, 0, 1, 2, 0x77];
const CHROMA_AC_VALUES: [u8; 162] = [
    0x00, 0x01, 0x02, 0x03, 0x11, 0x04, 0x05, 0x21, 0x31, 0x06, 0x12, 0x41, 0x51, 0x07, 0x61, 0x71, 0x13, 0x22, 0x32, 0x81, 0x08,
    0x14, 0x42, 0x91, 0xa1, 0xb1, 0xc1, 0x09, 0x23, 0x33, 0x52, 0xf0, 0x15, 0x62, 0x72, 0xd1, 0x0a, 0x16, 0x24, 0x34, 0xe1, 0x25,
    0xf1, 0x17, 0x18, 0x19, 0x1a, 0x26, 0x27, 0x28, 0x29, 0x2a, 0x35, 0x36, 0x37, 0x38, 0x39, 0x3a, 0x43, 0x44, 0x45, 0x46, 0x47,
    0x48, 0x49, 0x4a, 0x53, 0x54, 0x55, 0x56, 0x57, 0x58, 0x59, 0x5a, 0x63, 0x64, 0x65, 0x66, 0x67, 0x68, 0x69, 0x6a, 0x73, 0x74,
    0x75, 0x76, 0x77, 0x78, 0x79, 0x7a, 0x82, 0x83, 0x84, 0x85, 0x86, 0x87, 0x88, 0x89, 0x8a, 0x92, 0x93, 0x94, 0x95, 0x96, 0x97,
    0x98, 0x99, 0x9a, 0xa2, 0xa3, 0xa4, 0xa5, 0xa6, 0xa7, 0xa8, 0xa9, 0xaa, 0xb2, 0xb3, 0xb4, 0xb5, 0xb6, 0xb7, 0xb8, 0xb9, 0xba,
    0xc2, 0xc3, 0xc4, 0xc5, 0xc6, 0xc7, 0xc8, 0xc9, 0xca, 0xd2, 0xd3, 0xd4, 0xd5, 0xd6, 0xd7, 0xd8, 0xd9, 0xda, 0xe2, 0xe3, 0xe4,
    0xe5, 0xe6, 0xe7, 0xe8, 0xe9, 0xea, 0xf2, 0xf3, 0xf4, 0xf5, 0xf6, 0xf7, 0xf8, 0xf9, 0xfa,
];

/// `jpeg_quality_scaling` and `jpeg_add_quant_table` with baseline clamping.
fn scaled(table: &[u8; 64], quality: u8) -> [u16; 64] {
    let quality = u32::from(quality.clamp(1, 100));
    let scale = if quality < 50 { 5000 / quality } else { 200 - quality * 2 };
    table.map(|value| ((u32::from(value) * scale + 50) / 100).clamp(1, 255) as u16)
}

/// Annex C: the (length, code) of every symbol of a table.
fn huffman(bits: &[u8; 16], values: &[u8]) -> [(u8, u16); 256] {
    let mut table = [(0u8, 0u16); 256];
    let mut code = 0u16;
    let mut next = values.iter();
    for (index, &count) in bits.iter().enumerate() {
        for _ in 0..count {
            if let Some(&symbol) = next.next() {
                table[usize::from(symbol)] = (index as u8 + 1, code);
            }
            code += 1;
        }
        code <<= 1;
    }
    table
}

struct BitWriter {
    out: Vec<u8>,
    buffer: u32,
    count: u32,
}

impl BitWriter {
    fn put(&mut self, length: u8, code: u16) {
        self.buffer = (self.buffer << length) | u32::from(code);
        self.count += u32::from(length);
        while self.count >= 8 {
            let byte = (self.buffer >> (self.count - 8)) as u8;
            self.out.push(byte);
            if byte == 0xff {
                self.out.push(0);
            }
            self.count -= 8;
        }
        self.buffer &= (1 << self.count) - 1;
    }

    fn pad(&mut self) {
        if self.count > 0 {
            let fill = 8 - self.count as u8;
            self.put(fill, (1 << fill) - 1);
        }
    }
}

/// The magnitude category and its bits of a coefficient (section F.1.2.1).
fn category(value: i32) -> (u8, u16) {
    let size = 32 - value.unsigned_abs().leading_zeros();
    let bits = (if value < 0 { value - 1 } else { value }) as u32 & ((1 << size) - 1);
    (size as u8, bits as u16)
}

struct Tables {
    quant: [u16; 64],
    dc: [(u8, u16); 256],
    ac: [(u8, u16); 256],
}

/// The 8×8 DCT-II basis: `basis[u][x] = C(u)/2 · cos((2x+1)uπ/16)`.
fn basis() -> [[f32; 8]; 8] {
    let mut basis = [[0f32; 8]; 8];
    for (u, row) in basis.iter_mut().enumerate() {
        let scale = if u == 0 { std::f32::consts::FRAC_1_SQRT_2 } else { 1.0 } / 2.0;
        for (x, value) in row.iter_mut().enumerate() {
            *value = scale * ((2 * x + 1) as f32 * u as f32 * std::f32::consts::PI / 16.0).cos();
        }
    }
    basis
}

fn block(writer: &mut BitWriter, samples: &[f32; 64], basis: &[[f32; 8]; 8], tables: &Tables, previous_dc: &mut i32) {
    let mut rows = [0f32; 64];
    for y in 0..8 {
        for u in 0..8 {
            rows[y * 8 + u] = (0..8).map(|x| basis[u][x] * (samples[y * 8 + x] - 128.0)).sum();
        }
    }
    let mut levels = [0i32; 64];
    for v in 0..8 {
        for u in 0..8 {
            let coefficient: f32 = (0..8).map(|y| basis[v][y] * rows[y * 8 + u]).sum();
            levels[v * 8 + u] = (coefficient / f32::from(tables.quant[v * 8 + u])).round() as i32;
        }
    }
    let dc = levels[0];
    let (size, bits) = category(dc - *previous_dc);
    *previous_dc = dc;
    let (length, code) = tables.dc[usize::from(size)];
    writer.put(length, code);
    writer.put(size, bits);
    let mut run = 0u8;
    for &index in &ZIGZAG[1..] {
        let level = levels[index];
        if level == 0 {
            run += 1;
            continue;
        }
        while run > 15 {
            let (length, code) = tables.ac[0xf0];
            writer.put(length, code);
            run -= 16;
        }
        let (size, bits) = category(level);
        let (length, code) = tables.ac[usize::from(run << 4 | size)];
        writer.put(length, code);
        writer.put(size, bits);
        run = 0;
    }
    if run > 0 {
        let (length, code) = tables.ac[0];
        writer.put(length, code);
    }
}

fn segment(out: &mut Vec<u8>, marker: u8, body: &[u8]) {
    out.extend_from_slice(&[0xff, marker]);
    out.extend_from_slice(&((body.len() + 2) as u16).to_be_bytes());
    out.extend_from_slice(body);
}

/// A JPEG of 8-bit RGB or RGBA pixels (`channels` 3 or 4), or `None` when a
/// side is over JPEG's 65,535 pixels.
pub(super) fn encode(width: u32, height: u32, raw: &[u8], channels: usize, quality: u8) -> Option<Vec<u8>> {
    let (width, height) = (width as usize, height as usize);
    let (Ok(stored_width), Ok(stored_height)) = (u16::try_from(width), u16::try_from(height)) else { return None };
    let luma = Tables { quant: scaled(&LUMA_QUANT, quality), dc: huffman(&LUMA_DC_BITS, &DC_VALUES), ac: huffman(&LUMA_AC_BITS, &LUMA_AC_VALUES) };
    let chroma = Tables {
        quant: scaled(&CHROMA_QUANT, quality),
        dc: huffman(&CHROMA_DC_BITS, &DC_VALUES),
        ac: huffman(&CHROMA_AC_BITS, &CHROMA_AC_VALUES),
    };

    // jccolor.c, fixed point with 16 fraction bits, on the image padded to
    // whole 16×16 units by repeating its last column and row.
    let (padded_width, padded_height) = (width.div_ceil(16) * 16, height.div_ceil(16) * 16);
    let fix = |value: f64| (value * 65536.0 + 0.5) as i32;
    let half = 1 << 15;
    let mut planes = [vec![0u8; padded_width * padded_height], vec![0u8; padded_width * padded_height], vec![0u8; padded_width * padded_height]];
    for y in 0..padded_height {
        for x in 0..padded_width {
            let at = (y.min(height - 1) * width + x.min(width - 1)) * channels;
            let (r, g, b) = (i32::from(raw[at]), i32::from(raw[at + 1]), i32::from(raw[at + 2]));
            let index = y * padded_width + x;
            planes[0][index] = ((fix(0.299) * r + fix(0.587) * g + fix(0.114) * b + half) >> 16) as u8;
            planes[1][index] = ((-fix(0.16874) * r - fix(0.33126) * g + fix(0.5) * b + (128 << 16) + half - 1) >> 16) as u8;
            planes[2][index] = ((fix(0.5) * r - fix(0.41869) * g - fix(0.08131) * b + (128 << 16) + half - 1) >> 16) as u8;
        }
    }

    let mut out = Vec::with_capacity(width * height / 4 + 1024);
    out.extend_from_slice(&[0xff, 0xd8]);
    segment(&mut out, 0xe0, b"JFIF\0\x01\x01\0\0\x01\0\x01\0\0");
    for (id, quant) in [(0u8, &luma.quant), (1, &chroma.quant)] {
        let mut body = vec![id];
        body.extend(ZIGZAG.iter().map(|&index| quant[index] as u8));
        segment(&mut out, 0xdb, &body);
    }
    let mut frame = vec![8];
    frame.extend_from_slice(&stored_height.to_be_bytes());
    frame.extend_from_slice(&stored_width.to_be_bytes());
    frame.extend_from_slice(&[3, 1, 0x22, 0, 2, 0x11, 1, 3, 0x11, 1]);
    segment(&mut out, 0xc0, &frame);
    for (class, bits, values) in [
        (0x00u8, &LUMA_DC_BITS, &DC_VALUES[..]),
        (0x10, &LUMA_AC_BITS, &LUMA_AC_VALUES[..]),
        (0x01, &CHROMA_DC_BITS, &DC_VALUES[..]),
        (0x11, &CHROMA_AC_BITS, &CHROMA_AC_VALUES[..]),
    ] {
        let mut body = vec![class];
        body.extend_from_slice(bits);
        body.extend_from_slice(values);
        segment(&mut out, 0xc4, &body);
    }
    segment(&mut out, 0xda, &[3, 1, 0x00, 2, 0x11, 3, 0x11, 0, 63, 0]);

    let basis = basis();
    let mut writer = BitWriter { out, buffer: 0, count: 0 };
    let mut previous = [0i32; 3];
    let mut samples = [0f32; 64];
    for unit_y in (0..padded_height).step_by(16) {
        for unit_x in (0..padded_width).step_by(16) {
            for (block_y, block_x) in [(0, 0), (0, 8), (8, 0), (8, 8)] {
                for y in 0..8 {
                    for x in 0..8 {
                        samples[y * 8 + x] = f32::from(planes[0][(unit_y + block_y + y) * padded_width + unit_x + block_x + x]);
                    }
                }
                block(&mut writer, &samples, &basis, &luma, &mut previous[0]);
            }
            // jcsample.c `h2v2_downsample`: each 2×2 average, the rounding
            // bias alternating 1, 2 across a row.
            for component in 1..3 {
                let plane = &planes[component];
                for y in 0..8 {
                    for x in 0..8 {
                        let (top, left) = (unit_y + y * 2, unit_x + x * 2);
                        let sum = u32::from(plane[top * padded_width + left])
                            + u32::from(plane[top * padded_width + left + 1])
                            + u32::from(plane[(top + 1) * padded_width + left])
                            + u32::from(plane[(top + 1) * padded_width + left + 1]);
                        samples[y * 8 + x] = ((sum + 1 + (x as u32 & 1)) >> 2) as f32;
                    }
                }
                block(&mut writer, &samples, &basis, &chroma, &mut previous[component]);
            }
        }
    }
    writer.pad();
    let mut out = writer.out;
    out.extend_from_slice(&[0xff, 0xd9]);
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::RgbaImage;

    #[test]
    fn writes_libjpeg_default_markers_and_decodes_close() {
        let source = RgbaImage::from_fn(37, 21, |x, y| image::Rgba([(x * 6) as u8, (y * 11) as u8, ((x + y) * 4) as u8, 255]));
        let encoded = encode(37, 21, source.as_raw(), 4, 90).unwrap();
        let sof = encoded.windows(2).position(|pair| pair == [0xff, 0xc0]).unwrap();
        assert_eq!(&encoded[sof + 5..sof + 19], &[0, 21, 0, 37, 3, 1, 0x22, 0, 2, 0x11, 1, 3, 0x11, 1]);
        let dqt = encoded.windows(2).position(|pair| pair == [0xff, 0xdb]).unwrap();
        assert_eq!(&encoded[dqt + 5..dqt + 13], &[3, 2, 2, 3, 2, 2, 3, 3]);
        let decoded = image::load_from_memory_with_format(&encoded, image::ImageFormat::Jpeg).unwrap().to_rgb8();
        assert_eq!(decoded.dimensions(), (37, 21));
        let error: f64 = source
            .pixels()
            .zip(decoded.pixels())
            .flat_map(|(a, b)| (0..3).map(move |channel| (f64::from(a[channel]) - f64::from(b[channel])).abs()))
            .sum::<f64>()
            / (37.0 * 21.0 * 3.0);
        assert!(error < 6.0, "{error}");
        assert!(encode(70_000, 1, &[0; 280_000], 4, 80).is_none());
    }
}
