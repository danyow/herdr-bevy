// 移植自 python-qrcode 8.2（https://github.com/lincolnloop/python-qrcode），用 Rust 改写，只保留纠错级别 L。
// BSD-3-Clause，Copyright (c) 2011, Lincoln Loop；其中一部分来自 pyqrnative 与 QRCode for Javascript，
// MIT，Copyright (c) 2009 Kazuhiko Arase。许可证全文见仓库根目录的 THIRD-PARTY-NOTICES.md。

//! 二维码编码：只实现纠错级别 L，自动选版本与掩码，矩阵四周带四格留白。
//! 数据按类型分段，每段至少 20 字节。

/// 纠错级别 L 的取值（写入格式信息）。
const ERROR_CORRECT_L: u32 = 1;

/// RS_BLOCK_TABLE 中 L 级别的行：(块数, 总码字, 数据码字, 块数, 总码字, 数据码字)。
const RS_BLOCKS_L: [(usize, usize, usize, usize, usize, usize); 40] = [
    (1, 26, 19, 0, 0, 0),
    (1, 44, 34, 0, 0, 0),
    (1, 70, 55, 0, 0, 0),
    (1, 100, 80, 0, 0, 0),
    (1, 134, 108, 0, 0, 0),
    (2, 86, 68, 0, 0, 0),
    (2, 98, 78, 0, 0, 0),
    (2, 121, 97, 0, 0, 0),
    (2, 146, 116, 0, 0, 0),
    (2, 86, 68, 2, 87, 69),
    (4, 101, 81, 0, 0, 0),
    (2, 116, 92, 2, 117, 93),
    (4, 133, 107, 0, 0, 0),
    (3, 145, 115, 1, 146, 116),
    (5, 109, 87, 1, 110, 88),
    (5, 122, 98, 1, 123, 99),
    (1, 135, 107, 5, 136, 108),
    (5, 150, 120, 1, 151, 121),
    (3, 141, 113, 4, 142, 114),
    (3, 135, 107, 5, 136, 108),
    (4, 144, 116, 4, 145, 117),
    (2, 139, 111, 7, 140, 112),
    (4, 151, 121, 5, 152, 122),
    (6, 147, 117, 4, 148, 118),
    (8, 132, 106, 4, 133, 107),
    (10, 142, 114, 2, 143, 115),
    (8, 152, 122, 4, 153, 123),
    (3, 147, 117, 10, 148, 118),
    (7, 146, 116, 7, 147, 117),
    (5, 145, 115, 10, 146, 116),
    (13, 145, 115, 3, 146, 116),
    (17, 145, 115, 0, 0, 0),
    (17, 145, 115, 1, 146, 116),
    (13, 145, 115, 6, 146, 116),
    (12, 151, 121, 7, 152, 122),
    (6, 151, 121, 14, 152, 122),
    (17, 152, 122, 4, 153, 123),
    (4, 152, 122, 18, 153, 123),
    (20, 147, 117, 4, 148, 118),
    (19, 148, 118, 6, 149, 119),
];

const PATTERN_POSITION: [&[usize]; 40] = [
    &[],
    &[6, 18],
    &[6, 22],
    &[6, 26],
    &[6, 30],
    &[6, 34],
    &[6, 22, 38],
    &[6, 24, 42],
    &[6, 26, 46],
    &[6, 28, 50],
    &[6, 30, 54],
    &[6, 32, 58],
    &[6, 34, 62],
    &[6, 26, 46, 66],
    &[6, 26, 48, 70],
    &[6, 26, 50, 74],
    &[6, 30, 54, 78],
    &[6, 30, 56, 82],
    &[6, 30, 58, 86],
    &[6, 34, 62, 90],
    &[6, 28, 50, 72, 94],
    &[6, 26, 50, 74, 98],
    &[6, 30, 54, 78, 102],
    &[6, 28, 54, 80, 106],
    &[6, 32, 58, 84, 110],
    &[6, 30, 58, 86, 114],
    &[6, 34, 62, 90, 118],
    &[6, 26, 50, 74, 98, 122],
    &[6, 30, 54, 78, 102, 126],
    &[6, 26, 52, 78, 104, 130],
    &[6, 30, 56, 82, 108, 134],
    &[6, 34, 60, 86, 112, 138],
    &[6, 30, 58, 86, 114, 142],
    &[6, 34, 62, 90, 118, 146],
    &[6, 30, 54, 78, 102, 126, 150],
    &[6, 24, 50, 76, 102, 128, 154],
    &[6, 28, 54, 80, 106, 132, 158],
    &[6, 32, 58, 84, 110, 136, 162],
    &[6, 26, 54, 82, 110, 138, 166],
    &[6, 30, 58, 86, 114, 142, 170],
];

