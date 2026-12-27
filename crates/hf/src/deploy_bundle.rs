//! 部署包：把仓库 deploy/ 下的目录连同运行时生成的文件打成 tar.gz，
//! 再 base64 编码，经标准输入交给目标机 `base64 -d | tar -xz`。
//!
//! deploy/ 的文件编译时嵌入。包内的名称、顺序、类型和内容固定；属主取当前用户，时间取打包时刻
//! （gzip 头里也带时间，所以每次打包的字节不同）。

use std::io::Write;

use base64::Engine;

/// deploy/<目录> 下的文件：(包内路径, 内容, 可执行)；按文件名排序。
fn files(name: &str) -> Option<Vec<(&'static str, &'static [u8], bool)>> {
    macro_rules! f {
        ($path:literal, $exec:expr) => {
            ($path, include_bytes!(concat!("../../../deploy/", $path)) as &[u8], $exec)
        };
    }
    Some(match name {
        "easytier" => vec![f!("easytier/bootstrap-macos.sh", false), f!("easytier/install.sh", true)],
        "firewall" => vec![f!("firewall/firewall.sh", false)],
        "chromium" => vec![
            f!("chromium/Dockerfile", false),
            f!("chromium/claude-browser", true),
            f!("chromium/codex-browser", true),
            f!("chromium/compose.yaml", false),
            f!("chromium/desktop-display.js", false),
            f!("chromium/desktop-entry.sh", true),
            f!("chromium/desktop-sshd-run", true),
            f!("chromium/desktop-terminal-run", true),
            f!("chromium/herdr-open-browser", true),
            f!("chromium/install.sh", true),
            f!("chromium/sshd_config", false),
            f!("chromium/terminal-nginx.conf", false),
        ],
        "disk-care" => vec![f!("disk-care/clean.sh", true), f!("disk-care/install.sh", true)],
        "android" => vec![f!("android/on-demand.sh", true)],
        "clash-verge" => vec![f!("clash-verge/runtime-dir.sh", true)],
        "tailnet-derp" => vec![f!("tailnet-derp/install.sh", false)],
        _ => return None,
    })
}

/// 是不是内置的部署包。
pub fn is_builtin(name: &str) -> bool {
    files(name).is_some()
}

struct Owner {
    uid: u32,
    gid: u32,
    uname: String,
    gname: String,
}

fn owner() -> Owner {
    let (uid, gid) = unsafe { (libc::getuid(), libc::getgid()) };
    let uname = unsafe {
        let pw = libc::getpwuid(uid);
        if pw.is_null() { String::new() } else { std::ffi::CStr::from_ptr((*pw).pw_name).to_string_lossy().into_owned() }
    };
    let gname = unsafe {
        let gr = libc::getgrgid(gid);
        if gr.is_null() { String::new() } else { std::ffi::CStr::from_ptr((*gr).gr_name).to_string_lossy().into_owned() }
    };
    Owner { uid, gid, uname, gname }
}

fn field(block: &mut [u8], at: usize, len: usize, value: &[u8]) {
    let n = value.len().min(len);
    block[at..at + n].copy_from_slice(&value[..n]);
}

fn octal(block: &mut [u8], at: usize, len: usize, value: u64) {
    let text = format!("{value:0width$o}\0", width = len - 1);
    field(block, at, len, text.as_bytes());
}

/// 一个 POSIX ustar 头（tarfile 的 USTAR/PAX 头部，名称都短于 100 字节）。
fn header(name: &str, size: u64, mode: u32, dir: bool, mtime: u64, who: &Owner) -> [u8; 512] {
    let mut b = [0u8; 512];
    field(&mut b, 0, 100, name.as_bytes());
    octal(&mut b, 100, 8, mode as u64);
    octal(&mut b, 108, 8, who.uid as u64);
    octal(&mut b, 116, 8, who.gid as u64);
    octal(&mut b, 124, 12, size);
    octal(&mut b, 136, 12, mtime);
    b[156] = if dir { b'5' } else { b'0' };
    field(&mut b, 257, 8, b"ustar\x0000");
    field(&mut b, 265, 32, who.uname.as_bytes());
    field(&mut b, 297, 32, who.gname.as_bytes());
    octal(&mut b, 329, 8, 0);
    octal(&mut b, 337, 8, 0);
    b[148..156].copy_from_slice(b"        ");
    let sum: u32 = b.iter().map(|&c| c as u32).sum();
    field(&mut b, 148, 8, format!("{sum:06o}\0 ").as_bytes());
    b
}

