//! 执行扩展文件之前的校验与哈希缓存。
//!
//! 依次要求：名字合法且有登记；路径固定为 `<扩展目录>/hb-x-<名字>`；目录和文件都不是符号链接、文件是普通文件；
//! 属主是允许的用户且组和其他人不可写；从打开的描述符算出的 SHA-256 在**当前**登记里。
//! 缓存只记“文件标识 → SHA-256”，是否允许执行每次都与当前登记比对，删掉登记立即生效。

use std::collections::BTreeMap;
use std::fs::File;
use std::io::{self, Read};
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

use sha2::{Digest, Sha256};

use crate::registry::Entry;
use crate::{PREFIX, valid_ext_name};

/// 在哪里找扩展、接受谁的文件。
#[derive(Clone, Debug)]
pub struct Place {
    pub dir: PathBuf,
    /// 允许的属主。
    pub owners: Vec<u32>,
    /// 缓存目录（`<状态目录>/ext`）；以 root 使用登录用户的扩展时为 None，不读也不写缓存。
    pub cache: Option<PathBuf>,
}

/// 文件标识：设备号、inode、大小、mtime、ctime（纳秒）。
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct FileId {
    dev: u64,
    ino: u64,
    size: u64,
    mtime: i128,
    ctime: i128,
}

impl FileId {
    pub fn of(m: &std::fs::Metadata) -> FileId {
        let ns = |s: i64, n: i64| i128::from(s) * 1_000_000_000 + i128::from(n);
        FileId { dev: m.dev(), ino: m.ino(), size: m.size(), mtime: ns(m.mtime(), m.mtime_nsec()), ctime: ns(m.ctime(), m.ctime_nsec()) }
    }

    fn key(&self) -> String {
        format!("{}:{}:{}:{}:{}", self.dev, self.ino, self.size, self.mtime, self.ctime)
    }
}

/// 通过校验、可以执行的文件。
#[derive(Debug)]
pub struct Verified {
    pub name: String,
    pub path: PathBuf,
    pub file: File,
    pub id: FileId,
    pub sha256: String,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Refused {
    /// 没有安装。
    Missing,
    /// 校验不通过的原因。
    Invalid(String),
}

impl std::fmt::Display for Refused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Refused::Missing => f.write_str("本机没有安装"),
            Refused::Invalid(why) => f.write_str(why),
        }
    }
}

fn invalid<T>(why: impl Into<String>) -> Result<T, Refused> {
    Err(Refused::Invalid(why.into()))
}

fn open_at(dir: i32, path: &Path, flags: i32) -> io::Result<File> {
    let c = std::ffi::CString::new(path.as_os_str().as_bytes())?;
    let fd = unsafe { libc::openat(dir, c.as_ptr(), flags | libc::O_RDONLY | libc::O_CLOEXEC | libc::O_NOFOLLOW) };
    if fd < 0 { Err(io::Error::last_os_error()) } else { Ok(unsafe { File::from_raw_fd(fd) }) }
}

/// 属主与权限：属主在 owners 里，组和其他人不可写。
pub fn check_owner(m: &std::fs::Metadata, owners: &[u32], what: &str) -> Result<(), String> {
    if !owners.contains(&m.uid()) {
        return Err(format!("{what}的属主（uid {}）不是允许的用户", m.uid()));
    }
    if m.mode() & 0o022 != 0 {
        return Err(format!("{what}可被组或其他人写入（权限 {:o}）", m.mode() & 0o7777));
    }
    Ok(())
}

/// 打开扩展目录并核对，之后的文件都相对这个描述符打开，不受路径被替换的影响。
fn open_dir(place: &Place) -> Result<File, Refused> {
    let dir = match open_at(libc::AT_FDCWD, &place.dir, libc::O_DIRECTORY) {
        Ok(dir) => dir,
        Err(e) if e.raw_os_error() == Some(libc::ENOENT) => return Err(Refused::Missing),
        Err(_) if std::fs::symlink_metadata(&place.dir).is_ok_and(|m| m.is_symlink()) => return invalid(format!("扩展目录 {} 是符号链接", place.dir.display())),
        Err(e) => return invalid(format!("无法打开扩展目录 {}：{e}", place.dir.display())),
    };
    let meta = dir.metadata().map_err(|e| Refused::Invalid(e.to_string()))?;
    check_owner(&meta, &place.owners, "扩展目录").map_err(Refused::Invalid)?;
    Ok(dir)
}

