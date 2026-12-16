//! Lossy WebP: one VP8 key frame (RFC 6386), the format Bun.Image writes for
//! `.webp({ quality })` and for a WebP source it re-encodes. Every macroblock
//! uses a whole-block (16×16) luma mode and a chroma mode, picked by the
//! smallest squared error against the source; the loop filter is off. Token
//! probabilities are updated where the frame's own statistics pay for it.
//! Transparency rides an uncompressed `ALPH` chunk.

use image::RgbaImage;

type Probs = [[[[u8; 11]; 3]; 8]; 4];

const DC_QUANT: [i32; 128] = [
    4, 5, 6, 7, 8, 9, 10, 10, 11, 12, 13, 14, 15, 16, 17, 17, 18, 19, 20, 20, 21, 21, 22, 22, 23, 23, 24, 25, 25, 26, 27, 28,
    29, 30, 31, 32, 33, 34, 35, 36, 37, 37, 38, 39, 40, 41, 42, 43, 44, 45, 46, 46, 47, 48, 49, 50, 51, 52, 53, 54, 55, 56, 57,
    58, 59, 60, 61, 62, 63, 64, 65, 66, 67, 68, 69, 70, 71, 72, 73, 74, 75, 76, 76, 77, 78, 79, 80, 81, 82, 83, 84, 85, 86, 87,
    88, 89, 91, 93, 95, 96, 98, 100, 101, 102, 104, 106, 108, 110, 112, 114, 116, 118, 122, 124, 126, 128, 130, 132, 134, 136,
    138, 140, 143, 145, 148, 151, 154, 157,
];

const AC_QUANT: [i32; 128] = [
    4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16, 17, 18, 19, 20, 21, 22, 23, 24, 25, 26, 27, 28, 29, 30, 31, 32, 33, 34, 35,
    36, 37, 38, 39, 40, 41, 42, 43, 44, 45, 46, 47, 48, 49, 50, 51, 52, 53, 54, 55, 56, 57, 58, 60, 62, 64, 66, 68, 70, 72, 74,
    76, 78, 80, 82, 84, 86, 88, 90, 92, 94, 96, 98, 100, 102, 104, 106, 108, 110, 112, 114, 116, 119, 122, 125, 128, 131, 134,
    137, 140, 143, 146, 149, 152, 155, 158, 161, 164, 167, 170, 173, 177, 181, 185, 189, 193, 197, 201, 205, 209, 213, 217,
    221, 225, 229, 234, 239, 245, 249, 254, 259, 264, 269, 274, 279, 284,
];

const ZIGZAG: [usize; 16] = [0, 1, 4, 8, 5, 2, 3, 6, 9, 12, 13, 10, 7, 11, 14, 15];
const BANDS: [usize; 16] = [0, 1, 2, 3, 6, 4, 5, 6, 6, 6, 6, 6, 6, 6, 6, 7];
const CAT_BASE: [i32; 6] = [5, 7, 11, 19, 35, 67];
const CAT_PROBS: [&[u8]; 6] = [
    &[159],
    &[165, 145],
    &[173, 148, 140],
    &[176, 155, 140, 135],
    &[180, 157, 141, 134, 130],
    &[254, 254, 243, 230, 196, 177, 153, 140, 133, 130, 129],
];
const MAX_LEVEL: i32 = 2048;

/// Plane types of the token probability tables.
const Y_AFTER_Y2: usize = 0;
const Y2: usize = 1;
const CHROMA: usize = 2;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Mode {
    Dc,
    V,
    H,
    Tm,
}

const MODES: [Mode; 4] = [Mode::Dc, Mode::V, Mode::H, Mode::Tm];

/// RFC 6386 section 13.4: the chance each token probability is updated.
const COEFF_UPDATE_PROBS: Probs = [
    [
        [[255, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255], [255, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255], [255, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255]],
        [[176, 246, 255, 255, 255, 255, 255, 255, 255, 255, 255], [223, 241, 252, 255, 255, 255, 255, 255, 255, 255, 255], [249, 253, 253, 255, 255, 255, 255, 255, 255, 255, 255]],
        [[255, 244, 252, 255, 255, 255, 255, 255, 255, 255, 255], [234, 254, 254, 255, 255, 255, 255, 255, 255, 255, 255], [253, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255]],
        [[255, 246, 254, 255, 255, 255, 255, 255, 255, 255, 255], [239, 253, 254, 255, 255, 255, 255, 255, 255, 255, 255], [254, 255, 254, 255, 255, 255, 255, 255, 255, 255, 255]],
        [[255, 248, 254, 255, 255, 255, 255, 255, 255, 255, 255], [251, 255, 254, 255, 255, 255, 255, 255, 255, 255, 255], [255, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255]],
        [[255, 253, 254, 255, 255, 255, 255, 255, 255, 255, 255], [251, 254, 254, 255, 255, 255, 255, 255, 255, 255, 255], [254, 255, 254, 255, 255, 255, 255, 255, 255, 255, 255]],
        [[255, 254, 253, 255, 254, 255, 255, 255, 255, 255, 255], [250, 255, 254, 255, 254, 255, 255, 255, 255, 255, 255], [254, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255]],
        [[255, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255], [255, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255], [255, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255]],
    ],
    [
        [[217, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255], [225, 252, 241, 253, 255, 255, 254, 255, 255, 255, 255], [234, 250, 241, 250, 253, 255, 253, 254, 255, 255, 255]],
        [[255, 254, 255, 255, 255, 255, 255, 255, 255, 255, 255], [223, 254, 254, 255, 255, 255, 255, 255, 255, 255, 255], [238, 253, 254, 254, 255, 255, 255, 255, 255, 255, 255]],
        [[255, 248, 254, 255, 255, 255, 255, 255, 255, 255, 255], [249, 254, 255, 255, 255, 255, 255, 255, 255, 255, 255], [255, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255]],
        [[255, 253, 255, 255, 255, 255, 255, 255, 255, 255, 255], [247, 254, 255, 255, 255, 255, 255, 255, 255, 255, 255], [255, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255]],
        [[255, 253, 254, 255, 255, 255, 255, 255, 255, 255, 255], [252, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255], [255, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255]],
        [[255, 254, 254, 255, 255, 255, 255, 255, 255, 255, 255], [253, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255], [255, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255]],
        [[255, 254, 253, 255, 255, 255, 255, 255, 255, 255, 255], [250, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255], [254, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255]],
        [[255, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255], [255, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255], [255, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255]],
    ],
    [
        [[186, 251, 250, 255, 255, 255, 255, 255, 255, 255, 255], [234, 251, 244, 254, 255, 255, 255, 255, 255, 255, 255], [251, 251, 243, 253, 254, 255, 254, 255, 255, 255, 255]],
        [[255, 253, 254, 255, 255, 255, 255, 255, 255, 255, 255], [236, 253, 254, 255, 255, 255, 255, 255, 255, 255, 255], [251, 253, 253, 254, 254, 255, 255, 255, 255, 255, 255]],
        [[255, 254, 254, 255, 255, 255, 255, 255, 255, 255, 255], [254, 254, 254, 255, 255, 255, 255, 255, 255, 255, 255], [255, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255]],
        [[255, 254, 255, 255, 255, 255, 255, 255, 255, 255, 255], [254, 254, 255, 255, 255, 255, 255, 255, 255, 255, 255], [254, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255]],
        [[255, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255], [254, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255], [255, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255]],
        [[255, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255], [255, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255], [255, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255]],
        [[255, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255], [255, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255], [255, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255]],
        [[255, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255], [255, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255], [255, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255]],
    ],
    [
        [[248, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255], [250, 254, 252, 254, 255, 255, 255, 255, 255, 255, 255], [248, 254, 249, 253, 255, 255, 255, 255, 255, 255, 255]],
        [[255, 253, 253, 255, 255, 255, 255, 255, 255, 255, 255], [246, 253, 253, 255, 255, 255, 255, 255, 255, 255, 255], [252, 254, 251, 254, 254, 255, 255, 255, 255, 255, 255]],
        [[255, 254, 252, 255, 255, 255, 255, 255, 255, 255, 255], [248, 254, 253, 255, 255, 255, 255, 255, 255, 255, 255], [253, 255, 254, 254, 255, 255, 255, 255, 255, 255, 255]],
        [[255, 251, 254, 255, 255, 255, 255, 255, 255, 255, 255], [245, 251, 254, 255, 255, 255, 255, 255, 255, 255, 255], [253, 253, 254, 255, 255, 255, 255, 255, 255, 255, 255]],
        [[255, 251, 253, 255, 255, 255, 255, 255, 255, 255, 255], [252, 253, 254, 255, 255, 255, 255, 255, 255, 255, 255], [255, 254, 255, 255, 255, 255, 255, 255, 255, 255, 255]],
        [[255, 252, 255, 255, 255, 255, 255, 255, 255, 255, 255], [249, 255, 254, 255, 255, 255, 255, 255, 255, 255, 255], [255, 255, 254, 255, 255, 255, 255, 255, 255, 255, 255]],
        [[255, 255, 253, 255, 255, 255, 255, 255, 255, 255, 255], [250, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255], [255, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255]],
        [[255, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255], [254, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255], [255, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255]],
    ],
];

