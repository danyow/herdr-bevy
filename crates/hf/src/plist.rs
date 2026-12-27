//! 读 macOS 的属性列表：XML 与二进制（bplist00）两种格式都认。
//! 只用于设备端读应用的 Info.plist（找注册了订阅入口的 Clash 客户端），
//! 因此只保留字典、数组与字符串，其余类型读成 `Other`；格式不对时返回 Err。

#[derive(Clone, Debug, PartialEq)]
pub enum Plist {
    Dict(Vec<(String, Plist)>),
    Array(Vec<Plist>),
    Str(String),
    Other,
}

impl Plist {
    pub fn get(&self, key: &str) -> Option<&Plist> {
        match self {
            Plist::Dict(items) => items.iter().rev().find(|(k, _)| k == key).map(|(_, v)| v),
            _ => None,
        }
    }
}

pub fn parse(data: &[u8]) -> Result<Plist, ()> {
    if data.starts_with(b"bplist00") {
        return binary(data);
    }
    let text = std::str::from_utf8(data).map_err(|_| ())?;
    xml(text)
}

// ---- XML ----

enum Tok<'a> {
    Open(&'a str),
    Close(&'a str),
    Empty(&'a str),
    Text(&'a str),
}

fn tokens(text: &str) -> Result<Vec<Tok<'_>>, ()> {
    let mut out = Vec::new();
    let mut rest = text;
    while !rest.is_empty() {
        if let Some(after) = rest.strip_prefix("<!--") {
            let end = after.find("-->").ok_or(())?;
            rest = &after[end + 3..];
        } else if rest.starts_with("<?") || rest.starts_with("<!") {
            let end = rest.find('>').ok_or(())?;
            rest = &rest[end + 1..];
        } else if let Some(after) = rest.strip_prefix('<') {
            let end = after.find('>').ok_or(())?;
            let tag = after[..end].trim();
            rest = &after[end + 1..];
            if let Some(name) = tag.strip_prefix('/') {
                out.push(Tok::Close(name.trim()));
            } else if let Some(body) = tag.strip_suffix('/') {
                out.push(Tok::Empty(body.split_whitespace().next().unwrap_or("")));
            } else {
                out.push(Tok::Open(tag.split_whitespace().next().unwrap_or("")));
            }
        } else {
            let end = rest.find('<').unwrap_or(rest.len());
            out.push(Tok::Text(&rest[..end]));
            rest = &rest[end..];
        }
    }
    Ok(out)
}

fn unescape(text: &str) -> Result<String, ()> {
    let mut out = String::new();
    let mut rest = text;
    while let Some(i) = rest.find('&') {
        out.push_str(&rest[..i]);
        let end = rest[i..].find(';').ok_or(())? + i;
        let entity = &rest[i + 1..end];
        let c = match entity {
            "lt" => '<',
            "gt" => '>',
            "amp" => '&',
            "quot" => '"',
            "apos" => '\'',
            _ => {
                let code = if let Some(h) = entity.strip_prefix("#x").or_else(|| entity.strip_prefix("#X")) {
                    u32::from_str_radix(h, 16).map_err(|_| ())?
                } else if let Some(d) = entity.strip_prefix('#') {
                    d.parse().map_err(|_| ())?
                } else {
                    return Err(());
                };
                char::from_u32(code).ok_or(())?
            }
        };
        out.push(c);
        rest = &rest[end + 1..];
    }
    out.push_str(rest);
    Ok(out)
}

struct XmlReader<'a> {
    toks: Vec<Tok<'a>>,
    pos: usize,
}

impl<'a> XmlReader<'a> {
    /// 跳过元素之间的空白文本。
    fn next(&mut self) -> Option<&Tok<'a>> {
        while let Some(Tok::Text(t)) = self.toks.get(self.pos) {
            if !t.trim().is_empty() {
                break;
            }
            self.pos += 1;
        }
        let tok = self.toks.get(self.pos);
        self.pos += 1;
        tok
    }

    /// 读到 </name> 为止的文本。
    fn text_until(&mut self, name: &str) -> Result<String, ()> {
        let mut text = String::new();
        loop {
            match self.toks.get(self.pos) {
                Some(Tok::Text(t)) => text.push_str(t),
                Some(Tok::Close(n)) if *n == name => {
                    self.pos += 1;
                    return unescape(&text);
                }
                _ => return Err(()),
            }
            self.pos += 1;
        }
    }

    fn value(&mut self, depth: usize) -> Result<Plist, ()> {
        if depth > 200 {
            return Err(());
        }
        let (name, empty) = match self.next() {
            Some(Tok::Open(n)) => (*n, false),
            Some(Tok::Empty(n)) => (*n, true),
            _ => return Err(()),
        };
        match (name, empty) {
            ("dict", true) => Ok(Plist::Dict(Vec::new())),
            ("array", true) => Ok(Plist::Array(Vec::new())),
            ("string", true) => Ok(Plist::Str(String::new())),
            ("true" | "false", true) => Ok(Plist::Other),
            ("dict", false) => {
                let mut items = Vec::new();
                loop {
                    match self.next() {
                        Some(Tok::Close("dict")) => return Ok(Plist::Dict(items)),
                        Some(Tok::Open("key")) => {
                            let key = self.text_until("key")?;
                            items.push((key, self.value(depth + 1)?));
                        }
                        Some(Tok::Empty("key")) => items.push((String::new(), self.value(depth + 1)?)),
                        _ => return Err(()),
                    }
                }
            }
            ("array", false) => {
                let mut items = Vec::new();
                loop {
                    let save = self.pos;
                    if let Some(Tok::Close("array")) = self.next() {
                        return Ok(Plist::Array(items));
                    }
                    self.pos = save;
                    items.push(self.value(depth + 1)?);
                }
            }
            ("string", false) => Ok(Plist::Str(self.text_until("string")?)),
            ("integer" | "real" | "date" | "data" | "true" | "false", false) => {
                self.text_until(name)?;
                Ok(Plist::Other)
            }
            _ => Err(()),
        }
    }
}