const MODE_NUMBER: u32 = 1;
const MODE_ALPHA_NUM: u32 = 2;
const MODE_8BIT_BYTE: u32 = 4;
const ALPHA_NUM: &[u8] = b"0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZ $%*+-./:";
const OPTIMIZE: usize = 20;

fn rs_blocks(version: usize) -> Vec<(usize, usize)> {
    let (c1, t1, d1, c2, t2, d2) = RS_BLOCKS_L[version - 1];
    let mut out = vec![(t1, d1); c1];
    out.extend(std::iter::repeat_n((t2, d2), c2));
    out
}

fn bit_limit(version: usize) -> usize {
    rs_blocks(version).iter().map(|b| b.1 * 8).sum()
}

/// mode_sizes_for_version：1–9、10–26、27–40 三档。
fn size_class(version: usize) -> usize {
    if version < 10 {
        0
    } else if version < 27 {
        1
    } else {
        2
    }
}

fn length_bits(mode: u32, class: usize) -> usize {
    let table = match mode {
        MODE_NUMBER => [10, 12, 14],
        MODE_ALPHA_NUM => [9, 11, 13],
        _ => [8, 16, 16],
    };
    table[class]
}

struct Bits {
    buffer: Vec<u8>,
    length: usize,
}

impl Bits {
    fn new() -> Self {
        Bits { buffer: Vec::new(), length: 0 }
    }
    fn put(&mut self, num: u32, length: usize) {
        for i in 0..length {
            self.put_bit((num >> (length - i - 1)) & 1 == 1);
        }
    }
    fn put_bit(&mut self, bit: bool) {
        let index = self.length / 8;
        if self.buffer.len() <= index {
            self.buffer.push(0);
        }
        if bit {
            self.buffer[index] |= 0x80 >> (self.length % 8);
        }
        self.length += 1;
    }
}

struct Chunk {
    mode: u32,
    data: Vec<u8>,
}

impl Chunk {
    fn write(&self, buffer: &mut Bits) {
        match self.mode {
            MODE_NUMBER => {
                for group in self.data.chunks(3) {
                    let value: u32 = group.iter().fold(0, |acc, d| acc * 10 + u32::from(d - b'0'));
                    buffer.put(value, [0, 4, 7, 10][group.len()]);
                }
            }
            MODE_ALPHA_NUM => {
                let index = |c: u8| ALPHA_NUM.iter().position(|&a| a == c).unwrap_or(0) as u32;
                for pair in self.data.chunks(2) {
                    if pair.len() > 1 {
                        buffer.put(index(pair[0]) * 45 + index(pair[1]), 11);
                    } else {
                        buffer.put(index(pair[0]), 6);
                    }
                }
            }
            _ => {
                for &c in &self.data {
                    buffer.put(u32::from(c), 8);
                }
            }
        }
    }
}

