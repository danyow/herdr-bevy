//! 部署包：扩展用 [`Tar`] 生成，核心用 [`read`] 核对后重新打包。

/// 部署包的大小上限（不压缩）。
pub const MAX_SIZE: usize = 32 << 20;
/// ustar 头里名称字段的长度；更长的路径直接拒绝，不截断。
pub const MAX_PATH: usize = 100;

#[derive(Clone, Debug, PartialEq)]
pub struct Entry {
    /// 以包名开头的相对路径；目录以 `/` 结尾。
    pub path: String,
    pub data: Vec<u8>,
    pub exec: bool,
    pub dir: bool,
}

/// 生成部署包。路径都相对包的根目录，写入时自动加上包名。
pub struct Tar {
    name: String,
    out: Vec<u8>,
}

fn octal(block: &mut [u8], at: usize, len: usize, value: u64) {
    let text = format!("{value:0width$o}\0", width = len - 1);
    block[at..at + len].copy_from_slice(text.as_bytes());
}

fn checksum(block: &[u8]) -> u64 {
    block.iter().enumerate().map(|(i, b)| if (148..156).contains(&i) { 32 } else { u64::from(*b) }).sum()
}

impl Tar {
    pub fn new(name: &str) -> Tar {
        let mut tar = Tar { name: name.to_string(), out: Vec::new() };
        tar.add("", &[], 0o755, b'5');
        tar
    }

    /// 加入文件；exec 决定是否可执行。路径过长时 panic：部署包的内容在编写时就确定了。
    pub fn file(mut self, path: &str, data: &[u8], exec: bool) -> Tar {
        self.add(path, data, if exec { 0o755 } else { 0o644 }, b'0');
        self
    }

    pub fn dir(mut self, path: &str) -> Tar {
        self.add(&format!("{}/", path.trim_end_matches('/')), &[], 0o755, b'5');
        self
    }

    fn add(&mut self, path: &str, data: &[u8], mode: u64, kind: u8) {
        let path = format!("{}/{path}", self.name);
        assert!(path.len() < MAX_PATH, "部署包里的路径过长：{path}");
        let mut h = [0u8; 512];
        h[..path.len()].copy_from_slice(path.as_bytes());
        octal(&mut h, 100, 8, mode);
        octal(&mut h, 108, 8, 0);
        octal(&mut h, 116, 8, 0);
        octal(&mut h, 124, 12, data.len() as u64);
        octal(&mut h, 136, 12, 0);
        h[156] = kind;
        h[257..265].copy_from_slice(b"ustar\x0000");
        let sum = checksum(&h);
        h[148..156].copy_from_slice(format!("{sum:06o}\0 ").as_bytes());
        self.out.extend_from_slice(&h);
        self.out.extend_from_slice(data);
        self.out.resize(self.out.len().next_multiple_of(512), 0);
    }

    pub fn finish(mut self) -> Vec<u8> {
        self.out.resize(self.out.len() + 1024, 0);
        self.out
    }
}

fn text(block: &[u8]) -> Result<&str, String> {
    let end = block.iter().position(|b| *b == 0).unwrap_or(block.len());
    std::str::from_utf8(&block[..end]).map_err(|_| "部署包里有不是 UTF-8 的字段".to_string())
}

fn number(block: &[u8]) -> Result<u64, String> {
    let text = text(block)?.trim();
    if text.is_empty() { Ok(0) } else { u64::from_str_radix(text, 8).map_err(|_| "部署包的头部损坏".to_string()) }
}