fn xml(text: &str) -> Result<Plist, ()> {
    let mut r = XmlReader { toks: tokens(text)?, pos: 0 };
    match r.next() {
        Some(Tok::Open("plist")) => {}
        _ => return Err(()),
    }
    let value = r.value(0)?;
    match r.next() {
        Some(Tok::Close("plist")) => Ok(value),
        _ => Err(()),
    }
}

// ---- 二进制 ----

struct Bin<'a> {
    data: &'a [u8],
    offsets: Vec<usize>,
    ref_size: usize,
}

fn uint(bytes: &[u8]) -> usize {
    bytes.iter().fold(0usize, |acc, &b| acc.wrapping_shl(8) | b as usize)
}

impl Bin<'_> {
    fn slice(&self, start: usize, len: usize) -> Result<&[u8], ()> {
        self.data.get(start..start.checked_add(len).ok_or(())?).ok_or(())
    }

    /// 对象的长度：低 4 位为 0xF 时后面跟一个整数对象。返回（长度，内容起点）。
    fn length(&self, at: usize, low: u8) -> Result<(usize, usize), ()> {
        if low != 0xF {
            return Ok((low as usize, at + 1));
        }
        let marker = *self.data.get(at + 1).ok_or(())?;
        if marker >> 4 != 0x1 {
            return Err(());
        }
        let size = 1usize << (marker & 0xF);
        Ok((uint(self.slice(at + 2, size)?), at + 2 + size))
    }

    fn object(&self, index: usize, depth: usize) -> Result<Plist, ()> {
        if depth > 200 {
            return Err(());
        }
        let at = *self.offsets.get(index).ok_or(())?;
        let marker = *self.data.get(at).ok_or(())?;
        let (high, low) = (marker >> 4, marker & 0xF);
        match high {
            0x0..=0x4 | 0x8 => Ok(Plist::Other),
            0x5 => {
                let (n, start) = self.length(at, low)?;
                Ok(Plist::Str(self.slice(start, n)?.iter().map(|&b| b as char).collect()))
            }
            0x6 => {
                let (n, start) = self.length(at, low)?;
                let bytes = self.slice(start, n.checked_mul(2).ok_or(())?)?;
                let units: Vec<u16> = bytes.chunks(2).map(|c| u16::from_be_bytes([c[0], c[1]])).collect();
                Ok(Plist::Str(String::from_utf16(&units).map_err(|_| ())?))
            }
            0xA | 0xC => {
                let (n, start) = self.length(at, low)?;
                let refs = self.slice(start, n.checked_mul(self.ref_size).ok_or(())?)?;
                let items = refs.chunks(self.ref_size).map(|r| self.object(uint(r), depth + 1)).collect::<Result<_, _>>()?;
                Ok(Plist::Array(items))
            }
            0xD => {
                let (n, start) = self.length(at, low)?;
                let refs = self.slice(start, n.checked_mul(2 * self.ref_size).ok_or(())?)?;
                let (keys, values) = refs.split_at(n * self.ref_size);
                let mut items = Vec::new();
                for (k, v) in keys.chunks(self.ref_size).zip(values.chunks(self.ref_size)) {
                    let Plist::Str(key) = self.object(uint(k), depth + 1)? else { return Err(()) };
                    items.push((key, self.object(uint(v), depth + 1)?));
                }
                Ok(Plist::Dict(items))
            }
            _ => Err(()),
        }
    }
}

