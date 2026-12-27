//! 与 `std::fs` 的同名函数相同，只是看不到 [`attach`](crate::attach) 附加的登记段与文件。
//! 用例自己读沙盒文件时用；没有附加扩展时与 `std::fs` 完全一样。

use std::fs::DirEntry;
use std::io;
use std::path::Path;

use crate::attach::attached;

pub fn read(path: impl AsRef<Path>) -> io::Result<Vec<u8>> {
    let path = path.as_ref();
    let data = std::fs::read(path)?;
    Ok(match attached().filter(|_| path.ends_with("fleet.toml")) {
        Some(ext) => ext.strip_bytes(data),
        None => data,
    })
}

pub fn read_to_string(path: impl AsRef<Path>) -> io::Result<String> {
    String::from_utf8(read(path)?).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
}

/// 附加时多出来的文件与只装着这些文件的目录都略去。
pub fn read_dir(path: impl AsRef<Path>) -> io::Result<impl Iterator<Item = io::Result<DirEntry>>> {
    Ok(std::fs::read_dir(path)?.filter(|e| !e.as_ref().is_ok_and(|e| hidden(&e.path()))))
}

fn hidden(path: &Path) -> bool {
    let Some(ext) = attached() else { return false };
    if ext.hides(path) {
        return true;
    }
    if !path.ends_with("fleet/roles.d") && !path.ends_with("state/ext") {
        return false;
    }
    std::fs::read_dir(path).is_ok_and(|mut list| list.all(|e| e.is_ok_and(|e| ext.hides(&e.path()))))
}