/// 打开扩展目录里的一个普通文件并核对属主与权限。
fn open_file(place: &Place, name: &str) -> Result<(File, std::fs::Metadata), Refused> {
    let dir = open_dir(place)?;
    // O_NONBLOCK：名字指向管道时不会卡住，随后按“不是普通文件”拒绝。
    let file = match open_at(dir.as_raw_fd(), Path::new(name), libc::O_NONBLOCK) {
        Ok(file) => file,
        Err(e) if e.raw_os_error() == Some(libc::ENOENT) => return Err(Refused::Missing),
        Err(e) if e.raw_os_error() == Some(libc::ELOOP) => return invalid(format!("{name} 是符号链接")),
        Err(e) => return invalid(format!("无法打开 {name}：{e}")),
    };
    let meta = file.metadata().map_err(|e| Refused::Invalid(e.to_string()))?;
    if !meta.is_file() {
        return invalid(format!("{name} 不是普通文件"));
    }
    check_owner(&meta, &place.owners, name).map_err(Refused::Invalid)?;
    Ok((file, meta))
}

/// 读取扩展目录里的 `registry.toml`；没有时返回 None。
pub fn read_registry(place: &Place) -> Result<Option<String>, String> {
    match open_file(place, "registry.toml") {
        Ok((mut file, _)) => {
            let mut text = String::new();
            file.read_to_string(&mut text).map_err(|e| format!("无法读取 registry.toml：{e}"))?;
            Ok(Some(text))
        }
        Err(Refused::Missing) => Ok(None),
        Err(Refused::Invalid(why)) => Err(why),
    }
}

/// 按登记打开并校验扩展文件。
pub fn open(place: &Place, entry: &Entry) -> Result<Verified, Refused> {
    if !valid_ext_name(&entry.name) {
        return invalid(format!("扩展名 {:?} 无效", entry.name));
    }
    if !entry.error.is_empty() {
        return invalid(entry.error.clone());
    }
    let file_name = format!("{PREFIX}{}", entry.name);
    let (file, meta) = open_file(place, &file_name)?;
    if meta.mode() & 0o111 == 0 {
        return invalid(format!("{file_name} 没有执行权限"));
    }
    let id = FileId::of(&meta);
    let sha256 = match place.cache.as_deref().and_then(|dir| cached(dir, &id)) {
        Some(hash) => hash,
        None => {
            let hash = hash(&file).map_err(|e| Refused::Invalid(format!("无法读取 {file_name}：{e}")))?;
            let after = file.metadata().map_err(|e| Refused::Invalid(e.to_string()))?;
            if FileId::of(&after) != id {
                return invalid(format!("{file_name} 在校验期间被改动"));
            }
            if let Some(dir) = &place.cache {
                store(dir, &id, &hash);
            }
            hash
        }
    };
    if !entry.sha256.contains(&sha256) {
        return invalid(format!("{file_name} 的 SHA-256 与登记不符（实际 {}…）", &sha256[..12]));
    }
    Ok(Verified { name: entry.name.clone(), path: place.dir.join(file_name), file, id, sha256 })
}

/// 扩展目录里的全部 `hb-x-*` 文件名（不含前缀），供自检列出未登记的文件。
pub fn installed(place: &Place) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(&place.dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| e.file_name().to_string_lossy().strip_prefix(PREFIX).map(str::to_string))
        .collect();
    names.sort();
    names
}

fn hash(file: &File) -> io::Result<String> {
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 1 << 20];
    let mut at = 0u64;
    loop {
        // 按偏移读取，不移动描述符的位置（执行时用的是同一个描述符）。
        let n = std::os::unix::fs::FileExt::read_at(file, &mut buf, at)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
        at += n as u64;
    }
    Ok(hex(&hasher.finalize()))
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// 一段内容的 SHA-256（十六进制）。
pub fn sha256(data: &[u8]) -> String {
    hex(&Sha256::digest(data))
}

const MAX_CACHED: usize = 64;

fn read_cache(dir: &Path) -> BTreeMap<String, String> {
    std::fs::read(dir.join("hashes.json")).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default()
}

fn cached(dir: &Path, id: &FileId) -> Option<String> {
    read_cache(dir).remove(&id.key()).filter(|h| h.len() == 64 && h.bytes().all(|c| c.is_ascii_hexdigit()))
}