/// _optimal_split：按 re.search 的最左最长匹配切出至少 `minimum` 个同类字符的段（数据不超过 minimum 时要求整段同类）。
fn optimal_split(data: &[u8], class: fn(u8) -> bool, minimum: usize, whole: bool) -> Vec<(bool, Vec<u8>)> {
    let mut out = Vec::new();
    if whole {
        if !data.is_empty() && data.iter().all(|&c| class(c)) {
            out.push((true, data.to_vec()));
        } else if !data.is_empty() {
            out.push((false, data.to_vec()));
        }
        return out;
    }
    let mut rest = data;
    while !rest.is_empty() {
        // 最左匹配：第一个长度不少于 minimum 的同类连续段。
        let mut found = None;
        let mut i = 0;
        while i < rest.len() {
            if class(rest[i]) {
                let start = i;
                while i < rest.len() && class(rest[i]) {
                    i += 1;
                }
                if i - start >= minimum {
                    found = Some((start, i));
                    break;
                }
            } else {
                i += 1;
            }
        }
        let Some((start, end)) = found else { break };
        if start > 0 {
            out.push((false, rest[..start].to_vec()));
        }
        out.push((true, rest[start..end].to_vec()));
        rest = &rest[end..];
    }
    if !rest.is_empty() {
        out.push((false, rest.to_vec()));
    }
    out
}

/// 按数据类型切成最省空间的分段，每段至少 20 字节。
fn optimal_chunks(data: &[u8]) -> Vec<Chunk> {
    let whole = data.len() <= OPTIMIZE;
    let mut out = Vec::new();
    for (is_num, chunk) in optimal_split(data, |c| c.is_ascii_digit(), OPTIMIZE, whole) {
        if is_num {
            out.push(Chunk { mode: MODE_NUMBER, data: chunk });
        } else {
            for (is_alpha, sub) in optimal_split(&chunk, |c| ALPHA_NUM.contains(&c), OPTIMIZE, whole) {
                out.push(Chunk { mode: if is_alpha { MODE_ALPHA_NUM } else { MODE_8BIT_BYTE }, data: sub });
            }
        }
    }
    out
}

/// QRCode.best_fit：按起始版本的长度字段估算所需位数，再在 BIT_LIMIT_TABLE 中二分查找。
fn best_fit(chunks: &[Chunk], start: usize) -> Result<usize, String> {
    let class = size_class(start);
    let mut buffer = Bits::new();
    for chunk in chunks {
        buffer.put(chunk.mode, 4);
        buffer.put(chunk.data.len() as u32, length_bits(chunk.mode, class));
        chunk.write(&mut buffer);
    }
    let needed = buffer.length;
    let version = (start..=40).find(|&v| bit_limit(v) >= needed).unwrap_or(41);
    if version == 41 {
        return Err("二维码数据过长".into());
    }
    if size_class(version) != class {
        return best_fit(chunks, version);
    }
    Ok(version)
}

struct Gf {
    exp: [u32; 256],
    log: [u32; 256],
}

impl Gf {
    fn new() -> Self {
        let mut exp = [0u32; 256];
        let mut log = [0u32; 256];
        for (i, slot) in exp.iter_mut().enumerate().take(8) {
            *slot = 1 << i;
        }
        for i in 8..256 {
            exp[i] = exp[i - 4] ^ exp[i - 5] ^ exp[i - 6] ^ exp[i - 8];
        }
        for i in 0..255 {
            log[exp[i] as usize] = i as u32;
        }
        Gf { exp, log }
    }
    fn mul(&self, a: u32, b: u32) -> u32 {
        if a == 0 || b == 0 { 0 } else { self.exp[((self.log[a as usize] + self.log[b as usize]) % 255) as usize] }
    }
}

