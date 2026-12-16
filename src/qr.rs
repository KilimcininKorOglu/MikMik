pub fn render_lines(text: &str) -> Vec<String> {
    render_lines_with_margin(text, 4)
}

pub fn render_lines_with_margin(text: &str, margin: usize) -> Vec<String> {
    match encode(text) {
        Some(m) => render_utf8(&m, margin)
            .split('\n')
            .filter(|l| !l.is_empty())
            .map(str::to_owned)
            .collect(),
        None => Vec::new(),
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Mode {
    Numeric,
    Alphanumeric,
    Byte,
}

impl Mode {
    fn bit(self) -> u32 {
        match self {
            Mode::Numeric => 1,
            Mode::Alphanumeric => 2,
            Mode::Byte => 4,
        }
    }

    fn char_count_bits(self, version: usize) -> usize {
        let idx = if version < 10 {
            0
        } else if version < 27 {
            1
        } else {
            2
        };
        match self {
            Mode::Numeric => [10, 12, 14][idx],
            Mode::Alphanumeric => [9, 11, 13][idx],
            Mode::Byte => [8, 16, 16][idx],
        }
    }

    fn data_bits(self, len: usize) -> usize {
        match self {
            Mode::Numeric => 10 * (len / 3) + if len % 3 != 0 { (len % 3) * 3 + 1 } else { 0 },
            Mode::Alphanumeric => 11 * (len / 2) + 6 * (len % 2),
            Mode::Byte => len * 8,
        }
    }

    fn of_char(c: char) -> Mode {
        if c.is_ascii_digit() {
            Mode::Numeric
        } else if c.is_ascii_uppercase() || " $%*+-./:".contains(c) {
            Mode::Alphanumeric
        } else {
            Mode::Byte
        }
    }
}

const ALNUM: &[u8] = b"0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZ $%*+-./:";

const TOTAL_CODEWORDS: [usize; 41] = [
    0, 26, 44, 70, 100, 134, 172, 196, 242, 292, 346, 404, 466, 532, 581, 655, 733, 815, 901, 991,
    1085, 1156, 1258, 1364, 1474, 1588, 1706, 1828, 1921, 2051, 2185, 2323, 2465, 2611, 2761, 2876,
    3034, 3196, 3362, 3532, 3706,
];
const EC_BLOCKS_L: [usize; 40] = [
    1, 1, 1, 1, 1, 2, 2, 2, 2, 4, 4, 4, 4, 4, 6, 6, 6, 6, 7, 8, 8, 9, 9, 10, 12, 12, 12, 13, 14,
    15, 16, 17, 18, 19, 19, 20, 21, 22, 24, 25,
];
const EC_CODEWORDS_L: [usize; 40] = [
    7, 10, 15, 20, 26, 36, 40, 48, 60, 72, 80, 96, 104, 120, 132, 144, 168, 180, 196, 224, 224,
    252, 270, 300, 312, 336, 360, 390, 420, 450, 480, 510, 540, 570, 570, 600, 630, 660, 720, 750,
];
const ECL_L_BIT: u32 = 1;

fn data_capacity_bits(version: usize) -> usize {
    (TOTAL_CODEWORDS[version] - EC_CODEWORDS_L[version - 1]) * 8
}

#[derive(Clone, Debug)]
struct Segment {
    mode: Mode,
    data: String,
}

impl Segment {
    fn len(&self) -> usize {
        match self.mode {
            Mode::Byte => self.data.len(),
            _ => self.data.chars().count(),
        }
    }
}

fn single_capacity(version: usize, mode: Mode) -> usize {
    let usable = (data_capacity_bits(version) - (mode.char_count_bits(version) + 4)) as f64;
    match mode {
        Mode::Numeric => (usable / 10.0 * 3.0).floor() as usize,
        Mode::Alphanumeric => (usable / 11.0 * 2.0).floor() as usize,
        Mode::Byte => (usable / 8.0).floor() as usize,
    }
}

fn best_version(segs: &[Segment]) -> Option<usize> {
    match segs {
        [] => Some(1),
        [s] => (1..=40).find(|&v| s.len() <= single_capacity(v, s.mode)),
        _ => (1..=40).find(|&v| {
            let bits: usize = segs
                .iter()
                .map(|s| s.mode.char_count_bits(v) + 4 + s.mode.data_bits(s.len()))
                .sum();
            bits <= data_capacity_bits(v)
        }),
    }
}

fn raw_split(text: &str) -> Vec<Segment> {
    let mut out: Vec<Segment> = Vec::new();
    for c in text.chars() {
        let mode = Mode::of_char(c);
        match out.last_mut() {
            Some(last) if last.mode == mode => last.data.push(c),
            _ => out.push(Segment {
                mode,
                data: c.to_string(),
            }),
        }
    }
    out
}

fn optimal_segments(text: &str, version: usize) -> Vec<Segment> {
    struct Node {
        seg: Segment,
        length: usize,
        last_count: usize,
    }
    const START: usize = usize::MAX;

    let mut nodes: Vec<Node> = Vec::new();
    let mut layers: Vec<Vec<usize>> = Vec::new();
    for run in raw_split(text) {
        let modes: &[Mode] = match run.mode {
            Mode::Numeric => &[Mode::Numeric, Mode::Alphanumeric, Mode::Byte],
            Mode::Alphanumeric => &[Mode::Alphanumeric, Mode::Byte],
            Mode::Byte => &[Mode::Byte],
        };
        let chars = run.data.chars().count();
        let layer = modes
            .iter()
            .map(|&mode| {
                let length = if mode == Mode::Byte {
                    run.data.len()
                } else {
                    chars
                };
                nodes.push(Node {
                    seg: Segment {
                        mode,
                        data: run.data.clone(),
                    },
                    length,
                    last_count: 0,
                });
                nodes.len() - 1
            })
            .collect();
        layers.push(layer);
    }
    let end = nodes.len();
    let start = end + 1;

    let mut edges: Vec<Vec<(usize, usize)>> = vec![Vec::new(); nodes.len() + 2];
    let mut prev: Vec<usize> = vec![START];
    for layer in &layers {
        for &a in layer {
            let (mode, len) = (nodes[a].seg.mode, nodes[a].length);
            for &c in &prev {
                let cost = if c != START && nodes[c].seg.mode == mode {
                    let lc = nodes[c].last_count;
                    nodes[c].last_count += len;
                    mode.data_bits(lc + len) - mode.data_bits(lc)
                } else {
                    if c != START {
                        nodes[c].last_count = len;
                    }
                    mode.data_bits(len) + 4 + mode.char_count_bits(version)
                };
                let from = if c == START { start } else { c };
                edges[from].push((a, cost));
            }
        }
        prev = layer.clone();
    }
    for &c in &prev {
        let from = if c == START { start } else { c };
        edges[from].push((end, 0));
    }

    let mut dist: Vec<Option<usize>> = vec![None; nodes.len() + 2];
    let mut pred: Vec<Option<usize>> = vec![None; nodes.len() + 2];
    dist[start] = Some(0);
    let mut queue: Vec<(usize, usize)> = vec![(start, 0)];
    while !queue.is_empty() {
        let (node, cost) = queue.remove(0);
        for &(to, w) in &edges[node] {
            let c = cost + w;
            if dist[to].is_none_or(|d| d > c) {
                dist[to] = Some(c);
                let pos = queue.partition_point(|&(_, qc)| qc <= c);
                queue.insert(pos, (to, c));
                pred[to] = Some(node);
            }
        }
    }

    let mut path = Vec::new();
    let mut cur = pred[end];
    while let Some(n) = cur {
        if n == start {
            break;
        }
        path.push(n);
        cur = pred[n];
    }
    path.reverse();

    let mut out: Vec<Segment> = Vec::new();
    for n in path {
        let seg = &nodes[n].seg;
        match out.last_mut() {
            Some(last) if last.mode == seg.mode => last.data.push_str(&seg.data),
            _ => out.push(seg.clone()),
        }
    }
    out
}

struct Bits {
    buf: Vec<u8>,
    len: usize,
}

impl Bits {
    fn put(&mut self, val: u32, n: usize) {
        for i in 0..n {
            self.put_bit((val >> (n - i - 1)) & 1 == 1);
        }
    }

    fn put_bit(&mut self, bit: bool) {
        if self.buf.len() <= self.len / 8 {
            self.buf.push(0);
        }
        if bit {
            self.buf[self.len / 8] |= 0x80 >> (self.len % 8);
        }
        self.len += 1;
    }
}

fn gf_tables() -> ([u8; 512], [u8; 256]) {
    let mut exp = [0u8; 512];
    let mut log = [0u8; 256];
    let mut x: u32 = 1;
    for i in 0..255 {
        exp[i] = x as u8;
        log[x as usize] = i as u8;
        x <<= 1;
        if x & 0x100 != 0 {
            x ^= 0x11d;
        }
    }
    for i in 255..512 {
        exp[i] = exp[i - 255];
    }
    (exp, log)
}

fn rs_ec(data: &[u8], degree: usize, exp: &[u8; 512], log: &[u8; 256]) -> Vec<u8> {
    let mul = |a: u8, b: u8| -> u8 {
        if a == 0 || b == 0 {
            0
        } else {
            exp[log[a as usize] as usize + log[b as usize] as usize]
        }
    };
    let mut gen = vec![1u8];
    for n in 0..degree {
        let mut next = vec![0u8; gen.len() + 1];
        for (i, &g) in gen.iter().enumerate() {
            next[i] ^= g;
            next[i + 1] ^= mul(g, exp[n]);
        }
        gen = next;
    }
    let mut rem = vec![0u8; degree];
    for &d in data {
        let factor = d ^ rem[0];
        rem.remove(0);
        rem.push(0);
        for (r, &g) in rem.iter_mut().zip(&gen[1..]) {
            *r ^= mul(g, factor);
        }
    }
    rem
}

fn codewords(version: usize, segs: &[Segment]) -> Vec<u8> {
    let mut bits = Bits {
        buf: Vec::new(),
        len: 0,
    };
    for s in segs {
        bits.put(s.mode.bit(), 4);
        bits.put(s.len() as u32, s.mode.char_count_bits(version));
        match s.mode {
            Mode::Numeric => {
                let digits = s.data.as_bytes();
                for chunk in digits.chunks(3) {
                    let v = chunk.iter().fold(0u32, |a, &d| a * 10 + (d - b'0') as u32);
                    bits.put(
                        v,
                        if chunk.len() == 3 {
                            10
                        } else {
                            chunk.len() * 3 + 1
                        },
                    );
                }
            }
            Mode::Alphanumeric => {
                let idx = |c: u8| ALNUM.iter().position(|&a| a == c).unwrap_or(0) as u32;
                for pair in s.data.as_bytes().chunks(2) {
                    match pair {
                        [a, b] => bits.put(idx(*a) * 45 + idx(*b), 11),
                        [a] => bits.put(idx(*a), 6),
                        _ => unreachable!(),
                    }
                }
            }
            Mode::Byte => {
                for &b in s.data.as_bytes() {
                    bits.put(b as u32, 8);
                }
            }
        }
    }
    let capacity = data_capacity_bits(version);
    if bits.len + 4 <= capacity {
        bits.put(0, 4);
    }
    while bits.len % 8 != 0 {
        bits.put_bit(false);
    }
    let pad = (capacity - bits.len) / 8;
    for i in 0..pad {
        bits.put(if i % 2 == 1 { 17 } else { 236 }, 8);
    }

    let total = TOTAL_CODEWORDS[version];
    let ec_total = EC_CODEWORDS_L[version - 1];
    let data_total = total - ec_total;
    let blocks = EC_BLOCKS_L[version - 1];
    let group2 = total % blocks;
    let group1 = blocks - group2;
    let data_small = data_total / blocks;
    let ec_per_block = total / blocks - data_small;
    let (exp, log) = gf_tables();

    let mut data_blocks = Vec::with_capacity(blocks);
    let mut ec_blocks = Vec::with_capacity(blocks);
    let mut offset = 0;
    for b in 0..blocks {
        let n = if b < group1 {
            data_small
        } else {
            data_small + 1
        };
        let block = &bits.buf[offset..offset + n];
        ec_blocks.push(rs_ec(block, ec_per_block, &exp, &log));
        data_blocks.push(block);
        offset += n;
    }
    let mut out = Vec::with_capacity(total);
    for i in 0..data_small + 1 {
        for b in &data_blocks {
            if let Some(&v) = b.get(i) {
                out.push(v);
            }
        }
    }
    for i in 0..ec_per_block {
        for b in &ec_blocks {
            out.push(b[i]);
        }
    }
    out
}

struct Matrix {
    size: usize,
    data: Vec<u8>,
    reserved: Vec<bool>,
}

impl Matrix {
    fn set(&mut self, r: usize, c: usize, v: bool, reserve: bool) {
        let i = r * self.size + c;
        self.data[i] = v as u8;
        if reserve {
            self.reserved[i] = true;
        }
    }

    fn get(&self, r: usize, c: usize) -> u8 {
        self.data[r * self.size + c]
    }
}

fn bch_digit(mut v: u32) -> u32 {
    let mut n = 0;
    while v != 0 {
        n += 1;
        v >>= 1;
    }
    n
}

fn alignment_coords(version: usize) -> Vec<usize> {
    if version == 1 {
        return Vec::new();
    }
    let count = version / 7 + 2;
    let size = version * 4 + 17;
    let step = if size == 145 {
        26
    } else {
        (size - 13).div_ceil(2 * count - 2) * 2
    };
    let mut coords = vec![size - 7];
    for i in 1..count - 1 {
        coords.push(coords[i - 1] - step);
    }
    coords.push(6);
    coords.reverse();
    coords
}

fn set_format(m: &mut Matrix, mask: u32) {
    let n = m.size;
    let data = (ECL_L_BIT << 3) | mask;
    let g = bch_digit(1335);
    let mut d = data << 10;
    while bch_digit(d) >= g {
        d ^= 1335 << (bch_digit(d) - g);
    }
    let bits = ((data << 10) | d) ^ 21522;
    for o in 0..15 {
        let s = (bits >> o) & 1 == 1;
        if o < 6 {
            m.set(o, 8, s, true);
        } else if o < 8 {
            m.set(o + 1, 8, s, true);
        } else {
            m.set(n - 15 + o, 8, s, true);
        }
        if o < 8 {
            m.set(8, n - o - 1, s, true);
        } else if o < 9 {
            m.set(8, 15 - o, s, true);
        } else {
            m.set(8, 15 - o - 1, s, true);
        }
    }
    m.set(n - 8, 8, true, true);
}

fn mask_bit(mask: u32, r: usize, c: usize) -> bool {
    match mask {
        0 => (r + c) % 2 == 0,
        1 => r % 2 == 0,
        2 => c % 3 == 0,
        3 => (r + c) % 3 == 0,
        4 => (r / 2 + c / 3) % 2 == 0,
        5 => (r * c) % 2 + (r * c) % 3 == 0,
        6 => ((r * c) % 2 + (r * c) % 3) % 2 == 0,
        _ => ((r * c) % 3 + (r + c) % 2) % 2 == 0,
    }
}

fn apply_mask(m: &mut Matrix, mask: u32) {
    for r in 0..m.size {
        for c in 0..m.size {
            let i = r * m.size + c;
            if !m.reserved[i] {
                m.data[i] ^= mask_bit(mask, r, c) as u8;
            }
        }
    }
}

fn penalty(m: &Matrix) -> u64 {
    let n = m.size;
    let mut score = 0u64;
    // N1: runs of 5+ same-colour modules in rows and columns.
    for u in 0..n {
        let (mut rl, mut cl) = (0u64, 0u64);
        let (mut rp, mut cp) = (None, None);
        for f in 0..n {
            let a = m.get(u, f);
            if Some(a) == rp {
                rl += 1;
            } else {
                if rl >= 5 {
                    score += 3 + (rl - 5);
                }
                rp = Some(a);
                rl = 1;
            }
            let b = m.get(f, u);
            if Some(b) == cp {
                cl += 1;
            } else {
                if cl >= 5 {
                    score += 3 + (cl - 5);
                }
                cp = Some(b);
                cl = 1;
            }
        }
        if rl >= 5 {
            score += 3 + (rl - 5);
        }
        if cl >= 5 {
            score += 3 + (cl - 5);
        }
    }
    let mut blocks = 0u64;
    for r in 0..n - 1 {
        for c in 0..n - 1 {
            let s = m.get(r, c) + m.get(r, c + 1) + m.get(r + 1, c) + m.get(r + 1, c + 1);
            if s == 4 || s == 0 {
                blocks += 1;
            }
        }
    }
    score += blocks * 3;
    // N3: finder-like 1011101 patterns with 4 light modules on either side.
    let mut finders = 0u64;
    for s in 0..n {
        let (mut row, mut col) = (0u32, 0u32);
        for l in 0..n {
            row = ((row << 1) & 2047) | m.get(s, l) as u32;
            if l >= 10 && (row == 1488 || row == 93) {
                finders += 1;
            }
            col = ((col << 1) & 2047) | m.get(l, s) as u32;
            if l >= 10 && (col == 1488 || col == 93) {
                finders += 1;
            }
        }
    }
    score += finders * 40;
    // N4: dark ratio, computed in floating point like the library.
    let dark: u64 = m.data.iter().map(|&v| v as u64).sum();
    let ratio = (dark as f64 * 100.0 / m.data.len() as f64 / 5.0).ceil();
    score + ((ratio - 10.0).abs() as u64) * 10
}

fn encode(text: &str) -> Option<Matrix> {
    if text.is_empty() {
        return None;
    }
    let guess = best_version(&raw_split(text)).unwrap_or(40);
    let segs = optimal_segments(text, guess);
    let version = best_version(&segs)?;
    let words = codewords(version, &segs);

    let size = version * 4 + 17;
    let mut m = Matrix {
        size,
        data: vec![0; size * size],
        reserved: vec![false; size * size],
    };
    for (fr, fc) in [(0, 0), (size - 7, 0), (0, size - 7)] {
        for l in -1i32..=7 {
            let r = fr as i32 + l;
            if r < 0 || r >= size as i32 {
                continue;
            }
            for u in -1i32..=7 {
                let c = fc as i32 + u;
                if c < 0 || c >= size as i32 {
                    continue;
                }
                let dark = ((0..=6).contains(&l) && (u == 0 || u == 6))
                    || ((0..=6).contains(&u) && (l == 0 || l == 6))
                    || ((2..=4).contains(&l) && (2..=4).contains(&u));
                m.set(r as usize, c as usize, dark, true);
            }
        }
    }
    for r in 8..size - 8 {
        let v = r % 2 == 0;
        m.set(r, 6, v, true);
        m.set(6, r, v, true);
    }
    let coords = alignment_coords(version);
    let k = coords.len();
    for (i, &ar) in coords.iter().enumerate() {
        for (j, &ac) in coords.iter().enumerate() {
            if (i == 0 && j == 0) || (i == 0 && j == k - 1) || (i == k - 1 && j == 0) {
                continue;
            }
            for s in -2i32..=2 {
                for l in -2i32..=2 {
                    let dark = s == -2 || s == 2 || l == -2 || l == 2 || (s == 0 && l == 0);
                    m.set(
                        (ar as i32 + s) as usize,
                        (ac as i32 + l) as usize,
                        dark,
                        true,
                    );
                }
            }
        }
    }
    set_format(&mut m, 0);
    if version >= 7 {
        let g = bch_digit(7973);
        let mut d = (version as u32) << 12;
        while bch_digit(d) >= g {
            d ^= 7973 << (bch_digit(d) - g);
        }
        let bits = ((version as u32) << 12) | d;
        for l in 0..18 {
            let i = l / 3;
            let o = l % 3 + size - 11;
            let s = (bits >> l) & 1 == 1;
            m.set(i, o, s, true);
            m.set(o, i, s, true);
        }
    }
    let (mut row, mut inc) = (size as i32 - 1, -1i32);
    let (mut bit, mut byte) = (7i32, 0usize);
    let mut col = size as i32 - 1;
    while col > 0 {
        if col == 6 {
            col -= 1;
        }
        loop {
            for u in 0..2 {
                let c = (col - u) as usize;
                if !m.reserved[row as usize * size + c] {
                    let v = byte < words.len() && (words[byte] >> bit) & 1 == 1;
                    m.set(row as usize, c, v, false);
                    bit -= 1;
                    if bit == -1 {
                        byte += 1;
                        bit = 7;
                    }
                }
            }
            row += inc;
            if row < 0 || row >= size as i32 {
                row -= inc;
                inc = -inc;
                break;
            }
        }
        col -= 2;
    }
    // Mask selection: lowest penalty, first wins on ties.
    let mut best = (0u32, u64::MAX);
    for mask in 0..8 {
        set_format(&mut m, mask);
        apply_mask(&mut m, mask);
        let p = penalty(&m);
        apply_mask(&mut m, mask);
        if p < best.1 {
            best = (mask, p);
        }
    }
    apply_mask(&mut m, best.0);
    set_format(&mut m, best.0);
    Some(m)
}

fn render_utf8(m: &Matrix, margin: usize) -> String {
    let n = m.size;
    let blank = " ".repeat(n + margin * 2);
    let mut top = String::new();
    for _ in 0..margin / 2 {
        top.push_str(&blank);
        top.push('\n');
    }
    let side = " ".repeat(margin);
    let mut out = top.clone();
    for r in (0..n).step_by(2) {
        out.push_str(&side);
        for c in 0..n {
            let upper = m.get(r, c) == 1;
            let lower = r + 1 < n && m.get(r + 1, c) == 1;
            out.push(match (upper, lower) {
                (true, true) => '█',
                (true, false) => '▀',
                (false, true) => '▄',
                (false, false) => ' ',
            });
        }
        out.push_str(&side);
        out.push('\n');
    }
    top.pop();
    out.push_str(&top);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    const V3_TESTENV: &[&str] = &[
        "                                     ",
        "                                     ",
        "    █▀▀▀▀▀█ ▄▄█  ███ ▀▄▀█ █▀▀▀▀▀█    ",
        "    █ ███ █ ▀▄  ▄ ▄▄ ▀▄▄▀ █ ███ █    ",
        "    █ ▀▀▀ █ █▀█ █▀ ██ █▄▄ █ ▀▀▀ █    ",
        "    ▀▀▀▀▀▀▀ █ █▄▀ ▀▄▀▄█ █ ▀▀▀▀▀▀▀    ",
        "    █▀▄▀▄▄▀▀▄▄ ██ █▀    ▄▄█▀▀▄▀▀▄    ",
        "    ▄█ █▀ ▀██▄▄██▄ ▄▄▀ ▀ █ █▀▀██     ",
        "     ▀▄▄▄█▀▀  ▀█▀▀▀  █▄███▀▀ ▀ ▀▀    ",
        "     ▄▀▀█ ▀▀▄▀▀▀█▄  █▄  ▀▀▀▄▀█▀█▀    ",
        "    ▀▄▀▄▄ ▀█▀▄ █ ▀▄▀▄█ ▀▀▄▄▄ ▄ ▀▄    ",
        "    ▀ █   ▀▄▄ ▄▀█ ▀▄ ▄█▄▄█  █  ██    ",
        "    ▀ ▀▀▀▀▀▀▄  ██▄  █▄▄██▀▀▀█ █▄▄    ",
        "    █▀▀▀▀▀█ ▀▀  ▄▀▀▄█▀▀▄█ ▀ █▄▄▀▄    ",
        "    █ ███ █ ▄▀▀ ▀▀▀▀▀▀ ▄▀▀███▄▄█▀    ",
        "    █ ▀▀▀ █ ▄▀███ ▀ █▄▄▄█▄  █▀▀▄▀    ",
        "    ▀▀▀▀▀▀▀ ▀▀▀    ▀ ▀  ▀▀  ▀▀ ▀     ",
        "                                     ",
        "                                     ",
    ];

    const V3_SHORT: &[&str] = &[
        "                                     ",
        "                                     ",
        "    █▀▀▀▀▀█ ▄ █ ▀█▄▄██ ▀▄ █▀▀▀▀▀█    ",
        "    █ ███ █ ▄▄▄ █▄▄█▀▄  ▀ █ ███ █    ",
        "    █ ▀▀▀ █ ▄█ ▄▄▄█▄█ ▀▀▀ █ ▀▀▀ █    ",
        "    ▀▀▀▀▀▀▀ ▀▄█▄▀ ▀▄█ ▀ █ ▀▀▀▀▀▀▀    ",
        "    ▀▀██▀▄▀██▀▄▀▄▄█ ▀█▄▄▄█▄█▄▀ ▀▄    ",
        "    ▀ ▄▄▄▄▀▀▄ ▀ ▄▀██▄▀▄▄█▄ ██▄ ▄     ",
        "    ▀█▄█▀▄▀▄▀█▀ ▀▀▄▀█▀ █▄▄▄█▄▀▀ ▄    ",
        "      ▄▄▀ ▀██▀ █▀ ▄▀▄▀▄▄▀  ▀█▀▀▄     ",
        "    ██▀  ▀▀▀█▀▄▀▄▄  ▄█▄▄▄█▄▄▄▀█ ▄    ",
        "    █ ▄▀▄ ▀▄ ▄  ▄█▀██ ▀▄█▄█▄▀ ▀▄     ",
        "    ▀  ▀  ▀▀██  ▀ ▀▀▄▀ ▀█▀▀▀█▄███    ",
        "    █▀▀▀▀▀█ ▀▀██▀ ▄██▀█▀█ ▀ █▀▀▄     ",
        "    █ ███ █ █▀█▀▄▄▄ ▄█▄▄▀▀▀▀▀▄███    ",
        "    █ ▀▀▀ █ █▀  ▄█▀▀▄▀  ██▀█▀█▀█     ",
        "    ▀▀▀▀▀▀▀ ▀   ▀ ▀  ▀ ▀    ▀ ▀      ",
        "                                     ",
        "                                     ",
    ];

    const V4_ULID: &[&str] = &[
        "                                         ",
        "                                         ",
        "    █▀▀▀▀▀█ ▄ █ ▀█▄█ ▄   ▀▀▀  █▀▀▀▀▀█    ",
        "    █ ███ █ ▄▄▄ █▀▄█▄█  ▀▀▄▄█ █ ███ █    ",
        "    █ ▀▀▀ █ ▄█ ▄▄  ▄█  ▀█ ▄▀▄ █ ▀▀▀ █    ",
        "    ▀▀▀▀▀▀▀ ▀▄█▄▀ █▄█▄▀ ▀▄█▄▀ ▀▀▀▀▀▀▀    ",
        "    ▀██▀█ ▀▀▀▀▄▀▄▄▄▀  ▄   ▀▄ ▀▄▀ ▀▄█▄    ",
        "      ▀▄ █▀   ▀ ▄█▀██▀▄  ▄▀▄▀▄ ▀█▀▄▀     ",
        "    ▀▀█  ▀▀▄ ▀▀ ▀ ▀▄ ▄▄ █ ▀█▀▀▄█▀▀ ▄▄    ",
        "    ▄▄▄  █▀▄█▀██▀ ▄▄ ▄▀▀ ██  ▄▀   ▄▀     ",
        "     ▄ ▀██▀▄▀▀▄▀▄▄▄  █▀▄ ▄▀▄▀ ▄▀▀▄ █▄    ",
        "    ▄ █▄  ▀▀██▀ ▄█▀▀▀▀▀▄███▄ ██▀ ▀▄▀     ",
        "    █▄▀█▀█▀██   ▀ ▀▀█▄▄▀█ ▀█▄▀▄▀▀▄ █▄    ",
        "    █  ▄▀█▀ ██▄█▀ ▄▀█▀ ▄▄▄▀  ▄▄  █▄▀     ",
        "    ▀  ▀ ▀▀▀█▄█▀▄▄▄ █▄█▄█▄█ █▀▀▀█ ▄ █    ",
        "    █▀▀▀▀▀█ ▀▄▄ ▄█▀█▀██▄▄█▀██ ▀ ██▄█▄    ",
        "    █ ███ █ █▄▀ ▀ ▀▄█▄██▄ ▄ ██▀▀█▄ ▀▄    ",
        "    █ ▀▀▀ █ █▀▀█▀ ▄▀▀ █ ███▀▀▄█  ▄█      ",
        "    ▀▀▀▀▀▀▀ ▀ ▀▀   ▀▀ ▀   ▀▀▀▀▀▀   ▀     ",
        "                                         ",
        "                                         ",
    ];

    const V5_ALNUM: &[&str] = &[
        "                                             ",
        "                                             ",
        "    █▀▀▀▀▀█ ▄▀ ▄██▄▄▀█▀█▀ ██▄███  █▀▀▀▀▀█    ",
        "    █ ███ █ ▀███▀█▄▄▀██▄██▀▀▄ ▄▄  █ ███ █    ",
        "    █ ▀▀▀ █ █▄ ▄ ██ ▀ ▄█▀█▄█ █ ██ █ ▀▀▀ █    ",
        "    ▀▀▀▀▀▀▀ █▄▀ █ █ ▀ █ █ █ ▀ ▀▄▀ ▀▀▀▀▀▀▀    ",
        "    ██▄▀ ▄▀█▄ █▄  ▄█▀█  ▀▀▀▀ ▀▄▀█▄█▀▀▄█▀▄    ",
        "    ▄ █ █▀▀▀  ▀   ▄▄ █▀▀  █▄▄█  ▄▄█  ▄▀▄█    ",
        "     ▄▀▄▄█▀█▄█ ▄█  ▄▀  ▄▀██▄▄▀ ▀▀██     █    ",
        "    ▄▄▄▄▄█▀█▄▄▀ █▄▄ ▄▄▄ ▄▄█  ▄█ ▄ ▄█▄█ ▄▀    ",
        "     ▄▀▀▀█▀  ▄▀▀ ▀▀▄ ▄▄ ██▄▄  ▄▀▄▀█▀▄ █▄█    ",
        "    ▀█▄  █▀▄▄██▄ █ ▀▄   ▄  █▀▀  ██▀▀▀▀▄█▀    ",
        "     ▀▄ █ ▀▀ ▀███▄▀▄▀▀ ▄▀▄█▀▄██ ▄▄█ ▀▄  █    ",
        "    ▄█▄ ▄ ▀▄█▀▀███▀▀▀███▄▀▀ ▄▄▄▄▀█▀▀ ▀▀▀▀    ",
        "     ▀██▄▄▀▄▄▀██ ▄██ █▄▀██▄▄ ▄▄▀▀ █    ▀█    ",
        "    ▀▄█▀ █▀█▀█▄█ ▀▀ █▀▄██ ▀▀▀██ █ ▄▀  ▀▄▀    ",
        "    ▀▀▀ ▀ ▀▀██  ██▄▄█▄▀█▀█▀█▀▄█ █▀▀▀█▄▀ ▄    ",
        "    █▀▀▀▀▀█ ▀▄▄▀█ ██▀█▀▄▄ ▀▄▄▄█▀█ ▀ █▀█▀█    ",
        "    █ ███ █ ▄▀ ▄  ▄▄▀▄█▄▀▄▄████▄█▀▀██▀ ▄█    ",
        "    █ ▀▀▀ █ ▄▄    ▄▀▄█▀▀█▄  ▄▀▀██▄ ▄█▀  ▀    ",
        "    ▀▀▀▀▀▀▀ ▀ ▀ ▀    ▀▀ ▀ ▀▀▀  ▀▀▀▀▀▀  ▀▀    ",
        "                                             ",
        "                                             ",
    ];

    const V8_LONG: &[&str] = &[
        "                                                         ",
        "                                                         ",
        "    █▀▀▀▀▀█ █▀▀▀▀▄▄▄ ▀▄▀██ █▄ ▀ ██▀█ █▄  █▄▄█ █▀▀▀▀▀█    ",
        "    █ ███ █ █▀▄▀▀▀ ██▄   █    █ ████ ▄ ▀▀▄ █▀ █ ███ █    ",
        "    █ ▀▀▀ █ ▄  ▄  █▀███▄ ▄█▀▀▀██▀█▀ ▄█▄██▄▄   █ ▀▀▀ █    ",
        "    ▀▀▀▀▀▀▀ ▀▄▀ █▄█ ▀ █▄█ █ ▀ █ █▄▀▄▀▄█ ▀ ▀ █ ▀▀▀▀▀▀▀    ",
        "    ▀▀  ▀█▀  ▄    ██▀██ ▄▀██▀▀██▄▀█ ▀▀ █▀▄██▀ ▄▀▄▀▀█▀    ",
        "    ▀▀▀▄▀▀▀ ▄  ▄▀▀██ ▄█ █▀▄ ▄▀▀ ▀▄▀█▄ ▄▄▄█▀█  ▀ ▄▀█▀     ",
        "    ██  ▄█▀ ▀▄▄ ▀▄▄▀ ▀▄▄█▀▀▄█▄█▄ ▀█▀█  ██▄█▄▀▄█ ██▀▄▀    ",
        "    █▀▄▀▀ ▀▄ ▄▀ ▄ █▄███▀ ▄█▀▄▀▀▀▀ ▀▄▄ ▄ ██▀  ▀▀█▄ ▄▄     ",
        "    ▄▄ █▀ ▀ █▀█▀  ▀█ █▀ █▀▀▄█▄█▄ █▄▀██▀▄█ ▄█ █▄▄▀▀ █▀    ",
        "    █▄▀█ ▀▀██ ▄▄▀▄  ▄▀ █▀▄█▀▄█▀▀▀  ▄▄ ▀█▄█▄ ▄  ▄█▄▄▄▄    ",
        "     ▄▄▄▀█▀▀▀ █▀▄▀█▄▄▄█▀▀█▀▀▀ ▄▀▄█▄▄▀█ ▀▀ ▄▄▀▀█ █▀█▄     ",
        "    ▀▀▄ █▀▀▀██▀▄▀▄ ▀ ▀ ▄█ █▀▀▀█▀ ▄▄▄██  █ █ █▀▀▀█▀▄▄     ",
        "    █▄▀██ ▀ █▀▀ ▀▀▀▀▀▄▀▄▄▄█ ▀ █▀▄▄▄▄▀▄▀▀▀▀▄ █ ▀ █▀███    ",
        "    █ ▄▀█▀▀▀█▄██▄▀█▄█▄█▀ █▀███▀▀▄▄█▄▀ ▄███▀ ███▀▀█▄ ▄    ",
        "    ▄▄█  ▀▀▄▀▀█▄█▄▄▀ ▀▄▄█▀██▄ ▀█▄▄▄ ▀█ █▀ █ ▀   █ ▀█▀    ",
        "    ▄▄▀█ ▄▀▀▄▄▀█▄█▄▄█ ▄▀ ▀ ███  █▄▀█ █▄ ▀ ▀▀▀ ▄█▀▄█▄     ",
        "    ███ ▀ ▀▀████  ██▀██ ▄▀ ███ █▄▀█ ▀▀ █▀▄█▄█▀ ▀▄██▄     ",
        "     ▀ █▄▀▀███▄█ ▄ █ ▀  █▀█ ▀█▄ ▀▄▀█▄  ▄▄██  ▄▄▄▄▄▄▀     ",
        "    ▀▄█▀▀█▀ ▀▄▀▄▀▀█▄▄▄█▀▀▀ ███ ▄ ▀█▀█▄▀▀▀▀▄▄ ▄█▄▄▄▀ ▀    ",
        "     █▄▄ ▀▀ ▀ ▀▀█ █▀ ██▄█   ▀█▄▀▀ ▀▄▄ ▄▀▄█▀ █▀▄▀  ▄      ",
        "    ▀▀▀   ▀▀█ ███ ▀█ █▀ ███▀▀▀█▄ █▄▀██▀▄█ ▄▄█▀▀▀██▄█▀    ",
        "    █▀▀▀▀▀█ ▄▀▄ ▀▀█ ▄▄██▀▀█ ▀ █▀▀  ▄▄ █▀▄█ ██ ▀ █ ▄▄▄    ",
        "    █ ███ █ ▀██▀█▄▄▀ ▀▄▄█▀▀█▀██▀▄█▄ ▀▄▀██▀▄█▀▀██▀ █      ",
        "    █ ▀▀▀ █ ▄▄▀▄ ▄ ▄█▀ ▀ ▀█▀ ▀ ▀ ▄▄██▄▀▀█ █ ▀  █▄▀▄█▀    ",
        "    ▀▀▀▀▀▀▀ ▀▀▀▀ ▀▀▀▀ ▀     ▀  ▀    ▀ ▀▀▀▀ ▀   ▀▀▀▀▀▀    ",
        "                                                         ",
        "                                                         ",
    ];

    #[test]
    fn matches_oracle_samples() {
        for (url, expected) in [
            ("https://claude.ai/code?environment=env_01TESTENV", V3_TESTENV),
            ("https://claude.ai/code?environment=env_1", V3_SHORT),
            ("https://claude.ai/code?environment=env_01HZY3K8Q9W7NV5XJ2MTRB6CDE", V4_ULID),
            ("https://claude.ai/code?environment=env_ABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZ", V5_ALNUM),
            ("https://claude.ai/code?environment=env_q7Zq7Zq7Zq7Zq7Zq7Zq7Zq7Zq7Zq7Zq7Zq7Zq7Zq7Zq7Zq7Zq7Zq7Zq7Zq7Zq7Zq7Zq7Zq7Zq7Zq7Zq7Zq7Zq7Zq7Zq7Zq7Zq7Zq7Zq7Zq7Zq7Zq7Zq7Zq7Zq7Zq7Z", V8_LONG),
        ] {
            assert_eq!(render_lines(url), *expected, "{url}");
        }
    }

    #[test]
    fn margin_zero_drops_quiet_zone() {
        let lines = render_lines_with_margin("https://claude.ai/code?environment=env_01TESTENV", 0);
        let expected: Vec<String> = V3_TESTENV[2..V3_TESTENV.len() - 2]
            .iter()
            .map(|l| l[4..l.len() - 4].to_string())
            .collect();
        assert_eq!(lines, expected);
    }

    #[test]
    fn empty_input_renders_nothing() {
        assert!(render_lines("").is_empty());
    }
}