/// 写缓存失败不影响执行，下次重算。
fn store(dir: &Path, id: &FileId, hash: &str) {
    // 刚改动过的文件不缓存：时间戳精度有限，紧接着的第二次改动可能得到相同的标识。
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos() as i128).unwrap_or(0);
    if now - id.ctime < 1_000_000_000 {
        return;
    }
    let mut all = read_cache(dir);
    if all.len() >= MAX_CACHED {
        all.clear();
    }
    all.insert(id.key(), hash.to_string());
    if let Ok(text) = serde_json::to_vec(&all) {
        let _ = write_private(&dir.join("hashes.json"), &text);
    }
}

/// 原子写入只有本用户可读写的文件，按需建目录。
pub fn write_private(path: &Path, data: &[u8]) -> io::Result<()> {
    use std::io::Write;
    use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
    let dir = path.parent().unwrap_or(Path::new("."));
    std::fs::DirBuilder::new().recursive(true).mode(0o700).create(dir)?;
    static SEQ: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
    let seq = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let tmp = dir.join(format!(".{}.{}.{seq}", path.file_name().unwrap_or_default().to_string_lossy(), std::process::id()));
    let done = (|| {
        let mut file = std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(&tmp)?;
        file.write_all(data)?;
        std::fs::rename(&tmp, path)
    })();
    if done.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    done
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    struct Dir(PathBuf);
    impl Drop for Dir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn setup(tag: &str) -> (Dir, Place, Entry) {
        let root = std::env::temp_dir().join(format!("hf-ext-sdk-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let dir = root.join("ext");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755)).unwrap();
        std::fs::write(dir.join("hb-x-hello"), "内容").unwrap();
        std::fs::set_permissions(dir.join("hb-x-hello"), std::fs::Permissions::from_mode(0o755)).unwrap();
        let place = Place { dir, owners: vec![unsafe { libc::getuid() }], cache: Some(root.join("state")) };
        let entry = Entry { name: "hello".into(), sha256: vec![sha256("内容".as_bytes())], ..Default::default() };
        (Dir(root), place, entry)
    }

    fn why(r: Result<Verified, Refused>) -> String {
        r.unwrap_err().to_string()
    }

    #[test]
    fn accepts_registered_and_refuses_the_rest() {
        let (_root, place, entry) = setup("verify");
        assert_eq!(open(&place, &entry).unwrap().sha256, entry.sha256[0]);
        assert!(why(open(&place, &Entry { sha256: vec!["0".repeat(64)], ..entry.clone() })).contains("与登记不符"));
        assert!(why(open(&place, &Entry { name: "../hello".into(), ..entry.clone() })).contains("无效"));
        assert_eq!(open(&place, &Entry { name: "other".into(), ..entry.clone() }).unwrap_err(), Refused::Missing);
        let strangers = Place { owners: vec![unsafe { libc::getuid() } + 1], ..place.clone() };
        assert!(why(open(&strangers, &entry)).contains("属主"));

        let file = place.dir.join("hb-x-hello");
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o775)).unwrap();
        assert!(why(open(&place, &entry)).contains("可被组或其他人写入"));
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert!(why(open(&place, &entry)).contains("没有执行权限"));
        std::fs::rename(&file, place.dir.join("real")).unwrap();
        std::os::unix::fs::symlink("real", &file).unwrap();
        assert!(why(open(&place, &entry)).contains("符号链接"));
    }

    #[test]
    fn symlinked_directory_is_refused() {
        let (root, place, entry) = setup("dirlink");
        let link = root.0.join("link");
        std::os::unix::fs::symlink(&place.dir, &link).unwrap();
        assert!(why(open(&Place { dir: link, ..place }, &entry)).contains("符号链接"));
    }

    #[test]
    fn cache_never_decides_alone() {
        let (_root, place, entry) = setup("cache");
        let cache = place.cache.clone().unwrap();
        let id = FileId::of(&std::fs::metadata(place.dir.join("hb-x-hello")).unwrap());
        // 缓存命中也要与当前登记比对。
        write_private(&cache.join("hashes.json"), serde_json::to_string(&BTreeMap::from([(id.key(), entry.sha256[0].clone())])).unwrap().as_bytes()).unwrap();
        assert!(open(&place, &entry).is_ok());
        assert!(open(&place, &Entry { sha256: vec!["1".repeat(64)], ..entry.clone() }).is_err());
        std::fs::write(place.dir.join("hb-x-hello"), "别的内容").unwrap();
        assert!(why(open(&place, &entry)).contains("与登记不符"));
    }
}