/// RFC 6386 section 13.5: the default token probabilities.
const COEFF_PROBS: Probs = [
    [
        [[128, 128, 128, 128, 128, 128, 128, 128, 128, 128, 128], [128, 128, 128, 128, 128, 128, 128, 128, 128, 128, 128], [128, 128, 128, 128, 128, 128, 128, 128, 128, 128, 128]],
        [[253, 136, 254, 255, 228, 219, 128, 128, 128, 128, 128], [189, 129, 242, 255, 227, 213, 255, 219, 128, 128, 128], [106, 126, 227, 252, 214, 209, 255, 255, 128, 128, 128]],
        [[1, 98, 248, 255, 236, 226, 255, 255, 128, 128, 128], [181, 133, 238, 254, 221, 234, 255, 154, 128, 128, 128], [78, 134, 202, 247, 198, 180, 255, 219, 128, 128, 128]],
        [[1, 185, 249, 255, 243, 255, 128, 128, 128, 128, 128], [184, 150, 247, 255, 236, 224, 128, 128, 128, 128, 128], [77, 110, 216, 255, 236, 230, 128, 128, 128, 128, 128]],
        [[1, 101, 251, 255, 241, 255, 128, 128, 128, 128, 128], [170, 139, 241, 252, 236, 209, 255, 255, 128, 128, 128], [37, 116, 196, 243, 228, 255, 255, 255, 128, 128, 128]],
        [[1, 204, 254, 255, 245, 255, 128, 128, 128, 128, 128], [207, 160, 250, 255, 238, 128, 128, 128, 128, 128, 128], [102, 103, 231, 255, 211, 171, 128, 128, 128, 128, 128]],
        [[1, 152, 252, 255, 240, 255, 128, 128, 128, 128, 128], [177, 135, 243, 255, 234, 225, 128, 128, 128, 128, 128], [80, 129, 211, 255, 194, 224, 128, 128, 128, 128, 128]],
        [[1, 1, 255, 128, 128, 128, 128, 128, 128, 128, 128], [246, 1, 255, 128, 128, 128, 128, 128, 128, 128, 128], [255, 128, 128, 128, 128, 128, 128, 128, 128, 128, 128]],
    ],
    [
        [[198, 35, 237, 223, 193, 187, 162, 160, 145, 155, 62], [131, 45, 198, 221, 172, 176, 220, 157, 252, 221, 1], [68, 47, 146, 208, 149, 167, 221, 162, 255, 223, 128]],
        [[1, 149, 241, 255, 221, 224, 255, 255, 128, 128, 128], [184, 141, 234, 253, 222, 220, 255, 199, 128, 128, 128], [81, 99, 181, 242, 176, 190, 249, 202, 255, 255, 128]],
        [[1, 129, 232, 253, 214, 197, 242, 196, 255, 255, 128], [99, 121, 210, 250, 201, 198, 255, 202, 128, 128, 128], [23, 91, 163, 242, 170, 187, 247, 210, 255, 255, 128]],
        [[1, 200, 246, 255, 234, 255, 128, 128, 128, 128, 128], [109, 178, 241, 255, 231, 245, 255, 255, 128, 128, 128], [44, 130, 201, 253, 205, 192, 255, 255, 128, 128, 128]],
        [[1, 132, 239, 251, 219, 209, 255, 165, 128, 128, 128], [94, 136, 225, 251, 218, 190, 255, 255, 128, 128, 128], [22, 100, 174, 245, 186, 161, 255, 199, 128, 128, 128]],
        [[1, 182, 249, 255, 232, 235, 128, 128, 128, 128, 128], [124, 143, 241, 255, 227, 234, 128, 128, 128, 128, 128], [35, 77, 181, 251, 193, 211, 255, 205, 128, 128, 128]],
        [[1, 157, 247, 255, 236, 231, 255, 255, 128, 128, 128], [121, 141, 235, 255, 225, 227, 255, 255, 128, 128, 128], [45, 99, 188, 251, 195, 217, 255, 224, 128, 128, 128]],
        [[1, 1, 251, 255, 213, 255, 128, 128, 128, 128, 128], [203, 1, 248, 255, 255, 128, 128, 128, 128, 128, 128], [137, 1, 177, 255, 224, 255, 128, 128, 128, 128, 128]],
    ],
    [
        [[253, 9, 248, 251, 207, 208, 255, 192, 128, 128, 128], [175, 13, 224, 243, 193, 185, 249, 198, 255, 255, 128], [73, 17, 171, 221, 161, 179, 236, 167, 255, 234, 128]],
        [[1, 95, 247, 253, 212, 183, 255, 255, 128, 128, 128], [239, 90, 244, 250, 211, 209, 255, 255, 128, 128, 128], [155, 77, 195, 248, 188, 195, 255, 255, 128, 128, 128]],
        [[1, 24, 239, 251, 218, 219, 255, 205, 128, 128, 128], [201, 51, 219, 255, 196, 186, 128, 128, 128, 128, 128], [69, 46, 190, 239, 201, 218, 255, 228, 128, 128, 128]],
        [[1, 191, 251, 255, 255, 128, 128, 128, 128, 128, 128], [223, 165, 249, 255, 213, 255, 128, 128, 128, 128, 128], [141, 124, 248, 255, 255, 128, 128, 128, 128, 128, 128]],
        [[1, 16, 248, 255, 255, 128, 128, 128, 128, 128, 128], [190, 36, 230, 255, 236, 255, 128, 128, 128, 128, 128], [149, 1, 255, 128, 128, 128, 128, 128, 128, 128, 128]],
        [[1, 226, 255, 128, 128, 128, 128, 128, 128, 128, 128], [247, 192, 255, 128, 128, 128, 128, 128, 128, 128, 128], [240, 128, 255, 128, 128, 128, 128, 128, 128, 128, 128]],
        [[1, 134, 252, 255, 255, 128, 128, 128, 128, 128, 128], [213, 62, 250, 255, 255, 128, 128, 128, 128, 128, 128], [55, 93, 255, 128, 128, 128, 128, 128, 128, 128, 128]],
        [[128, 128, 128, 128, 128, 128, 128, 128, 128, 128, 128], [128, 128, 128, 128, 128, 128, 128, 128, 128, 128, 128], [128, 128, 128, 128, 128, 128, 128, 128, 128, 128, 128]],
    ],
    [
        [[202, 24, 213, 235, 186, 191, 220, 160, 240, 175, 255], [126, 38, 182, 232, 169, 184, 228, 174, 255, 187, 128], [61, 46, 138, 219, 151, 178, 240, 170, 255, 216, 128]],
        [[1, 112, 230, 250, 199, 191, 247, 159, 255, 255, 128], [166, 109, 228, 252, 211, 215, 255, 174, 128, 128, 128], [39, 77, 162, 232, 172, 180, 245, 178, 255, 255, 128]],
        [[1, 52, 220, 246, 198, 199, 249, 220, 255, 255, 128], [124, 74, 191, 243, 183, 193, 250, 221, 255, 255, 128], [24, 71, 130, 219, 154, 170, 243, 182, 255, 255, 128]],
        [[1, 182, 225, 249, 219, 240, 255, 224, 128, 128, 128], [149, 150, 226, 252, 216, 205, 255, 171, 128, 128, 128], [28, 108, 170, 242, 183, 194, 254, 223, 255, 255, 128]],
        [[1, 81, 230, 252, 204, 203, 255, 192, 128, 128, 128], [123, 102, 209, 247, 188, 196, 255, 233, 128, 128, 128], [20, 95, 153, 243, 164, 173, 255, 203, 128, 128, 128]],
        [[1, 222, 248, 255, 216, 213, 128, 128, 128, 128, 128], [168, 175, 246, 252, 235, 205, 255, 255, 128, 128, 128], [47, 116, 215, 255, 211, 212, 255, 255, 128, 128, 128]],
        [[1, 121, 236, 253, 212, 214, 255, 255, 128, 128, 128], [141, 84, 213, 252, 201, 202, 255, 219, 128, 128, 128], [42, 80, 160, 240, 162, 185, 255, 205, 128, 128, 128]],
        [[1, 1, 255, 128, 128, 128, 128, 128, 128, 128, 128], [244, 1, 255, 128, 128, 128, 128, 128, 128, 128, 128], [238, 1, 255, 128, 128, 128, 128, 128, 128, 128, 128]],
    ],
];

