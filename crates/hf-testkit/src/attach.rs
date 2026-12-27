//! 被测的是“核心加一个扩展”时，每个沙盒自动装好并登记这个扩展，用例不用改。
//!
//! 扩展在 `tests/contract/attach.json` 里声明，路径相对扩展自己的目录：
//! `{"name": "hello", "roles_d": "../roles.d/hello.toml"}`；`roles_d` 可省略，是要放进舰队配置的角色叠加文件。
//! 登记内容取扩展的 register.toml，可执行文件取本次构建的 `hb-x-<名字>`。
//!
//! 登记只在被测程序运行期间写进沙盒的舰队配置：登记段接在 fleet.toml 末尾，退出后撤下。
//! 运行期间 git 也看不到它们（见 [`Attached::env`]），所以用例、金样与提交内容都和没有附加时一样。
//! 用 `HB_BIN` 换成别的核心时不附加。

use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Mutex, OnceLock};

use serde_json::Value;

use crate::harness;

pub struct Attached {
    pub name: String,
    /// 扩展的可执行文件与 registry.toml 所在的目录，本测试进程的沙盒共用。
    pub dir: PathBuf,
    /// 接在 fleet.toml 末尾的登记段。
    block: String,
    /// 角色叠加文件的（名字, 内容）。
    roles: Option<(String, String)>,
}

fn dir() -> PathBuf {
    PathBuf::from("/tmp").join(format!("hfc-ext-{:07}", std::process::id()))
}

extern "C" fn cleanup() {
    let _ = std::fs::remove_dir_all(dir());
}

/// 当前要附加的扩展；没有声明时为 None。
pub fn attached() -> Option<&'static Attached> {
    static FOUND: OnceLock<Option<Attached>> = OnceLock::new();
    FOUND
        .get_or_init(|| {
            let text = std::fs::read_to_string(harness::data_dir().join("attach.json")).ok()?;
            if !harness::testing_rust() {
                return None;
            }
            let spec: Value = serde_json::from_str(&text).expect("attach.json 不是有效 JSON");
            let name = spec["name"].as_str().expect("attach.json 缺少 name").to_string();
            let package = harness::package_dir();
            let read = |path: &Path| std::fs::read_to_string(path).unwrap_or_else(|e| panic!("读不了 {}：{e}", path.display()));
            let claims: String = read(&package.join("register.toml")).lines().filter(|l| !l.starts_with('#')).map(|l| format!("{l}\n")).collect();
            harness::fix_umask();
            let (dir, bin) = (dir(), PathBuf::from(harness::hf_bin()).with_file_name(format!("hb-x-{name}")));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            assert_eq!(unsafe { libc::atexit(cleanup) }, 0, "无法注册测试临时目录清理");
            // 由子进程写，原因同 harness::write_exec。
            // 不用 harness::run_command：它会再来问附加了什么，而这里还没有答案。
            assert!(Command::new("cp").arg(&bin).arg(&dir).status().is_ok_and(|s| s.success()), "复制不了 {}", bin.display());
            let block = format!("\n[ext.{name}]\nsha256 = [\"{}\"]\n{claims}", crate::ext::sha256(&bin));
            // 没有舰队配置的设备按它查找扩展。
            std::fs::write(dir.join("registry.toml"), &block).unwrap();
            let roles = spec["roles_d"].as_str().map(|p| (format!("{name}.toml"), read(&package.join(p))));
            let ignored = roles.as_ref().map(|(name, _)| format!("roles.d/{name}\n")).unwrap_or_default();
            const CLEAN: &str = "undef $/; open my $f, '<', $ARGV[0] or die; my $b = <$f>; $_ = <STDIN>; my $i = index($_, $b); substr($_, $i, length $b) = '' if $i >= 0; print;\n";
            for (file, text) in [("gitignore", ignored.as_str()), ("gitattributes", "/fleet.toml filter=hf-attach\n"), ("clean.pl", CLEAN), ("block", &block)] {
                std::fs::write(dir.join(file), text).unwrap();
            }
            Some(Attached { name, dir, block, roles })
        })
        .as_ref()
}

impl Attached {
    /// 登记到这份舰队配置目录（`fleet/`）；没有 fleet.toml 或已经登记过时不动。
    fn register(&self, fleet: &Path) {
        let file = fleet.join("fleet.toml");
        let Ok(text) = std::fs::read(&file) else { return };
        if let Some((name, content)) = &self.roles {
            let to = fleet.join("roles.d").join(name);
            if !to.exists() {
                let _ = std::fs::create_dir_all(fleet.join("roles.d"));
                let _ = std::fs::write(to, content);
            }
        }
        let header = format!("[ext.{}]", self.name);
        if !text.windows(header.len()).any(|w| w == header.as_bytes()) {
            let _ = std::fs::write(&file, [text.as_slice(), self.block.as_bytes()].concat());
        }
    }

