//! 约定：第三方声明与仓库内容一致。
//!
//! 只比对文件，不联网，也不运行 cargo。许可证本身由 `cargo deny` 检查，清单由 `scripts/third-party.py` 生成。

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

fn root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..").canonicalize().unwrap()
}

fn read(path: impl AsRef<Path>) -> String {
    let path = root().join(path);
    std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{}：{e}", path.display()))
}

/// Cargo.lock 里有 `source` 的包：(名称, 版本, 来源)。
fn locked() -> Vec<(String, String, String)> {
    let lock: toml::Value = toml::from_str(&read("Cargo.lock")).unwrap();
    let field = |p: &toml::Value, key: &str| p.get(key).and_then(toml::Value::as_str).map(str::to_string);
    lock["package"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|p| Some((field(p, "name")?, field(p, "version")?, field(p, "source")?)))
        .collect()
}

#[test]
fn dependency_list_is_current() {
    let notices = read("THIRD-PARTY-NOTICES.md");
    let list = notices.split("<!-- 依赖清单").nth(1).expect("缺少依赖清单");
    let listed: BTreeSet<(String, String)> = list
        .lines()
        .filter_map(|l| l.strip_prefix("| ")?.split_once(" | "))
        .filter_map(|(name, rest)| Some((name.to_string(), rest.split_once(" | ")?.0.to_string())))
        .filter(|(name, _)| name != "名称" && name != "---")
        .collect();
    let locked: BTreeSet<(String, String)> = locked().into_iter().map(|(name, version, _)| (name, version)).collect();
    let missing: Vec<_> = locked.difference(&listed).collect();
    let extra: Vec<_> = listed.difference(&locked).collect();
    assert!(missing.is_empty() && extra.is_empty(), "依赖清单已过期，运行 scripts/third-party.py。缺少 {missing:?}，多出 {extra:?}");
}

#[test]
fn dependencies_come_from_crates_io() {
    for (name, version, source) in locked() {
        assert_eq!(source, "registry+https://github.com/rust-lang/crates.io-index", "{name} {version}");
    }
}

/// 注明了来源的源文件都列在第三方声明里。
#[test]
fn ported_files_are_declared() {
    fn walk(dir: &Path, out: &mut Vec<PathBuf>) {
        for e in std::fs::read_dir(dir).unwrap().flatten() {
            let path = e.path();
            if path.is_dir() {
                walk(&path, out);
            } else if path.to_string_lossy().ends_with(".rs") {
                out.push(path);
            }
        }
    }
    let mut files = vec![];
    for dir in ["crates/hf/src", "crates/hf-tui/src", "crates/hf-ext-sdk/src", "crates/hf-testkit/src"] {
        walk(&root().join(dir), &mut files);
    }
    let notices = read("THIRD-PARTY-NOTICES.md");
    let mut seen = 0;
    for file in files {
        let text = std::fs::read_to_string(&file).unwrap();
        if text.contains("THIRD-PARTY-NOTICES.md") || text.contains("LICENSE.herdr-bridge") {
            seen += 1;
            let name = file.file_name().unwrap().to_string_lossy().into_owned();
            assert!(notices.contains(&name), "{} 注明了来源，但第三方声明里没有它", file.display());
        }
    }
    assert!(seen >= 15, "只找到 {seen} 个注明来源的文件");
    assert!(read("LICENSE").starts_with("MIT License\n"));
}