/// 数据码字之后跟纠错码字，按块交错。
fn create_bytes(buffer: &Bits, blocks: &[(usize, usize)]) -> Vec<u8> {
    let gf = Gf::new();
    let mut offset = 0;
    let mut dcdata: Vec<Vec<u8>> = Vec::new();
    let mut ecdata: Vec<Vec<u8>> = Vec::new();
    for &(total, dc_count) in blocks {
        let ec_count = total - dc_count;
        let dc: Vec<u8> = buffer.buffer[offset..offset + dc_count].to_vec();
        offset += dc_count;
        // 生成多项式 ∏(x - α^i)，系数从高次到低次。
        let mut generator = vec![1u32];
        for i in 0..ec_count {
            let root = gf.exp[i % 255];
            let mut next = vec![0u32; generator.len() + 1];
            for (k, &g) in generator.iter().enumerate() {
                next[k] ^= g;
                next[k + 1] ^= gf.mul(g, root);
            }
            generator = next;
        }
        let mut rem = vec![0u32; ec_count];
        for &d in &dc {
            let factor = u32::from(d) ^ rem[0];
            rem.rotate_left(1);
            rem[ec_count - 1] = 0;
            for j in 0..ec_count {
                rem[j] ^= gf.mul(generator[j + 1], factor);
            }
        }
        dcdata.push(dc);
        ecdata.push(rem.into_iter().map(|v| v as u8).collect());
    }
    let mut data = Vec::new();
    let max_dc = dcdata.iter().map(Vec::len).max().unwrap_or(0);
    let max_ec = ecdata.iter().map(Vec::len).max().unwrap_or(0);
    for i in 0..max_dc {
        data.extend(dcdata.iter().filter_map(|d| d.get(i)));
    }
    for i in 0..max_ec {
        data.extend(ecdata.iter().filter_map(|e| e.get(i)));
    }
    data
}

fn create_data(version: usize, chunks: &[Chunk]) -> Result<Vec<u8>, String> {
    let class = size_class(version);
    let mut buffer = Bits::new();
    for chunk in chunks {
        buffer.put(chunk.mode, 4);
        buffer.put(chunk.data.len() as u32, length_bits(chunk.mode, class));
        chunk.write(&mut buffer);
    }
    let blocks = rs_blocks(version);
    let limit = bit_limit(version);
    if buffer.length > limit {
        return Err(format!("Code length overflow. Data size ({}) > size available ({limit})", buffer.length));
    }
    for _ in 0..(limit - buffer.length).min(4) {
        buffer.put_bit(false);
    }
    let delimit = buffer.length % 8;
    if delimit != 0 {
        for _ in 0..8 - delimit {
            buffer.put_bit(false);
        }
    }
    let fill = (limit - buffer.length) / 8;
    for i in 0..fill {
        buffer.put(if i % 2 == 0 { 0xEC } else { 0x11 }, 8);
    }
    Ok(create_bytes(&buffer, &blocks))
}

fn bch_digit(mut data: u32) -> i32 {
    let mut digit = 0;
    while data != 0 {
        digit += 1;
        data >>= 1;
    }
    digit
}

fn bch_type_info(data: u32) -> u32 {
    const G15: u32 = (1 << 10) | (1 << 8) | (1 << 5) | (1 << 4) | (1 << 2) | (1 << 1) | 1;
    const G15_MASK: u32 = (1 << 14) | (1 << 12) | (1 << 10) | (1 << 4) | (1 << 1);
    let mut d = data << 10;
    while bch_digit(d) - bch_digit(G15) >= 0 {
        d ^= G15 << (bch_digit(d) - bch_digit(G15));
    }
    ((data << 10) | d) ^ G15_MASK
}

fn bch_type_number(data: u32) -> u32 {
    const G18: u32 = (1 << 12) | (1 << 11) | (1 << 10) | (1 << 9) | (1 << 8) | (1 << 5) | (1 << 2) | 1;
    let mut d = data << 12;
    while bch_digit(d) - bch_digit(G18) >= 0 {
        d ^= G18 << (bch_digit(d) - bch_digit(G18));
    }
    (data << 12) | d
}

fn mask(pattern: u32, i: usize, j: usize) -> bool {
    match pattern {
        0 => (i + j) % 2 == 0,
        1 => i % 2 == 0,
        2 => j % 3 == 0,
        3 => (i + j) % 3 == 0,
        4 => (i / 2 + j / 3) % 2 == 0,
        5 => (i * j) % 2 + (i * j) % 3 == 0,
        6 => ((i * j) % 2 + (i * j) % 3) % 2 == 0,
        _ => ((i * j) % 3 + (i + j) % 2) % 2 == 0,
    }
}