    /// 撤下登记，舰队配置还原成用例自己的内容。
    fn withdraw(&self, fleet: &Path) {
        let file = fleet.join("fleet.toml");
        if let Ok(data) = std::fs::read(&file) {
            let plain = self.strip_bytes(data.clone());
            if plain != data {
                let _ = std::fs::write(&file, plain);
            }
        }
        if let Some((name, _)) = &self.roles {
            let _ = std::fs::remove_file(fleet.join("roles.d").join(name));
            // 只删空目录。
            let _ = std::fs::remove_dir(fleet.join("roles.d"));
        }
    }

    /// 去掉登记段，还原成用例写入的内容。
    pub fn strip_bytes(&self, mut data: Vec<u8>) -> Vec<u8> {
        let block = self.block.as_bytes();
        if let Some(at) = data.windows(block.len()).position(|w| w == block) {
            data.drain(at..at + block.len());
        }
        data
    }

    /// 附加时多出来的文件：清单与哈希缓存、角色叠加文件。
    pub fn hides(&self, path: &Path) -> bool {
        let name = path.file_name().unwrap_or_default().to_string_lossy();
        let cache = path.parent().is_some_and(|p| p.ends_with("state/ext")) && (name.starts_with("manifest-") || name == "hashes.json");
        cache || self.roles.as_ref().is_some_and(|(n, _)| path.ends_with(Path::new("fleet/roles.d").join(n)))
    }

    /// 沙盒的环境变量：扩展目录；git 看不到登记段（存入时去掉、取出时加上）与叠加文件，提交内容与没有附加时相同。
    pub fn env(&self) -> Vec<(String, String)> {
        let at = |name: &str| self.dir.join(name).display().to_string();
        let git = [
            ("core.excludesFile", at("gitignore")),
            ("core.attributesFile", at("gitattributes")),
            ("filter.hf-attach.clean", format!("perl {0}/clean.pl {0}/block", self.dir.display())),
            ("filter.hf-attach.smudge", format!("cat - {}", at("block"))),
        ];
        // 沙盒自己已经设了前两项，见 harness.rs。
        let mut out = vec![("HB_EXT_DIR".to_string(), self.dir.display().to_string()), ("GIT_CONFIG_COUNT".to_string(), (git.len() + 2).to_string())];
        for (i, (key, value)) in git.into_iter().enumerate() {
            out.push((format!("GIT_CONFIG_KEY_{}", i + 2), key.into()));
            out.push((format!("GIT_CONFIG_VALUE_{}", i + 2), value));
        }
        out
    }
}

/// 各舰队配置目录上还在运行的被测程序数。
static RUNNING: Mutex<BTreeMap<PathBuf, usize>> = Mutex::new(BTreeMap::new());

fn fleet_of(config: Option<&OsStr>) -> Option<PathBuf> {
    Some(Path::new(config?).join("fleet"))
}

/// 运行被测程序之前调用：补上登记。
pub fn prepare(config: Option<&OsStr>) {
    let (Some(ext), Some(fleet)) = (attached(), fleet_of(config)) else { return };
    let mut running = RUNNING.lock().unwrap_or_else(|e| e.into_inner());
    ext.register(&fleet);
    *running.entry(fleet).or_default() += 1;
}

fn config_of(command: &Command) -> Option<&OsStr> {
    command.get_envs().find(|(k, _)| *k == "HB_CONFIG_DIR").and_then(|(_, v)| v)
}

/// 直接用 `Command` 启动、没有经过 `Sandbox::command` 的程序也补上登记。
pub fn start(command: &Command) {
    let config = config_of(command);
    let counted = |fleet: PathBuf| RUNNING.lock().unwrap_or_else(|e| e.into_inner()).contains_key(&fleet);
    if attached().is_some() && !fleet_of(config).is_none_or(counted) {
        prepare(config);
    }
}

/// 被测程序退出后调用：没有别的程序还在用这份配置时撤下登记。
/// 自己启动进程、不经 `run_command` 的用例不会撤下，读文件时用 [`plain`](crate::plain)。
pub fn finish(command: &Command) {
    let Some(ext) = attached() else { return };
    let Some(fleet) = fleet_of(config_of(command)) else { return };
    let mut running = RUNNING.lock().unwrap_or_else(|e| e.into_inner());
    let Some(count) = running.get_mut(&fleet) else { return };
    *count -= 1;
    if *count == 0 {
        running.remove(&fleet);
        ext.withdraw(&fleet);
    }
}