/// libwebp's `QualityToCompression`: the quantizer index for a 0–100 quality.
fn quality_index(quality: u8) -> usize {
    let c = f64::from(quality.min(100)) / 100.0;
    let linear = if c < 0.75 { c * (2.0 / 3.0) } else { 2.0 * c - 1.0 };
    (127.0 * (1.0 - linear.cbrt())).clamp(0.0, 127.0) as usize
}

struct Quant {
    y_dc: i32,
    y_ac: i32,
    y2_dc: i32,
    y2_ac: i32,
    uv_dc: i32,
    uv_ac: i32,
}

impl Quant {
    /// The decoder's dequantization factors for one index and no deltas.
    fn new(index: usize) -> Self {
        Quant {
            y_dc: DC_QUANT[index],
            y_ac: AC_QUANT[index],
            y2_dc: DC_QUANT[index] * 2,
            y2_ac: (AC_QUANT[index] * 155 / 100).max(8),
            uv_dc: DC_QUANT[index].min(132),
            uv_ac: AC_QUANT[index],
        }
    }
}

/// libwebp's rounding biases, out of 256: DC then AC.
const Y_BIAS: (i32, i32) = (96, 110);
const Y2_BIAS: (i32, i32) = (96, 108);
const UV_BIAS: (i32, i32) = (110, 115);

fn quantize(coeffs: &[i32; 16], dc: i32, ac: i32, bias: (i32, i32), first: usize, levels: &mut [i16; 16]) {
    for (index, &coeff) in coeffs.iter().enumerate() {
        if index < first {
            levels[index] = 0;
            continue;
        }
        let (step, round) = if index == 0 { (dc, bias.0) } else { (ac, bias.1) };
        let level = ((coeff.abs() * 256 + round * step) / (step * 256)).min(MAX_LEVEL);
        levels[index] = (if coeff < 0 { -level } else { level }) as i16;
    }
}

