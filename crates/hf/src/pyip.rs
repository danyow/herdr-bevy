// 移植自 CPython 3.12.3 的 Lib/ipaddress.py（https://github.com/python/cpython），用 Rust 改写，只保留网段解析、包含判断、文本格式和 is_global。
// Python Software Foundation License 2，Copyright (c) 2001-2023 Python Software Foundation。许可证全文见仓库根目录的 THIRD-PARTY-NOTICES.md。

//! IP 地址与网段：解析（地址可带主机位）、包含与重叠判断，IPv6 地址按压缩写法输出
//! （IPv4 映射地址也写成十六进制）。

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Net {
    pub v6: bool,
    pub addr: u128,
    pub prefix: u32,
}

fn bits(v6: bool) -> u32 {
    if v6 { 128 } else { 32 }
}

fn mask(v6: bool, prefix: u32) -> u128 {
    let total = bits(v6);
    let all = if v6 { u128::MAX } else { u32::MAX as u128 };
    if prefix == 0 { 0 } else { (all << (total - prefix)) & all }
}

/// IPv4Address 的严格解析：四段十进制，每段不超过 255、不带前导零。
pub fn parse_v4(text: &str) -> Option<u32> {
    let parts: Vec<&str> = text.split('.').collect();
    if text.is_empty() || parts.len() != 4 {
        return None;
    }
    let mut out = 0u32;
    for part in parts {
        if part.is_empty() || !part.chars().all(|c| c.is_ascii_digit()) || part.len() > 3 || (part != "0" && part.starts_with('0')) {
            return None;
        }
        let n: u32 = part.parse().ok()?;
        if n > 255 {
            return None;
        }
        out = out << 8 | n;
    }
    Some(out)
}

/// IPv6Address._ip_int_from_string（不接受 % 区域）。
pub fn parse_v6(text: &str) -> Option<u128> {
    if text.is_empty() || text.contains('%') {
        return None;
    }
    let mut parts: Vec<String> = text.split(':').map(str::to_string).collect();
    if parts.len() < 3 {
        return None;
    }
    if parts.last().is_some_and(|p| p.contains('.')) {
        let v4 = parse_v4(&parts.pop().unwrap())?;
        parts.push(format!("{:x}", v4 >> 16 & 0xffff));
        parts.push(format!("{:x}", v4 & 0xffff));
    }
    if parts.len() > 9 {
        return None;
    }
    let mut skip = None;
    for (i, part) in parts.iter().enumerate().take(parts.len() - 1).skip(1) {
        if part.is_empty() {
            if skip.is_some() {
                return None;
            }
            skip = Some(i);
        }
    }
    let (hi, lo, skipped) = match skip {
        Some(index) => {
            let mut hi = index;
            let mut lo = parts.len() - index - 1;
            if parts[0].is_empty() {
                hi -= 1;
                if hi > 0 {
                    return None;
                }
            }
            if parts.last().unwrap().is_empty() {
                lo -= 1;
                if lo > 0 {
                    return None;
                }
            }
            let skipped = 8i32 - (hi + lo) as i32;
            if skipped < 1 {
                return None;
            }
            (hi, lo, skipped as u32)
        }
        None => {
            if parts.len() != 8 || parts[0].is_empty() || parts[7].is_empty() {
                return None;
            }
            (8, 0, 0)
        }
    };
    let hextet = |s: &str| -> Option<u128> {
        if s.is_empty() || s.len() > 4 || !s.chars().all(|c| c.is_ascii_hexdigit()) {
            return None;
        }
        u128::from_str_radix(s, 16).ok()
    };
    let mut value: u128 = 0;
    for part in &parts[..hi] {
        value = value << 16 | hextet(part)?;
    }
    if skipped > 0 {
        value = if skipped >= 8 { 0 } else { value << (16 * skipped) };
    }
    for part in &parts[parts.len() - lo..] {
        value = value << 16 | hextet(part)?;
    }
    Some(value)
}

fn prefix_string(text: &str, v6: bool) -> Option<u32> {
    if text.is_empty() || !text.chars().all(|c| c.is_ascii_digit()) {
        return None;
    }
    let digits = text.trim_start_matches('0');
    if digits.len() > 3 {
        return None;
    }
    let n: u32 = if digits.is_empty() { 0 } else { digits.parse().ok()? };
    (n <= bits(v6)).then_some(n)
}