/// 读取并核对部署包：只接受普通文件和目录，路径必须以 `<包名>/` 开头，不得是绝对路径或含 `..`。
/// 权限只保留可执行位，其余属性都丢弃，由核心重新生成。
pub fn read(name: &str, data: &[u8]) -> Result<Vec<Entry>, String> {
    if data.len() > MAX_SIZE {
        return Err(format!("部署包超过 {} MB", MAX_SIZE >> 20));
    }
    let mut out: Vec<Entry> = Vec::new();
    let mut at = 0;
    loop {
        let Some(h) = data.get(at..at + 512) else { return Err("部署包不完整".into()) };
        if h.iter().all(|b| *b == 0) {
            break;
        }
        if number(&h[148..156])? != checksum(h) {
            return Err("部署包的头部校验和不符".into());
        }
        // 名称占满 100 字节、或用了 ustar 的前缀字段，都说明路径超过上限。
        if h[99] != 0 || h[345] != 0 {
            return Err(format!("部署包里的路径超过 {MAX_PATH} 字节：{}…", String::from_utf8_lossy(&h[..60])));
        }
        let path = text(&h[..100])?.to_string();
        let dir = match h[156] {
            b'0' | 0 => false,
            b'5' => true,
            _ => return Err(format!("部署包里的 {path} 不是普通文件或目录")),
        };
        let clean = path.trim_end_matches('/');
        let inside = clean == name && dir || clean.strip_prefix(name).is_some_and(|rest| rest.starts_with('/'));
        let safe = clean.split('/').all(|p| !p.is_empty() && p != "." && p != "..") && !clean.contains(['\n', '\\']);
        if !inside || !safe || (!dir && path.ends_with('/')) {
            return Err(format!("部署包里的路径无效：{path:?}"));
        }
        let size = usize::try_from(number(&h[124..136])?).map_err(|e| e.to_string())?;
        if dir && size != 0 {
            return Err(format!("部署包里的目录 {path} 带有内容"));
        }
        at += 512;
        let end = at.checked_add(size).filter(|e| *e <= data.len()).ok_or("部署包不完整")?;
        let path = if dir { format!("{clean}/") } else { clean.to_string() };
        if out.iter().any(|e| e.path.trim_end_matches('/') == path.trim_end_matches('/')) {
            return Err(format!("部署包里的 {path} 重复"));
        }
        out.push(Entry { path, data: data[at..end].to_vec(), exec: number(&h[100..108])? & 0o111 != 0, dir });
        at = end.next_multiple_of(512);
    }
    if !out.iter().any(|e| !e.dir) {
        return Err(format!("部署包 {name} 里没有文件"));
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trip() {
        let tar = Tar::new("hello").file("install.sh", b"echo", true).dir("etc").file("etc/a.conf", b"", false).finish();
        let got = read("hello", &tar).unwrap();
        let brief: Vec<(&str, bool, bool)> = got.iter().map(|e| (e.path.as_str(), e.dir, e.exec)).collect();
        assert_eq!(brief, [("hello/", true, true), ("hello/install.sh", false, true), ("hello/etc/", true, true), ("hello/etc/a.conf", false, false)]);
        assert_eq!(got[1].data, b"echo");
    }

    #[test]
    fn refuses_unsafe_entries() {
        assert!(read("other", &Tar::new("hello").file("a", b"x", false).finish()).unwrap_err().contains("路径无效"));
        assert!(read("hello", &Tar::new("hello").file("../a", b"x", false).finish()).unwrap_err().contains("路径无效"));
        assert!(read("hello", &Tar::new("hello").finish()).unwrap_err().contains("没有文件"));
        assert!(read("hello", &Tar::new("hello").file("a", b"x", false).finish()[..700]).unwrap_err().contains("不完整"));
        // 符号链接与绝对路径：改头部后重算校验和。
        let patch = |f: &dyn Fn(&mut [u8])| {
            let mut tar = Tar::new("hello").file("a", b"x", false).finish();
            f(&mut tar[512..1024]);
            let sum = checksum(&tar[512..1024]);
            tar[512 + 148..512 + 156].copy_from_slice(format!("{sum:06o}\0 ").as_bytes());
            read("hello", &tar).unwrap_err()
        };
        assert!(patch(&|h| h[156] = b'2').contains("不是普通文件"));
        assert!(patch(&|h| h[..100].copy_from_slice(&[b"/etc/x".as_slice(), &[0; 94]].concat())).contains("路径无效"));
        assert!(patch(&|h| h[..100].fill(b'a')).contains("超过 100 字节"));
    }
}