fn binary(data: &[u8]) -> Result<Plist, ()> {
    if data.len() < 8 + 32 {
        return Err(());
    }
    let trailer = &data[data.len() - 32..];
    let offset_size = trailer[6] as usize;
    let ref_size = trailer[7] as usize;
    let count = uint(&trailer[8..16]);
    let top = uint(&trailer[16..24]);
    let table = uint(&trailer[24..32]);
    if !(1..=8).contains(&offset_size) || !(1..=8).contains(&ref_size) || count > data.len() {
        return Err(());
    }
    let raw = data.get(table..table.checked_add(count * offset_size).ok_or(())?).ok_or(())?;
    let offsets = raw.chunks(offset_size).map(uint).collect();
    Bin { data, offsets, ref_size }.object(top, 0)
}

#[cfg(test)]
mod tests {
    use super::*;

    const XML: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
	<key>CFBundleName</key><string>Clash Verge &amp; Co</string>
	<key>LSRequiresIPhoneOS</key><false/>
	<key>Count</key><integer>3</integer>
	<!-- 注释 -->
	<key>CFBundleURLTypes</key>
	<array>
		<dict>
			<key>CFBundleURLName</key><string>x</string>
			<key>CFBundleURLSchemes</key>
			<array><string>clash</string><string/></array>
		</dict>
	</array>
</dict>
</plist>
"#;

    #[test]
    fn xml_subset() {
        let p = parse(XML.as_bytes()).unwrap();
        assert_eq!(p.get("CFBundleName"), Some(&Plist::Str("Clash Verge & Co".into())));
        let Some(Plist::Array(types)) = p.get("CFBundleURLTypes") else { panic!() };
        assert_eq!(types[0].get("CFBundleURLSchemes"), Some(&Plist::Array(vec![Plist::Str("clash".into()), Plist::Str(String::new())])));
        assert!(parse(b"<plist><dict><key>a</key></dict></plist>").is_err());
        assert!(parse(b"not a plist").is_err());
    }

    #[test]
    fn binary_subset() {
        // plistlib.dumps({'CFBundleURLTypes': [{'CFBundleURLSchemes': ['flclash', 'é']}]}, fmt=FMT_BINARY)
        let mut data = b"bplist00".to_vec();
        let mut offsets = Vec::new();
        let mut push = |data: &mut Vec<u8>, bytes: &[u8]| {
            offsets.push(data.len() as u8);
            data.extend_from_slice(bytes);
        };
        push(&mut data, &[0xD1, 1, 2]); // 0: {1: 2}
        push(&mut data, &[0x5F, 0x10, 16]); // 1: 'CFBundleURLTypes'
        data.extend_from_slice(b"CFBundleURLTypes");
        push(&mut data, &[0xA1, 3]); // 2: [3]
        push(&mut data, &[0xD1, 4, 5]); // 3: {4: 5}
        push(&mut data, &[0x5F, 0x10, 18]); // 4: 'CFBundleURLSchemes'
        data.extend_from_slice(b"CFBundleURLSchemes");
        push(&mut data, &[0xA2, 6, 7]); // 5: [6, 7]
        push(&mut data, &[0x57]); // 6: 'flclash'
        data.extend_from_slice(b"flclash");
        push(&mut data, &[0x61, 0x00, 0xE9]); // 7: 'é'（UTF-16）
        let table = data.len();
        data.extend_from_slice(&offsets);
        let mut trailer = vec![0u8; 6];
        trailer.extend_from_slice(&[1, 1]);
        trailer.extend_from_slice(&(offsets.len() as u64).to_be_bytes());
        trailer.extend_from_slice(&0u64.to_be_bytes());
        trailer.extend_from_slice(&(table as u64).to_be_bytes());
        data.extend_from_slice(&trailer);
        let p = parse(&data).unwrap();
        let Some(Plist::Array(types)) = p.get("CFBundleURLTypes") else { panic!("{p:?}") };
        assert_eq!(types[0].get("CFBundleURLSchemes"), Some(&Plist::Array(vec![Plist::Str("flclash".into()), Plist::Str("é".into())])));
        data.truncate(data.len() - 1);
        assert!(parse(&data).is_err());
    }
}