/// IPv4 的掩码可以写成前缀长度、点分掩码或反掩码。
fn v4_netmask(text: &str) -> Option<u32> {
    if let Some(n) = prefix_string(text, false) {
        return Some(n);
    }
    let ip = parse_v4(text)?;
    let from_int = |ip: u32| -> Option<u32> {
        let trailing = if ip == 0 { 32 } else { ip.trailing_zeros() };
        let prefix = 32 - trailing;
        let leading: u64 = if trailing >= 32 { 0 } else { (ip >> trailing) as u64 };
        (leading == (1u64 << prefix) - 1).then_some(prefix)
    };
    from_int(ip).or_else(|| from_int(ip ^ u32::MAX))
}

/// 解析网段，主机位清零。
pub fn network(text: &str) -> Option<Net> {
    let parts: Vec<&str> = text.split('/').collect();
    if parts.len() > 2 {
        return None;
    }
    if let Some(ip) = parse_v4(parts[0]) {
        let prefix = match parts.get(1) {
            Some(m) => v4_netmask(m),
            None => Some(32),
        };
        if let Some(prefix) = prefix {
            return Some(Net { v6: false, addr: ip as u128 & mask(false, prefix), prefix });
        }
    }
    let ip = parse_v6(parts[0])?;
    let prefix = match parts.get(1) {
        Some(m) => prefix_string(m, true)?,
        None => 128,
    };
    Some(Net { v6: true, addr: ip & mask(true, prefix), prefix })
}

/// 解析 IP 地址。
pub fn address(text: &str) -> Option<(bool, u128)> {
    parse_v4(text).map(|v| (false, v as u128)).or_else(|| parse_v6(text).map(|v| (true, v)))
}

pub fn addr_text(v6: bool, addr: u128) -> String {
    if !v6 {
        let a = addr as u32;
        return format!("{}.{}.{}.{}", a >> 24, a >> 16 & 255, a >> 8 & 255, a & 255);
    }
    let hextets: Vec<String> = (0..8).map(|i| format!("{:x}", (addr >> (112 - 16 * i)) & 0xffff)).collect();
    let (mut best_start, mut best_len, mut start, mut len) = (0usize, 0usize, 0usize, 0usize);
    for (i, h) in hextets.iter().enumerate() {
        if h == "0" {
            if len == 0 {
                start = i;
            }
            len += 1;
            if len > best_len {
                best_len = len;
                best_start = start;
            }
        } else {
            len = 0;
        }
    }
    if best_len > 1 {
        let mut out: Vec<String> = hextets[..best_start].to_vec();
        out.push(String::new());
        out.extend(hextets[best_start + best_len..].iter().cloned());
        if best_start + best_len == 8 {
            out.push(String::new());
        }
        if best_start == 0 {
            out.insert(0, String::new());
        }
        return out.join(":");
    }
    hextets.join(":")
}

impl Net {
    pub fn text(&self) -> String {
        format!("{}/{}", addr_text(self.v6, self.addr), self.prefix)
    }
    fn broadcast(&self) -> u128 {
        let all = if self.v6 { u128::MAX } else { u32::MAX as u128 };
        self.addr | (!mask(self.v6, self.prefix) & all)
    }
    fn contains(&self, v6: bool, addr: u128) -> bool {
        self.v6 == v6 && addr & mask(self.v6, self.prefix) == self.addr
    }
    pub fn overlaps(&self, other: &Net) -> bool {
        other.contains(self.v6, self.addr)
            || other.contains(self.v6, self.broadcast())
            || self.contains(other.v6, other.addr)
            || self.contains(other.v6, other.broadcast())
    }
    pub fn num_addresses_gt1(&self) -> bool {
        self.prefix < bits(self.v6)
    }
}

fn in_net(addr: u128, net: u128, prefix: u32, bits: u32) -> bool {
    let shift = bits - prefix;
    if shift >= 128 {
        return true;
    }
    (addr >> shift) == (net >> shift)
}

fn v4_private(a: u32) -> bool {
    const NETS: [(u32, u32); 14] = [
        (0x00000000, 8),
        (0x0a000000, 8),
        (0x7f000000, 8),
        (0xa9fe0000, 16),
        (0xac100000, 12),
        (0xc0000000, 24),
        (0xc00000aa, 31),
        (0xc0000200, 24),
        (0xc0a80000, 16),
        (0xc6120000, 15),
        (0xc6336400, 24),
        (0xcb007100, 24),
        (0xf0000000, 4),
        (0xffffffff, 32),
    ];
    let inside = |(net, prefix): (u32, u32)| in_net(a as u128, net as u128, prefix, 32);
    NETS.iter().any(|&n| inside(n)) && ![(0xc0000009u32, 32u32), (0xc000000a, 32)].iter().any(|&n| inside(n))
}

