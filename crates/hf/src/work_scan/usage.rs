//! 文件占用仅用于保护工作树。同一个进程可能用到多棵树，内存统计仍只归属一次。
use super::{Obj, Proc, flag, text};
use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};

/// 只在本轮扫描中保留路径，写入工作台的只有命中进程的编号。
#[derive(Default)]
pub(crate) struct OpenFiles(BTreeMap<PathBuf, i64>);

impl OpenFiles {
    /// 按路径组件排序，首个不小于目录的路径就能判定是否命中，避免同名前缀串树。
    pub fn holder(&self, path: &str) -> Option<i64> {
        let (file, pid) = self.0.range(PathBuf::from(path)..).next()?;
        file.starts_with(path).then_some(*pid)
    }

    /// Linux 复用同用户进程快照。进程退出或描述符刚关闭时直接跳过。
    #[cfg(not(target_os = "macos"))]
    pub fn collect(procs: &[Proc]) -> Result<Self, &'static str> {
        if !Path::new("/proc/self/fd").is_dir() {
            return Err("无法读取进程文件描述符");
        }
        let mut files = Self::default();
        for p in procs {
            let Ok(entries) = std::fs::read_dir(format!("/proc/{}/fd", p.pid)) else {
                continue;
            };
            for fd in entries.flatten() {
                if let Ok(path) = std::fs::read_link(fd.path()) {
                    if path.is_absolute() {
                        files.0.entry(path).or_insert(p.pid);
                    }
                }
            }
        }
        Ok(files)
    }

    /// macOS 无 procfs，一次读取当前用户的工作目录、映射及文件，避免为每个工作树分别调用。
    #[cfg(target_os = "macos")]
    pub fn collect(_: &[Proc]) -> Result<Self, &'static str> {
        let uid = unsafe { libc::getuid() }.to_string();
        let args = ["/usr/sbin/lsof", "-nP", "-u", &uid, "-F0pn"].map(str::to_owned);
        let output = super::run(&args, 15.0, None).map_err(|_| "无法通过 lsof 核实文件占用")?;
        Self::parse(&output)
    }

    /// lsof 在进程和文件记录之间额外写入换行，路径本身也可能包含换行。
    #[cfg(any(target_os = "macos", test))]
    fn parse(output: &str) -> Result<Self, &'static str> {
        let mut files = Self::default();
        let mut pid = None;
        for field in output.split('\0').map(|s| s.trim_start_matches('\n')) {
            if let Some(value) = field.strip_prefix('p') {
                pid = value.parse::<i64>().ok();
            } else if let (Some(pid), Some(name)) = (pid, field.strip_prefix('n')) {
                if pid != std::process::id() as i64 && name.starts_with('/') {
                    files.0.entry(PathBuf::from(name)).or_insert(pid);
                }
            }
        }
        if files.0.is_empty() {
            Err("lsof 未返回可核实的进程路径")
        } else {
            Ok(files)
        }
    }
}

/// 先计算所有独立活动，再按祖先链保护内部工作树，顺序与 Git 枚举顺序无关。
pub(crate) fn protect_nested(items: &mut [Obj]) {
    let active: HashSet<PathBuf> = items
        .iter()
        .filter(|t| {
            flag(t, "active_now")
                && !flag(t, "missing")
                && t.get("registered").is_none_or(crate::config::truthy)
        })
        .map(|t| PathBuf::from(text(t, "path")))
        .collect();
    for t in items {
        if flag(t, "active_now")
            || flag(t, "missing")
            || t.get("registered")
                .is_some_and(|v| !crate::config::truthy(v))
        {
            continue;
        }
        if Path::new(&text(t, "path"))
            .ancestors()
            .skip(1)
            .any(|p| active.contains(p))
        {
            t.insert("active_now".into(), true.into());
            t.insert("active_why".into(), "上级工作树活动".into());
            if !flag(t, "main") {
                t.insert("advice".into(), "进行中".into());
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 文件名中的空格和换行不能截断路径，多个不同工作树也须都能命中。
    #[test]
    fn lsof_boundaries() {
        let files = OpenFiles::parse("p99999999\0\nn/a one/lib\nfile\0\nn/abc/s\0\n").unwrap();
        assert_eq!(files.holder("/a one"), Some(99999999));
        assert_eq!(files.holder("/abc"), Some(99999999));
        assert_eq!(files.holder("/a"), None);
        assert!(OpenFiles::parse("p123\0\nnpipe\0").is_err());
    }
}