/// `vp8_short_fdct4x4_c`, on a 4×4 block of differences in raster order.
fn fdct(input: &[i32; 16]) -> [i32; 16] {
    let mut temp = [0i32; 16];
    for row in 0..4 {
        let ip = &input[row * 4..row * 4 + 4];
        let a1 = (ip[0] + ip[3]) * 8;
        let b1 = (ip[1] + ip[2]) * 8;
        let c1 = (ip[1] - ip[2]) * 8;
        let d1 = (ip[0] - ip[3]) * 8;
        temp[row * 4] = a1 + b1;
        temp[row * 4 + 2] = a1 - b1;
        temp[row * 4 + 1] = (c1 * 2217 + d1 * 5352 + 14500) >> 12;
        temp[row * 4 + 3] = (d1 * 2217 - c1 * 5352 + 7500) >> 12;
    }
    let mut out = [0i32; 16];
    for column in 0..4 {
        let a1 = temp[column] + temp[12 + column];
        let b1 = temp[4 + column] + temp[8 + column];
        let c1 = temp[4 + column] - temp[8 + column];
        let d1 = temp[column] - temp[12 + column];
        out[column] = (a1 + b1 + 7) >> 4;
        out[8 + column] = (a1 - b1 + 7) >> 4;
        out[4 + column] = ((c1 * 2217 + d1 * 5352 + 12000) >> 16) + i32::from(d1 != 0);
        out[12 + column] = (d1 * 2217 - c1 * 5352 + 51000) >> 16;
    }
    out
}

/// `vp8_short_walsh4x4_c`, on the sixteen luma DC coefficients.
fn fwht(input: &[i32; 16]) -> [i32; 16] {
    let mut temp = [0i32; 16];
    for row in 0..4 {
        let ip = &input[row * 4..row * 4 + 4];
        let a1 = (ip[0] + ip[2]) * 4;
        let d1 = (ip[1] + ip[3]) * 4;
        let c1 = (ip[1] - ip[3]) * 4;
        let b1 = (ip[0] - ip[2]) * 4;
        temp[row * 4] = a1 + d1 + i32::from(a1 != 0);
        temp[row * 4 + 1] = b1 + c1;
        temp[row * 4 + 2] = b1 - c1;
        temp[row * 4 + 3] = a1 - d1;
    }
    let mut out = [0i32; 16];
    for column in 0..4 {
        let a1 = temp[column] + temp[8 + column];
        let d1 = temp[4 + column] + temp[12 + column];
        let c1 = temp[4 + column] - temp[12 + column];
        let b1 = temp[column] - temp[8 + column];
        let round = |value: i32| (value + i32::from(value < 0) + 3) >> 3;
        out[column] = round(a1 + d1);
        out[4 + column] = round(b1 + c1);
        out[8 + column] = round(b1 - c1);
        out[12 + column] = round(a1 - d1);
    }
    out
}

/// The decoder's inverse DCT (RFC 6386 section 14.3).
fn idct(block: &mut [i32; 16]) {
    const C1: i64 = 20091;
    const C2: i64 = 35468;
    let value = |block: &[i32; 16], index: usize| i64::from(block[index]);
    for i in 0..4 {
        let a1 = value(block, i) + value(block, 8 + i);
        let b1 = value(block, i) - value(block, 8 + i);
        let c1 = ((value(block, 4 + i) * C2) >> 16) - (value(block, 12 + i) + ((value(block, 12 + i) * C1) >> 16));
        let d1 = (value(block, 4 + i) + ((value(block, 4 + i) * C1) >> 16)) + ((value(block, 12 + i) * C2) >> 16);
        block[i] = (a1 + d1) as i32;
        block[4 + i] = (b1 + c1) as i32;
        block[12 + i] = (a1 - d1) as i32;
        block[8 + i] = (b1 - c1) as i32;
    }
    for i in 0..4 {
        let a1 = value(block, 4 * i) + value(block, 4 * i + 2);
        let b1 = value(block, 4 * i) - value(block, 4 * i + 2);
        let c1 = ((value(block, 4 * i + 1) * C2) >> 16) - (value(block, 4 * i + 3) + ((value(block, 4 * i + 3) * C1) >> 16));
        let d1 = (value(block, 4 * i + 1) + ((value(block, 4 * i + 1) * C1) >> 16)) + ((value(block, 4 * i + 3) * C2) >> 16);
        block[4 * i] = ((a1 + d1 + 4) >> 3) as i32;
        block[4 * i + 3] = ((a1 - d1 + 4) >> 3) as i32;
        block[4 * i + 1] = ((b1 + c1 + 4) >> 3) as i32;
        block[4 * i + 2] = ((b1 - c1 + 4) >> 3) as i32;
    }
}

/// The decoder's inverse Walsh-Hadamard transform (RFC 6386 section 14.3).
fn iwht(block: &mut [i32; 16]) {
    for i in 0..4 {
        let a1 = block[i] + block[12 + i];
        let b1 = block[4 + i] + block[8 + i];
        let c1 = block[4 + i] - block[8 + i];
        let d1 = block[i] - block[12 + i];
        block[i] = a1 + b1;
        block[4 + i] = c1 + d1;
        block[8 + i] = a1 - b1;
        block[12 + i] = d1 - c1;
    }
    for row in block.chunks_exact_mut(4) {
        let a1 = row[0] + row[3];
        let b1 = row[1] + row[2];
        let c1 = row[1] - row[2];
        let d1 = row[0] - row[3];
        row[0] = (a1 + b1 + 3) >> 3;
        row[1] = (c1 + d1 + 3) >> 3;
        row[2] = (a1 - b1 + 3) >> 3;
        row[3] = (d1 - c1 + 3) >> 3;
    }
}

/// A plane padded to whole macroblocks.
struct Plane {
    width: usize,
    pixels: Vec<u8>,
}

impl Plane {
    fn at(&self, x: usize, y: usize) -> u8 {
        self.pixels[y * self.width + x]
    }
}