type Modules = Vec<Vec<Option<bool>>>;

fn blank(version: usize) -> Modules {
    let n = version * 4 + 17;
    let mut m: Modules = vec![vec![None; n]; n];
    for (row, col) in [(0, 0), (n - 7, 0), (0, n - 7)] {
        for r in -1i64..8 {
            let rr = row as i64 + r;
            if rr <= -1 || rr >= n as i64 {
                continue;
            }
            for c in -1i64..8 {
                let cc = col as i64 + c;
                if cc <= -1 || cc >= n as i64 {
                    continue;
                }
                let on = ((0..=6).contains(&r) && (c == 0 || c == 6))
                    || ((0..=6).contains(&c) && (r == 0 || r == 6))
                    || ((2..=4).contains(&r) && (2..=4).contains(&c));
                m[rr as usize][cc as usize] = Some(on);
            }
        }
    }
    let pos = PATTERN_POSITION[version - 1];
    for &row in pos {
        for &col in pos {
            if m[row][col].is_some() {
                continue;
            }
            for r in -2i64..3 {
                for c in -2i64..3 {
                    let on = r == -2 || r == 2 || c == -2 || c == 2 || (r == 0 && c == 0);
                    m[(row as i64 + r) as usize][(col as i64 + c) as usize] = Some(on);
                }
            }
        }
    }
    for r in 8..n - 8 {
        if m[r][6].is_none() {
            m[r][6] = Some(r % 2 == 0);
        }
    }
    for c in 8..n - 8 {
        if m[6][c].is_none() {
            m[6][c] = Some(c % 2 == 0);
        }
    }
    m
}

fn make_impl(version: usize, test: bool, pattern: u32, data: &[u8]) -> Vec<Vec<bool>> {
    let n = version * 4 + 17;
    let mut m = blank(version);
    let bits = bch_type_info((ERROR_CORRECT_L << 3) | pattern);
    for i in 0..15 {
        let on = !test && (bits >> i) & 1 == 1;
        if i < 6 {
            m[i][8] = Some(on);
        } else if i < 8 {
            m[i + 1][8] = Some(on);
        } else {
            m[n - 15 + i][8] = Some(on);
        }
    }
    for i in 0..15 {
        let on = !test && (bits >> i) & 1 == 1;
        if i < 8 {
            m[8][n - i - 1] = Some(on);
        } else if i < 9 {
            m[8][15 - i] = Some(on);
        } else {
            m[8][15 - i - 1] = Some(on);
        }
    }
    m[n - 8][8] = Some(!test);
    if version >= 7 {
        let bits = bch_type_number(version as u32);
        for i in 0..18 {
            let on = !test && (bits >> i) & 1 == 1;
            m[i / 3][i % 3 + n - 8 - 3] = Some(on);
        }
        for i in 0..18 {
            let on = !test && (bits >> i) & 1 == 1;
            m[i % 3 + n - 8 - 3][i / 3] = Some(on);
        }
    }
    // map_data
    let mut inc: i64 = -1;
    let mut row: i64 = n as i64 - 1;
    let mut bit_index: i32 = 7;
    let mut byte_index = 0usize;
    let mut col = n as i64 - 1;
    while col > 0 {
        let mut c0 = col;
        if c0 <= 6 {
            c0 -= 1;
        }
        loop {
            for c in [c0, c0 - 1] {
                let cell = &mut m[row as usize][c as usize];
                if cell.is_none() {
                    let mut dark = false;
                    if byte_index < data.len() {
                        dark = (data[byte_index] >> bit_index) & 1 == 1;
                    }
                    if mask(pattern, row as usize, c as usize) {
                        dark = !dark;
                    }
                    *cell = Some(dark);
                    bit_index -= 1;
                    if bit_index == -1 {
                        byte_index += 1;
                        bit_index = 7;
                    }
                }
            }
            row += inc;
            if row < 0 || row >= n as i64 {
                row -= inc;
                inc = -inc;
                break;
            }
        }
        col -= 2;
    }
    m.into_iter().map(|r| r.into_iter().map(|v| v.unwrap_or(false)).collect()).collect()
}