fn v4_global(a: u32) -> bool {
    !in_net(a as u128, 0x64400000, 10, 32) && !v4_private(a)
}

fn v6_global(a: u128) -> bool {
    if a >> 32 == 0xffff {
        return v4_global(a as u32);
    }
    const NETS: [(u128, u32); 10] = [
        (1, 128),
        (0, 128),
        (0xffff_0000_0000, 96),
        (0x0064_ff9b_0001_0000_0000_0000_0000_0000, 48),
        (0x0100_0000_0000_0000_0000_0000_0000_0000, 64),
        (0x2001_0000_0000_0000_0000_0000_0000_0000, 23),
        (0x2001_0db8_0000_0000_0000_0000_0000_0000, 32),
        (0x2002_0000_0000_0000_0000_0000_0000_0000, 16),
        (0xfc00_0000_0000_0000_0000_0000_0000_0000, 7),
        (0xfe80_0000_0000_0000_0000_0000_0000_0000, 10),
    ];
    const EXCEPT: [(u128, u32); 6] = [
        (0x2001_0001_0000_0000_0000_0000_0000_0001, 128),
        (0x2001_0001_0000_0000_0000_0000_0000_0002, 128),
        (0x2001_0003_0000_0000_0000_0000_0000_0000, 32),
        (0x2001_0004_0112_0000_0000_0000_0000_0000, 48),
        (0x2001_0020_0000_0000_0000_0000_0000_0000, 28),
        (0x2001_0030_0000_0000_0000_0000_0000_0000, 28),
    ];
    let inside = |&(net, prefix): &(u128, u32)| in_net(a, net, prefix, 128);
    !(NETS.iter().any(inside) && !EXCEPT.iter().any(inside))
}

/// 是否为公网地址；不是 IP 地址时为 None（含 IPv6 区域写法，区域不影响结果）。
pub fn ip_global(text: &str) -> Option<bool> {
    if let Some(v4) = parse_v4(text) {
        return Some(v4_global(v4));
    }
    let addr = match text.split_once('%') {
        Some((a, s)) if !s.is_empty() && !s.contains('%') => a,
        Some(_) => return None,
        None => text,
    };
    parse_v6(addr).map(v6_global)
}

/// 统一登记地址与订阅中的 IPv6 写法和域名大小写。
pub fn address_key(address: &str) -> String {
    let address = address.trim_matches(|c| c == '[' || c == ']');
    match address.parse::<std::net::IpAddr>() {
        Ok(ip) => ip.to_string(),
        Err(_) => address.trim_end_matches('.').to_lowercase(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn like_python() {
        assert_eq!(network("10.10.0.0/16").unwrap().text(), "10.10.0.0/16");
        assert_eq!(network("1.2.3.4/255.255.0.0").unwrap().text(), "1.2.0.0/16");
        assert_eq!(network("1.2.3.4/0.0.255.255").unwrap().text(), "1.2.0.0/16");
        assert_eq!(network("1.2.3.4").unwrap().text(), "1.2.3.4/32");
        assert_eq!(network("1.2.3.4/0").unwrap().text(), "0.0.0.0/0");
        assert!(network("01.2.3.4/8").is_none());
        assert!(network("1.2.3.4/33").is_none());
        assert_eq!(network("fd7a:115c:a1e0::/48").unwrap().text(), "fd7a:115c:a1e0::/48");
        assert_eq!(network("::ffff:1.2.3.4").unwrap().text(), "::ffff:102:304/128");
        assert_eq!(network("1:0:0:2:0:0:0:3/128").unwrap().text(), "1:0:0:2::3/128");
        assert_eq!(network("::/0").unwrap().text(), "::/0");
        assert_eq!(network("1:2:3:4:5:6:7::").unwrap().text(), "1:2:3:4:5:6:7:0/128");
        assert!(network("1::2::3").is_none());
        let a = network("192.168.0.0/16").unwrap();
        assert!(a.overlaps(&network("192.168.1.0/24").unwrap()));
        assert!(!a.overlaps(&network("10.0.0.0/8").unwrap()));
        assert!(!a.overlaps(&network("::/0").unwrap()));
    }
}