/// libwebp's `VP8RGBToY` / `VP8RGBToU` / `VP8RGBToV`; chroma averages each
/// 2×2 block, and the padding repeats the last column and row.
fn yuv(image: &RgbaImage, mb_width: usize, mb_height: usize) -> [Plane; 3] {
    let (width, height) = (image.width() as usize, image.height() as usize);
    let raw = image.as_raw();
    let pixel = |x: usize, y: usize| {
        let at = (y.min(height - 1) * width + x.min(width - 1)) * 4;
        (i32::from(raw[at]), i32::from(raw[at + 1]), i32::from(raw[at + 2]))
    };
    let (luma_width, luma_height) = (mb_width * 16, mb_height * 16);
    let mut y_plane = Vec::with_capacity(luma_width * luma_height);
    for y in 0..luma_height {
        for x in 0..luma_width {
            let (r, g, b) = pixel(x, y);
            y_plane.push(((16839 * r + 33059 * g + 6420 * b + (16 << 16) + (1 << 15)) >> 16) as u8);
        }
    }
    let clip = |value: i32| -> u8 { ((value + (1 << 17) + (128 << 18)) >> 18).clamp(0, 255) as u8 };
    let (chroma_width, chroma_height) = (mb_width * 8, mb_height * 8);
    let mut u_plane = Vec::with_capacity(chroma_width * chroma_height);
    let mut v_plane = Vec::with_capacity(chroma_width * chroma_height);
    for y in 0..chroma_height {
        for x in 0..chroma_width {
            let (mut r, mut g, mut b) = (0, 0, 0);
            for (dx, dy) in [(0, 0), (1, 0), (0, 1), (1, 1)] {
                let (pr, pg, pb) = pixel(x * 2 + dx, y * 2 + dy);
                r += pr;
                g += pg;
                b += pb;
            }
            u_plane.push(clip(-9719 * r - 19081 * g + 28800 * b));
            v_plane.push(clip(28800 * r - 24116 * g - 4684 * b));
        }
    }
    [
        Plane { width: luma_width, pixels: y_plane },
        Plane { width: chroma_width, pixels: u_plane },
        Plane { width: chroma_width, pixels: v_plane },
    ]
}

/// The decoder's prediction border for a block of `size` at macroblock
/// (`mbx`, `mby`): the row above, the column to the left and the corner, with
/// 127 above the frame and 129 left of it.
struct Border {
    above: [u8; 16],
    left: [u8; 16],
    corner: u8,
}

fn border(recon: &Plane, size: usize, mbx: usize, mby: usize) -> Border {
    let (x0, y0) = (mbx * size, mby * size);
    let mut edge = Border { above: [127; 16], left: [129; 16], corner: 127 };
    if mby > 0 {
        for i in 0..size {
            edge.above[i] = recon.at(x0 + i, y0 - 1);
        }
        edge.corner = if mbx > 0 { recon.at(x0 - 1, y0 - 1) } else { 129 };
    }
    if mbx > 0 {
        for i in 0..size {
            edge.left[i] = recon.at(x0 - 1, y0 + i);
        }
    }
    edge
}

/// The decoder's whole-block predictions (`predict_dcpred`, `_vpred`,
/// `_hpred`, `_tmpred`) into a `size`×`size` block.
fn predict(mode: Mode, edge: &Border, size: usize, mbx: usize, mby: usize, out: &mut [u8; 256]) {
    match mode {
        Mode::Dc => {
            let mut sum = 0u32;
            let mut shift = if size == 8 { 2 } else { 3 };
            if mbx > 0 {
                sum += edge.left[..size].iter().map(|&value| u32::from(value)).sum::<u32>();
                shift += 1;
            }
            if mby > 0 {
                sum += edge.above[..size].iter().map(|&value| u32::from(value)).sum::<u32>();
                shift += 1;
            }
            let value = if mbx == 0 && mby == 0 { 128 } else { ((sum + (1 << (shift - 1))) >> shift) as u8 };
            out[..size * size].fill(value);
        }
        Mode::V => {
            for row in out[..size * size].chunks_exact_mut(size) {
                row.copy_from_slice(&edge.above[..size]);
            }
        }
        Mode::H => {
            for (row, &left) in out[..size * size].chunks_exact_mut(size).zip(&edge.left) {
                row.fill(left);
            }
        }
        Mode::Tm => {
            for (row, &left) in out[..size * size].chunks_exact_mut(size).zip(&edge.left) {
                let base = i32::from(left) - i32::from(edge.corner);
                for (pixel, &above) in row.iter_mut().zip(&edge.above) {
                    *pixel = (base + i32::from(above)).clamp(0, 255) as u8;
                }
            }
        }
    }
}

fn squared_error(source: &Plane, x0: usize, y0: usize, size: usize, prediction: &[u8; 256]) -> u64 {
    let mut sum = 0u64;
    for y in 0..size {
        for x in 0..size {
            let diff = i64::from(source.at(x0 + x, y0 + y)) - i64::from(prediction[y * size + x]);
            sum += (diff * diff) as u64;
        }
    }
    sum
}

fn best_mode<const N: usize>(sources: [&Plane; N], recons: [&Plane; N], size: usize, mbx: usize, mby: usize) -> Mode {
    let edges = recons.map(|recon| border(recon, size, mbx, mby));
    let mut prediction = [0u8; 256];
    let mut best = (u64::MAX, Mode::Dc);
    for mode in MODES {
        let mut error = 0;
        for (source, edge) in sources.iter().zip(&edges) {
            predict(mode, edge, size, mbx, mby, &mut prediction);
            error += squared_error(source, mbx * size, mby * size, size, &prediction);
        }
        if error < best.0 {
            best = (error, mode);
        }
    }
    best.1
}

/// One macroblock's choices: modes, and quantized levels in raster order for
/// Y2, the sixteen luma blocks, then four U and four V blocks.
struct Macroblock {
    luma: Mode,
    chroma: Mode,
    levels: [[i16; 16]; 25],
}

impl Macroblock {
    fn skip(&self) -> bool {
        self.levels.iter().all(|block| block.iter().all(|&level| level == 0))
    }
}

/// Predicts, transforms and quantizes one plane's blocks of a macroblock and
/// writes the decoder's reconstruction back, so later blocks predict from
/// what the decoder will see.
fn code_luma(source: &Plane, recon: &mut Plane, quant: &Quant, mbx: usize, mby: usize, mode: Mode, levels: &mut [[i16; 16]; 25]) {
    let edge = border(recon, 16, mbx, mby);
    let mut prediction = [0u8; 256];
    predict(mode, &edge, 16, mbx, mby, &mut prediction);
    let (x0, y0) = (mbx * 16, mby * 16);
    let mut coeffs = [[0i32; 16]; 16];
    let mut dcs = [0i32; 16];
    for block in 0..16 {
        let (bx, by) = ((block % 4) * 4, (block / 4) * 4);
        let mut diff = [0i32; 16];
        for i in 0..16 {
            let (x, y) = (bx + i % 4, by + i / 4);
            diff[i] = i32::from(source.at(x0 + x, y0 + y)) - i32::from(prediction[y * 16 + x]);
        }
        coeffs[block] = fdct(&diff);
        dcs[block] = coeffs[block][0];
    }
    let y2 = fwht(&dcs);
    quantize(&y2, quant.y2_dc, quant.y2_ac, Y2_BIAS, 0, &mut levels[0]);
    let mut dc = [0i32; 16];
    for (index, slot) in dc.iter_mut().enumerate() {
        *slot = i32::from(levels[0][index]) * if index == 0 { quant.y2_dc } else { quant.y2_ac };
    }
    iwht(&mut dc);
    for block in 0..16 {
        quantize(&coeffs[block], quant.y_dc, quant.y_ac, Y_BIAS, 1, &mut levels[1 + block]);
        let mut residual = [0i32; 16];
        residual[0] = dc[block];
        for index in 1..16 {
            residual[index] = i32::from(levels[1 + block][index]) * quant.y_ac;
        }
        if residual.iter().any(|&value| value != 0) {
            idct(&mut residual);
        }
        let (bx, by) = ((block % 4) * 4, (block / 4) * 4);
        for i in 0..16 {
            let (x, y) = (bx + i % 4, by + i / 4);
            let value = (i32::from(prediction[y * 16 + x]) + residual[i]).clamp(0, 255) as u8;
            recon.pixels[(y0 + y) * recon.width + x0 + x] = value;
        }
    }
}