fn lost_point(m: &[Vec<bool>]) -> u64 {
    let n = m.len();
    // level 1：同色连续 5 个及以上
    let mut container = vec![0u64; n + 1];
    for row in m {
        let mut prev = row[0];
        let mut length = 0;
        for &v in row {
            if v == prev {
                length += 1;
            } else {
                if length >= 5 {
                    container[length] += 1;
                }
                length = 1;
                prev = v;
            }
        }
        if length >= 5 {
            container[length] += 1;
        }
    }
    for col in 0..n {
        let mut prev = m[0][col];
        let mut length = 0;
        for row in m {
            if row[col] == prev {
                length += 1;
            } else {
                if length >= 5 {
                    container[length] += 1;
                }
                length = 1;
                prev = row[col];
            }
        }
        if length >= 5 {
            container[length] += 1;
        }
    }
    let mut lost: u64 = (5..=n).map(|len| container[len] * (len as u64 - 2)).sum();
    // level 2：2×2 同色块
    for row in 0..n - 1 {
        let (this, next) = (&m[row], &m[row + 1]);
        let mut col = 0;
        while col < n - 1 {
            let top_right = this[col + 1];
            if top_right != next[col + 1] {
                col += 2;
                continue;
            } else if top_right != this[col] || top_right != next[col] {
                col += 1;
                continue;
            }
            lost += 3;
            col += 1;
        }
    }
    // level 3：1:1:3:1:1 图形
    let hit = |get: &dyn Fn(usize) -> bool| -> bool {
        !get(1) && get(4) && !get(5) && get(6) && !get(9)
            && ((get(0) && get(2) && get(3) && !get(7) && !get(8) && !get(10))
                || (!get(0) && !get(2) && !get(3) && get(7) && get(8) && get(10)))
    };
    if n > 10 {
        for row in m {
            let mut col = 0;
            while col < n - 10 {
                if hit(&|k| row[col + k]) {
                    lost += 40;
                }
                col += if row[col + 10] { 2 } else { 1 };
            }
        }
        for col in 0..n {
            let mut row = 0;
            while row < n - 10 {
                if hit(&|k| m[row + k][col]) {
                    lost += 40;
                }
                row += if m[row + 10][col] { 2 } else { 1 };
            }
        }
    }
    // level 4：深色比例
    let dark: usize = m.iter().map(|r| r.iter().filter(|&&v| v).count()).sum();
    let percent = dark as f64 / (n * n) as f64;
    let rating = ((percent * 100.0 - 50.0).abs() / 5.0) as u64;
    lost + rating * 10
}

/// QRCode(error_correction=ERROR_CORRECT_L, border=4).add_data(text); get_matrix()
pub fn matrix(text: &str) -> Result<Vec<Vec<bool>>, String> {
    let chunks = optimal_chunks(text.as_bytes());
    let version = best_fit(&chunks, 1)?;
    let data = create_data(version, &chunks)?;
    let mut best = 0;
    let mut min_lost = 0;
    for pattern in 0..8 {
        let lost = lost_point(&make_impl(version, true, pattern, &data));
        if pattern == 0 || min_lost > lost {
            min_lost = lost;
            best = pattern;
        }
    }
    let modules = make_impl(version, false, best, &data);
    let border = 4;
    let width = modules.len() + border * 2;
    let mut code = vec![vec![false; width]; border];
    for row in modules {
        let mut line = vec![false; border];
        line.extend(row);
        line.extend(vec![false; border]);
        code.push(line);
    }
    code.extend(vec![vec![false; width]; border]);
    Ok(code)
}