/// deploy_bundle(*names, extra=…)：extra 是（包内路径, 内容, 权限），追加在目录之后。
pub fn bundle(names: &[&str], extra: &[(String, Vec<u8>, u32)]) -> Result<String, String> {
    let who = owner();
    let mtime = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
    let mut tar: Vec<u8> = Vec::new();
    let add = |tar: &mut Vec<u8>, name: &str, data: &[u8], mode: u32, dir: bool, who: &Owner, mtime: u64| {
        tar.extend_from_slice(&header(name, data.len() as u64, mode, dir, mtime, who));
        tar.extend_from_slice(data);
        let pad = (512 - data.len() % 512) % 512;
        tar.extend(std::iter::repeat_n(0u8, pad));
    };
    for name in names {
        let Some(entries) = files(name) else {
            // 内置表里没有的，向声明了它的扩展要；条目已核对过，头部在这里重新生成。
            let entries = crate::ext::bundle(name).unwrap_or_else(|| Err(format!("找不到部署文件 deploy/{name}")))?;
            if !entries.iter().any(|e| e.dir && e.path == format!("{name}/")) {
                add(&mut tar, &format!("{name}/"), &[], 0o755, true, &who, mtime);
            }
            for e in entries {
                add(&mut tar, &e.path, &e.data, if e.dir || e.exec { 0o755 } else { 0o644 }, e.dir, &who, mtime);
            }
            continue;
        };
        add(&mut tar, &format!("{name}/"), &[], 0o755, true, &who, mtime);
        for (path, data, exec) in entries {
            add(&mut tar, path, data, if exec { 0o755 } else { 0o644 }, false, &who, mtime);
        }
    }
    // 附加文件的属主为 0、名称为空。
    let root = Owner { uid: 0, gid: 0, uname: String::new(), gname: String::new() };
    for (name, data, mode) in extra {
        add(&mut tar, name, data, *mode, false, &root, mtime);
    }
    tar.extend(std::iter::repeat_n(0u8, 1024));
    let record = 20 * 512;
    let pad = (record - tar.len() % record) % record;
    tar.extend(std::iter::repeat_n(0u8, pad));
    let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::best());
    gz.write_all(&tar).map_err(|e| e.to_string())?;
    let packed = gz.finish().map_err(|e| e.to_string())?;
    Ok(base64::engine::general_purpose::STANDARD.encode(packed))
}

/// 解包到临时目录后运行，结束时删除临时目录。
pub fn script(command: &str) -> String {
    format!("d=$(mktemp -d) || exit 1; trap 'rm -rf \"$d\"' EXIT; base64 -d | tar -xz -C \"$d\" || exit 1; {command}")
}

// ---- zip（zipfile 的读取部分：中央目录、存储与 deflate）----

fn u16_at(b: &[u8], at: usize) -> Option<usize> {
    b.get(at..at + 2).map(|s| u16::from_le_bytes([s[0], s[1]]) as usize)
}

fn u32_at(b: &[u8], at: usize) -> Option<usize> {
    b.get(at..at + 4).map(|s| u32::from_le_bytes([s[0], s[1], s[2], s[3]]) as usize)
}

/// zip 的成员：（名称, 压缩方式, 压缩后大小, 本地头偏移），按中央目录顺序。
pub fn zip_names(data: &[u8]) -> Result<Vec<(String, usize, usize, usize)>, String> {
    let bad = || "File is not a zip file".to_string();
    let start = data.len().saturating_sub(22 + 65535);
    let eocd = (start..=data.len().saturating_sub(22)).rev().find(|&i| data.get(i..i + 4) == Some(b"PK\x05\x06")).ok_or_else(bad)?;
    let count = u16_at(data, eocd + 10).ok_or_else(bad)?;
    let mut at = u32_at(data, eocd + 16).ok_or_else(bad)?;
    let mut out = Vec::new();
    for _ in 0..count {
        if data.get(at..at + 4) != Some(b"PK\x01\x02") {
            return Err("Bad magic number for central directory".into());
        }
        let method = u16_at(data, at + 10).ok_or_else(bad)?;
        let size = u32_at(data, at + 20).ok_or_else(bad)?;
        let (n, e, c) = (u16_at(data, at + 28).ok_or_else(bad)?, u16_at(data, at + 30).ok_or_else(bad)?, u16_at(data, at + 32).ok_or_else(bad)?);
        let offset = u32_at(data, at + 42).ok_or_else(bad)?;
        let name = data.get(at + 46..at + 46 + n).ok_or_else(bad)?;
        out.push((String::from_utf8_lossy(name).into_owned(), method, size, offset));
        at += 46 + n + e + c;
    }
    Ok(out)
}

/// 读出一个成员的内容。
pub fn zip_read(data: &[u8], method: usize, size: usize, offset: usize) -> Result<Vec<u8>, String> {
    if data.get(offset..offset + 4) != Some(b"PK\x03\x04") {
        return Err("Bad magic number for file header".into());
    }
    let (n, e) = (u16_at(data, offset + 26).unwrap_or(0), u16_at(data, offset + 28).unwrap_or(0));
    let begin = offset + 30 + n + e;
    let raw = data.get(begin..begin + size).ok_or("Truncated file header")?;
    match method {
        0 => Ok(raw.to_vec()),
        8 => {
            let mut out = Vec::new();
            let mut decoder = flate2::write::DeflateDecoder::new(&mut out);
            decoder.write_all(raw).map_err(|e| format!("Error -3 while decompressing data: {e}"))?;
            decoder.finish().map_err(|e| format!("Error -3 while decompressing data: {e}"))?;
            Ok(out)
        }
        other => Err(format!("That compression method is not supported ({other})")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 嵌入的文件清单与仓库 deploy/ 一致：按名称排序，内容相同，可执行位与检出的文件相同。
    /// `__pycache__` 已被 .gitignore 忽略，打包也跳过它，不算在内。
    #[test]
    fn embedded_lists_match_repository() {
        use std::os::unix::fs::PermissionsExt;
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../deploy");
        for name in ["chromium", "easytier", "firewall", "tailnet-derp"] {
            let mut names: Vec<String> = std::fs::read_dir(root.join(name))
                .unwrap()
                .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
                .filter(|n| n != "__pycache__")
                .map(|n| format!("{name}/{n}"))
                .collect();
            names.sort();
            let embedded = files(name).unwrap();
            assert_eq!(embedded.iter().map(|(p, _, _)| p.to_string()).collect::<Vec<_>>(), names, "{name}");
            for (path, data, exec) in embedded {
                assert_eq!(std::fs::read(root.join(path)).unwrap(), data, "{path}");
                let mode = std::fs::metadata(root.join(path)).unwrap().permissions().mode();
                assert_eq!(mode & 0o100 != 0, exec, "{path}");
            }
        }
    }
}