fn code_chroma(source: &Plane, recon: &mut Plane, quant: &Quant, mbx: usize, mby: usize, mode: Mode, levels: &mut [[i16; 16]]) {
    let edge = border(recon, 8, mbx, mby);
    let mut prediction = [0u8; 256];
    predict(mode, &edge, 8, mbx, mby, &mut prediction);
    let (x0, y0) = (mbx * 8, mby * 8);
    for block in 0..4 {
        let (bx, by) = ((block % 2) * 4, (block / 2) * 4);
        let mut diff = [0i32; 16];
        for i in 0..16 {
            let (x, y) = (bx + i % 4, by + i / 4);
            diff[i] = i32::from(source.at(x0 + x, y0 + y)) - i32::from(prediction[y * 8 + x]);
        }
        quantize(&fdct(&diff), quant.uv_dc, quant.uv_ac, UV_BIAS, 0, &mut levels[block]);
        let mut residual = [0i32; 16];
        for index in 0..16 {
            residual[index] = i32::from(levels[block][index]) * if index == 0 { quant.uv_dc } else { quant.uv_ac };
        }
        if residual.iter().any(|&value| value != 0) {
            idct(&mut residual);
        }
        for i in 0..16 {
            let (x, y) = (bx + i % 4, by + i / 4);
            let value = (i32::from(prediction[y * 8 + x]) + residual[i]).clamp(0, 255) as u8;
            recon.pixels[(y0 + y) * recon.width + x0 + x] = value;
        }
    }
}

/// The boolean entropy encoder of RFC 6386 section 7.3.
struct BoolEncoder {
    out: Vec<u8>,
    range: u32,
    bottom: u32,
    bit_count: i32,
}

impl BoolEncoder {
    fn new() -> Self {
        BoolEncoder { out: Vec::new(), range: 255, bottom: 0, bit_count: 24 }
    }

    fn carry(&mut self) {
        for byte in self.out.iter_mut().rev() {
            if *byte == u8::MAX {
                *byte = 0;
            } else {
                *byte += 1;
                return;
            }
        }
    }

    fn put(&mut self, probability: u8, bit: bool) {
        let split = 1 + (((self.range - 1) * u32::from(probability)) >> 8);
        if bit {
            self.bottom = self.bottom.wrapping_add(split);
            self.range -= split;
        } else {
            self.range = split;
        }
        while self.range < 128 {
            self.range <<= 1;
            if self.bottom & (1 << 31) != 0 {
                self.carry();
            }
            self.bottom <<= 1;
            self.bit_count -= 1;
            if self.bit_count == 0 {
                self.out.push((self.bottom >> 24) as u8);
                self.bottom &= (1 << 24) - 1;
                self.bit_count = 8;
            }
        }
    }

    fn literal(&mut self, value: u32, bits: u32) {
        for bit in (0..bits).rev() {
            self.put(128, value >> bit & 1 == 1);
        }
    }

    fn finish(mut self) -> Vec<u8> {
        let mut count = self.bit_count;
        let mut value = self.bottom;
        if value & (1 << (32 - count)) != 0 {
            self.carry();
        }
        value <<= count & 7;
        count >>= 3;
        while count > 0 {
            value <<= 8;
            count -= 1;
        }
        for _ in 0..4 {
            self.out.push((value >> 24) as u8);
            value <<= 8;
        }
        self.out
    }
}

/// Calls `visit(node, bit)` along the token tree for an end of block.
fn eob_path(mut visit: impl FnMut(usize, bool)) {
    visit(0, false);
}

/// Calls `visit(node, bit)` along the token tree for a coefficient of
/// magnitude `value` and returns its extra-bits category, if any.
fn value_path(value: i32, after_zero: bool, mut visit: impl FnMut(usize, bool)) -> Option<usize> {
    if !after_zero {
        visit(0, true);
    }
    if value == 0 {
        visit(1, false);
        return None;
    }
    visit(1, true);
    if value == 1 {
        visit(2, false);
        return None;
    }
    visit(2, true);
    if value <= 4 {
        visit(3, false);
        if value == 2 {
            visit(4, false);
        } else {
            visit(4, true);
            visit(5, value == 4);
        }
        return None;
    }
    visit(3, true);
    if value <= 10 {
        visit(6, false);
        visit(7, value > 6);
        return Some(if value > 6 { 1 } else { 0 });
    }
    visit(6, true);
    if value <= 34 {
        visit(8, false);
        visit(9, value > 18);
        return Some(if value > 18 { 3 } else { 2 });
    }
    visit(8, true);
    visit(10, value > 66);
    Some(if value > 66 { 5 } else { 4 })
}

/// Walks one block's tokens: `visit(band, context, node, bit)` for every tree
/// decision, `extra(category, value)` for a category's extra bits and
/// `sign(negative)`. Returns whether the block has a coefficient.
fn walk_block(
    levels: &[i16; 16],
    first: usize,
    context: usize,
    mut visit: impl FnMut(usize, usize, usize, bool),
    mut extra: impl FnMut(usize, i32),
    mut sign: impl FnMut(bool),
) -> bool {
    let last = (first..16).rev().find(|&index| levels[ZIGZAG[index]] != 0);
    let Some(last) = last else {
        eob_path(|node, bit| visit(BANDS[first], context, node, bit));
        return false;
    };
    let mut context = context;
    let mut after_zero = false;
    for index in first..=last {
        let level = i32::from(levels[ZIGZAG[index]]);
        let value = level.abs();
        let band = BANDS[index];
        let category = value_path(value, after_zero, |node, bit| visit(band, context, node, bit));
        if let Some(category) = category {
            extra(category, value - CAT_BASE[category]);
        }
        if value != 0 {
            sign(level < 0);
        }
        after_zero = value == 0;
        context = match value {
            0 => 0,
            1 => 1,
            _ => 2,
        };
    }
    if last < 15 {
        eob_path(|node, bit| visit(BANDS[last + 1], context, node, bit));
    }
    true
}

