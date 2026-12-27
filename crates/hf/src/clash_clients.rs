//! Clash 客户端（FlClash、Clash Verge）的数据目录与已登记的订阅地址，只读。

use std::path::{Path, PathBuf};
use std::time::Duration;

fn home() -> PathBuf {
    PathBuf::from(std::env::var("HOME").unwrap_or_default())
}

/// FlClash 数据库里 profiles 表的 url（按文本读取）；数据库出错时为空。
pub fn flclash_urls(database: &Path) -> Vec<String> {
    use rusqlite::{Connection, OpenFlags, types::ValueRef};
    let read = || -> rusqlite::Result<Vec<String>> {
        let conn = Connection::open_with_flags(database, OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX)?;
        conn.busy_timeout(Duration::from_millis(300))?;
        let mut stmt = conn.prepare("SELECT url FROM profiles WHERE url IS NOT NULL")?;
        let rows = stmt.query_map([], |row| {
            Ok(match row.get_ref(0)? {
                ValueRef::Text(t) => String::from_utf8_lossy(t).into_owned(),
                ValueRef::Integer(i) => i.to_string(),
                ValueRef::Real(f) => crate::pyjson::float_repr(f),
                ValueRef::Blob(b) => format!("b{:?}", String::from_utf8_lossy(b)),
                ValueRef::Null => "None".into(),
            })
        })?;
        rows.collect()
    };
    read().unwrap_or_default()
}

/// 客户端的数据目录：XDG_DATA_HOME（默认 ~/.local/share）与 ~/Library/Application Support。
pub fn data_dirs() -> (PathBuf, PathBuf) {
    let data = match std::env::var("XDG_DATA_HOME") {
        Ok(v) if !v.is_empty() => PathBuf::from(v),
        _ => home().join(".local/share"),
    };
    (data, home().join("Library/Application Support"))
}

pub const VERGE_DIR: &str = "io.github.clash-verge-rev.clash-verge-rev";

pub fn flclash_folders(data: &Path, support: &Path) -> [PathBuf; 3] {
    [support.join("com.follow.clash"), data.join("com.follow.clash"), data.join("FlClash")]
}