/// Per-macroblock "has coefficients" flags of the row above and the
/// macroblock to the left: Y2, four luma columns or rows, two U, two V.
#[derive(Clone, Copy, Default)]
struct Contexts([bool; 9]);

/// Visits every block of a macroblock in bitstream order with its plane type
/// and context, updating the neighbour flags as the decoder does.
fn each_block(mb: &Macroblock, above: &mut Contexts, left: &mut Contexts, mut block: impl FnMut(usize, &[i16; 16], usize, usize) -> bool) {
    let context = |a: bool, b: bool| usize::from(a) + usize::from(b);
    let has = block(Y2, &mb.levels[0], 0, context(above.0[0], left.0[0]));
    above.0[0] = has;
    left.0[0] = has;
    for y in 0..4 {
        for x in 0..4 {
            let has = block(Y_AFTER_Y2, &mb.levels[1 + y * 4 + x], 1, context(above.0[1 + x], left.0[1 + y]));
            above.0[1 + x] = has;
            left.0[1 + y] = has;
        }
    }
    for (offset, slot) in [(17usize, 5usize), (21, 7)] {
        for y in 0..2 {
            for x in 0..2 {
                let has = block(CHROMA, &mb.levels[offset + y * 2 + x], 0, context(above.0[slot + x], left.0[slot + y]));
                above.0[slot + x] = has;
                left.0[slot + y] = has;
            }
        }
    }
}

fn bits(count: u64, probability: u32) -> f64 {
    count as f64 * -(f64::from(probability) / 256.0).log2()
}

/// Branch counts of the frame's tokens, and the probabilities worth sending.
fn token_probabilities(mbs: &[Macroblock], mb_width: usize) -> Probs {
    let mut counts = [[[[[0u64; 2]; 11]; 3]; 8]; 4];
    let mut above = vec![Contexts::default(); mb_width];
    for row in mbs.chunks(mb_width) {
        let mut left = Contexts::default();
        for (mb, above) in row.iter().zip(above.iter_mut()) {
            if mb.skip() {
                *above = Contexts::default();
                left = Contexts::default();
                continue;
            }
            each_block(mb, above, &mut left, |plane, levels, first, context| {
                walk_block(levels, first, context, |band, context, node, bit| counts[plane][band][context][node][usize::from(bit)] += 1, |_, _| {}, |_| {})
            });
        }
    }
    let mut probs = COEFF_PROBS;
    for plane in 0..4 {
        for band in 0..8 {
            for context in 0..3 {
                for node in 0..11 {
                    let [zeros, ones] = counts[plane][band][context][node];
                    let total = zeros + ones;
                    if total == 0 {
                        continue;
                    }
                    let old = u32::from(COEFF_PROBS[plane][band][context][node]);
                    let new = ((zeros * 256 + total / 2) / total).clamp(1, 255) as u32;
                    let update = u32::from(COEFF_UPDATE_PROBS[plane][band][context][node]);
                    let old_cost = bits(zeros, old) + bits(ones, 256 - old) + bits(1, update);
                    let new_cost = bits(zeros, new) + bits(ones, 256 - new) + bits(1, 256 - update) + 8.0;
                    if new_cost < old_cost {
                        probs[plane][band][context][node] = new as u8;
                    }
                }
            }
        }
    }
    probs
}

fn write_mode_luma(encoder: &mut BoolEncoder, mode: Mode) {
    encoder.put(145, true);
    match mode {
        Mode::Dc => {
            encoder.put(156, false);
            encoder.put(163, false);
        }
        Mode::V => {
            encoder.put(156, false);
            encoder.put(163, true);
        }
        Mode::H => {
            encoder.put(156, true);
            encoder.put(128, false);
        }
        Mode::Tm => {
            encoder.put(156, true);
            encoder.put(128, true);
        }
    }
}

fn write_mode_chroma(encoder: &mut BoolEncoder, mode: Mode) {
    match mode {
        Mode::Dc => encoder.put(142, false),
        Mode::V => {
            encoder.put(142, true);
            encoder.put(114, false);
        }
        Mode::H => {
            encoder.put(142, true);
            encoder.put(114, true);
            encoder.put(183, false);
        }
        Mode::Tm => {
            encoder.put(142, true);
            encoder.put(114, true);
            encoder.put(183, true);
        }
    }
}

fn frame(image: &RgbaImage, quality: u8) -> Vec<u8> {
    let (width, height) = (image.width() as usize, image.height() as usize);
    let (mb_width, mb_height) = (width.div_ceil(16), height.div_ceil(16));
    let index = quality_index(quality);
    let quant = Quant::new(index);
    let sources = yuv(image, mb_width, mb_height);
    let mut recons = [
        Plane { width: sources[0].width, pixels: vec![0; sources[0].pixels.len()] },
        Plane { width: sources[1].width, pixels: vec![0; sources[1].pixels.len()] },
        Plane { width: sources[2].width, pixels: vec![0; sources[2].pixels.len()] },
    ];
    let mut mbs = Vec::with_capacity(mb_width * mb_height);
    for mby in 0..mb_height {
        for mbx in 0..mb_width {
            let luma = best_mode([&sources[0]], [&recons[0]], 16, mbx, mby);
            let chroma = best_mode([&sources[1], &sources[2]], [&recons[1], &recons[2]], 8, mbx, mby);
            let mut mb = Macroblock { luma, chroma, levels: [[0; 16]; 25] };
            let [y_recon, u_recon, v_recon] = &mut recons;
            code_luma(&sources[0], y_recon, &quant, mbx, mby, luma, &mut mb.levels);
            code_chroma(&sources[1], u_recon, &quant, mbx, mby, chroma, &mut mb.levels[17..21]);
            code_chroma(&sources[2], v_recon, &quant, mbx, mby, chroma, &mut mb.levels[21..25]);
            mbs.push(mb);
        }
    }

    let probs = token_probabilities(&mbs, mb_width);
    let coded = mbs.iter().filter(|mb| !mb.skip()).count();
    let skip_false = ((coded * 256 + mbs.len() / 2) / mbs.len()).clamp(1, 255) as u8;

    let mut header = BoolEncoder::new();
    header.literal(0, 1); // color space
    header.literal(0, 1); // clamping required
    header.put(128, false); // segmentation
    header.literal(0, 1); // normal loop filter
    header.literal(0, 6); // loop filter level: off
    header.literal(0, 3); // sharpness
    header.put(128, false); // loop filter deltas
    header.literal(0, 2); // one token partition
    header.literal(index as u32, 7);
    for _ in 0..5 {
        header.put(128, false); // no quantizer deltas
    }
    header.literal(0, 1); // refresh entropy probabilities
    for plane in 0..4 {
        for band in 0..8 {
            for context in 0..3 {
                for node in 0..11 {
                    let probability = probs[plane][band][context][node];
                    let updated = probability != COEFF_PROBS[plane][band][context][node];
                    header.put(COEFF_UPDATE_PROBS[plane][band][context][node], updated);
                    if updated {
                        header.literal(u32::from(probability), 8);
                    }
                }
            }
        }
    }
    header.literal(1, 1); // macroblocks may skip their coefficients
    header.literal(u32::from(skip_false), 8);

    let mut tokens = BoolEncoder::new();
    let mut above = vec![Contexts::default(); mb_width];
    for row in mbs.chunks(mb_width) {
        let mut left = Contexts::default();
        for (mb, above) in row.iter().zip(above.iter_mut()) {
            let skip = mb.skip();
            header.put(skip_false, skip);
            write_mode_luma(&mut header, mb.luma);
            write_mode_chroma(&mut header, mb.chroma);
            if skip {
                *above = Contexts::default();
                left = Contexts::default();
                continue;
            }
            each_block(mb, above, &mut left, |plane, levels, first, context| {
                let tokens = std::cell::RefCell::new(&mut tokens);
                walk_block(
                    levels,
                    first,
                    context,
                    |band, context, node, bit| tokens.borrow_mut().put(probs[plane][band][context][node], bit),
                    |category, value| {
                        let table = CAT_PROBS[category];
                        for (position, &probability) in table.iter().enumerate() {
                            tokens.borrow_mut().put(probability, value >> (table.len() - 1 - position) & 1 == 1);
                        }
                    },
                    |negative| tokens.borrow_mut().put(128, negative),
                )
            });
        }
    }
    let first = header.finish();
    let second = tokens.finish();

    let mut out = Vec::with_capacity(10 + first.len() + second.len());
    let tag = (first.len() as u32) << 5 | 1 << 4;
    out.extend_from_slice(&tag.to_le_bytes()[..3]);
    out.extend_from_slice(&[0x9d, 0x01, 0x2a]);
    out.extend_from_slice(&(width as u16).to_le_bytes());
    out.extend_from_slice(&(height as u16).to_le_bytes());
    out.extend_from_slice(&first);
    out.extend_from_slice(&second);
    out
}

fn chunk(out: &mut Vec<u8>, kind: &[u8; 4], body: &[u8]) {
    out.extend_from_slice(kind);
    out.extend_from_slice(&(body.len() as u32).to_le_bytes());
    out.extend_from_slice(body);
    if body.len() % 2 == 1 {
        out.push(0);
    }
}

/// A WebP file of `image` at `quality` (0–100).
pub(super) fn encode(image: &RgbaImage, quality: u8) -> Vec<u8> {
    let vp8 = frame(image, quality);
    let alpha = image.pixels().any(|pixel| pixel[3] < u8::MAX);
    let mut body = Vec::with_capacity(vp8.len() + 64);
    body.extend_from_slice(b"WEBP");
    if alpha {
        let mut extended = [0u8; 10];
        extended[0] = 0x10;
        extended[4..7].copy_from_slice(&(image.width() - 1).to_le_bytes()[..3]);
        extended[7..10].copy_from_slice(&(image.height() - 1).to_le_bytes()[..3]);
        chunk(&mut body, b"VP8X", &extended);
        let mut plane = Vec::with_capacity(1 + image.width() as usize * image.height() as usize);
        plane.push(0);
        plane.extend(image.pixels().map(|pixel| pixel[3]));
        chunk(&mut body, b"ALPH", &plane);
    }
    chunk(&mut body, b"VP8 ", &vp8);
    let mut out = Vec::with_capacity(body.len() + 8);
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&(body.len() as u32).to_le_bytes());
    out.extend_from_slice(&body);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn photo(width: u32, height: u32) -> RgbaImage {
        RgbaImage::from_fn(width, height, |x, y| {
            let wave = ((f64::from(x) / 9.0).sin() * 60.0 + (f64::from(y) / 13.0).cos() * 50.0) as i32;
            image::Rgba([
                (120 + wave).clamp(0, 255) as u8,
                (90 + (x as i32 * 3 + y as i32) % 80) as u8,
                (200 - wave / 2).clamp(0, 255) as u8,
                255,
            ])
        })
    }

    fn psnr(left: &RgbaImage, right: &image::RgbImage) -> f64 {
        let mut error = 0f64;
        for (a, b) in left.pixels().zip(right.pixels()) {
            for channel in 0..3 {
                let diff = f64::from(a[channel]) - f64::from(b[channel]);
                error += diff * diff;
            }
        }
        let mean = error / (f64::from(left.width() * left.height()) * 3.0);
        10.0 * (255.0 * 255.0 / mean).log10()
    }

    #[test]
    fn quality_eighty_is_libwebps_base_quantizer() {
        assert_eq!(quality_index(80), 19);
        assert_eq!(quality_index(100), 0);
        assert_eq!(quality_index(0), 127);
    }

    #[test]
    fn a_lossy_webp_decodes_to_the_same_size_and_close_pixels() {
        for (width, height) in [(1, 1), (17, 9), (203, 131)] {
            let source = photo(width, height);
            let encoded = encode(&source, 80);
            assert_eq!(&encoded[12..16], b"VP8 ");
            let decoded = image::load_from_memory_with_format(&encoded, image::ImageFormat::WebP).unwrap();
            assert_eq!((decoded.width(), decoded.height()), (width, height));
            assert!(psnr(&source, &decoded.to_rgb8()) > 30.0, "{width}x{height}");
        }
    }

    #[test]
    fn transparency_rides_an_alpha_chunk() {
        let mut source = photo(40, 24);
        source.get_pixel_mut(3, 5)[3] = 7;
        let encoded = encode(&source, 80);
        assert_eq!(&encoded[12..16], b"VP8X");
        let decoded = image::load_from_memory_with_format(&encoded, image::ImageFormat::WebP).unwrap().to_rgba8();
        assert_eq!(decoded.get_pixel(3, 5)[3], 7);
        assert_eq!(decoded.get_pixel(4, 5)[3], 255);
    }
}
