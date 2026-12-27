//! `hb upgrade`：从公开发布仓库下载本平台的静态二进制，校验后替换 ~/.local/bin/hb，旧的留作 hb.prev。
//!
//! 用法：hb upgrade [版本] [--rollback] [--probe] [--no-restart] [--force]
//!
//! - 不带版本时取最新发布；`--rollback` 把 hb 与 hb.prev 对调；`--probe` 只用来探测本机 hb 是否支持本命令。
//! - 发布地址可用 HB_RELEASE_BASE 覆盖（镜像或测试用，支持 file://）。
//! - SHA256SUMS 要有发布者的签名（SHA256SUMS.sig，ssh-keygen -Y sign 的格式），用内置公钥验签通过才安装。
//!   从镜像下载时同样验签。自己构建并发布的版本用 HB_RELEASE_KEY 指定公钥。

use std::env;
use std::ffi::OsString;
use std::fs;
use std::io::Read;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::{Command, Stdio};

use sha2::{Digest, Sha256};

use crate::paths;

pub const RELEASE_BASE: &str = "https://github.com/danyow/herdr-bevy/releases";
/// 发布者的公钥。私钥由维护者保管，不在本仓库，也不交给 GitHub Actions。换钥匙时先发布同时含新旧两把的版本；
/// install.sh 里的那一份要一起改（有测试核对）。
pub const RELEASE_KEYS: &[&str] = &["ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIHEi1E4e7rpPM3Q9PCLou6Fym6dyIj7zeCXSu30aTyz/"];
pub const SIGNER: &str = "herdr-bevy";
pub const SIGN_NAMESPACE: &str = "herdr-bevy-release";
const USAGE: &str = "usage: hb upgrade [版本] [--rollback] [--probe] [--no-restart] [--force]";

#[derive(Default)]
struct Options {
    version: Option<String>,
    rollback: bool,
    probe: bool,
    no_restart: bool,
    force: bool,
}

fn parse(args: &[OsString]) -> Result<Options, String> {
    let mut opts = Options::default();
    let mut iter = args.iter().map(|a| a.to_string_lossy().into_owned());
    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "--rollback" => opts.rollback = true,
            "--probe" => opts.probe = true,
            "--no-restart" => opts.no_restart = true,
            "--force" => opts.force = true,
            "-h" | "--help" => return Err(String::new()),
            other if other.starts_with('-') => return Err(format!("未知选项 {other}")),
            other if opts.version.is_none() => opts.version = Some(other.trim_start_matches('v').to_string()),
            other => return Err(format!("多余的参数 {other}")),
        }
    }
    if let Some(version) = &opts.version {
        if !valid_version(version) {
            return Err(format!("版本号格式不对：{version}"));
        }
    }
    if opts.rollback && opts.version.is_some() {
        return Err("--rollback 不能和版本号一起使用".into());
    }
    Ok(opts)
}

fn valid_version(text: &str) -> bool {
    let parts: Vec<&str> = text.split('.').collect();
    parts.len() == 3 && parts.iter().all(|p| !p.is_empty() && p.chars().all(|c| c.is_ascii_digit()))
}

pub fn target() -> Option<&'static str> {
    if cfg!(all(target_os = "linux", target_arch = "x86_64")) {
        Some("x86_64-unknown-linux-musl")
    } else if cfg!(all(target_os = "linux", target_arch = "aarch64")) {
        Some("aarch64-unknown-linux-musl")
    } else if cfg!(all(target_os = "macos", target_arch = "aarch64")) {
        Some("aarch64-apple-darwin")
    } else if cfg!(all(target_os = "macos", target_arch = "x86_64")) {
        Some("x86_64-apple-darwin")
    } else {
        None
    }
}

pub fn release_base() -> String {
    env::var("HB_RELEASE_BASE").ok().filter(|v| !v.is_empty()).unwrap_or_else(|| RELEASE_BASE.to_string())
}

/// ssh-keygen 的 allowed_signers 内容。
pub fn release_signers() -> String {
    let own = env::var("HB_RELEASE_KEY").ok().filter(|v| !v.trim().is_empty());
    let keys = match &own {
        Some(key) => vec![key.trim()],
        None => RELEASE_KEYS.to_vec(),
    };
    keys.iter().map(|k| format!("{SIGNER} namespaces=\"{SIGN_NAMESPACE}\" {k}\n")).collect()
}

/// 核对 SHA256SUMS 的签名。
fn verify_signature(sums: &Path, sig: &Path, staging: &Path) -> Result<(), String> {
    let signers = staging.join("signers");
    fs::write(&signers, release_signers()).map_err(|e| e.to_string())?;
    let input = fs::File::open(sums).map_err(|e| e.to_string())?;
    let output = Command::new("ssh-keygen")
        .args(["-Y", "verify", "-I", SIGNER, "-n", SIGN_NAMESPACE, "-f"])
        .arg(&signers)
        .arg("-s")
        .arg(sig)
        .stdin(input)
        .output()
        .map_err(|e| format!("无法运行 ssh-keygen，不能核对发布签名（需要 OpenSSH 8.1 以上）：{e}"))?;
    if output.status.success() {
        return Ok(());
    }
    let text = String::from_utf8_lossy(&output.stderr);
    let why = text.lines().last().unwrap_or("").trim();
    Err(format!("SHA256SUMS 的发布签名核对不通过，已放弃安装，本机的 hb 没有改动（需要 OpenSSH 8.1 以上；{why}）"))
}

/// 版本号的比较：a 是否比 b 旧。格式不对时返回假。
fn older(a: &str, b: &str) -> bool {
    let parse = |t: &str| t.split('.').map(|p| p.parse::<u64>().ok()).collect::<Option<Vec<_>>>();
    matches!((parse(a), parse(b)), (Some(a), Some(b)) if a < b)
}

fn curl(url: &str, dest: &Path) -> Result<(), String> {
    let output = Command::new("curl")
        // 连接卡住或下载停滞（60 秒内低于 1KB/s）时放弃，不让 hb upgrade 一直挂着。
        .args(["-fsSL", "--retry", "2", "--connect-timeout", "15", "--speed-limit", "1024", "--speed-time", "60", "-o"])
        .arg(dest)
        .arg(url)
        .stdin(Stdio::null())
        .output()
        .map_err(|e| format!("无法运行 curl：{e}"))?;
    if output.status.success() {
        Ok(())
    } else {
        Err(format!("下载 {url} 失败：{}", String::from_utf8_lossy(&output.stderr).trim()))
    }
}

pub(crate) fn sha256_file(path: &Path) -> Result<String, String> {
    let mut file = fs::File::open(path).map_err(|e| format!("读取 {}：{e}", path.display()))?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 1 << 16];
    loop {
        let n = file.read(&mut buf).map_err(|e| e.to_string())?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hasher.finalize().iter().map(|b| format!("{b:02x}")).collect())
}

/// 运行某个 hb 的 --version，取最后一个空白分隔段（与 provision 的取法一致）。
fn version_of(binary: &Path) -> Option<String> {
    let output = Command::new(binary).arg("--version").stdin(Stdio::null()).stderr(Stdio::null()).output().ok()?;
    let text = String::from_utf8_lossy(&output.stdout);
    output.status.success().then(|| text.split_whitespace().last().unwrap_or("").to_string()).filter(|v| !v.is_empty())
}

fn exists(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok()
}

/// 把 current 原样保存为 prev：符号链接保存链接本身，普通文件复制一份。
fn save_previous(current: &Path, prev: &Path) -> Result<(), String> {
    let meta = fs::symlink_metadata(current).map_err(|e| e.to_string())?;
    let tmp = prev.with_extension("prev-tmp");
    let _ = fs::remove_file(&tmp);
    if meta.file_type().is_symlink() {
        let target = fs::read_link(current).map_err(|e| e.to_string())?;
        std::os::unix::fs::symlink(&target, &tmp).map_err(|e| format!("保存 hb.prev：{e}"))?;
    } else {
        fs::copy(current, &tmp).map_err(|e| format!("保存 hb.prev：{e}"))?;
    }
    fs::rename(&tmp, prev).map_err(|e| format!("保存 hb.prev：{e}"))
}

fn restart(bin: &Path) {
    let _ = Command::new(bin).arg("shell-path").stdout(Stdio::null()).stdin(Stdio::null()).status();
    let _ = Command::new(bin).args(["daemon", "restart"]).stdin(Stdio::null()).status();
}

fn rollback(opts: &Options) -> Result<(), String> {
    let dir = paths::bin_dir();
    let (current, prev) = (dir.join("hb"), dir.join("hb.prev"));
    if !exists(&prev) {
        return Err(format!("没有 {}，无法回滚", prev.display()));
    }
    let before = version_of(&current).unwrap_or_else(|| "未知".into());
    if exists(&current) {
        let tmp = dir.join("hb.rollback-tmp");
        fs::rename(&current, &tmp).map_err(|e| e.to_string())?;
        fs::rename(&prev, &current).map_err(|e| e.to_string())?;
        fs::rename(&tmp, &prev).map_err(|e| e.to_string())?;
    } else {
        fs::rename(&prev, &current).map_err(|e| e.to_string())?;
    }
    let after = version_of(&current).unwrap_or_else(|| "未知".into());
    println!("已回滚：hb {before} → {after}（再次执行 hb upgrade --rollback 可撤销）");
    if !opts.no_restart {
        restart(&current);
    }
    Ok(())
}

fn install(opts: &Options) -> Result<(), String> {
    let target = target().ok_or("本平台没有预编译的 hb")?;
    let base = release_base();
    let dir = paths::bin_dir();
    fs::create_dir_all(&dir).map_err(|e| format!("创建 {}：{e}", dir.display()))?;
    let staging = dir.join(format!(".hf-upgrade-{}", std::process::id()));
    let _ = fs::remove_dir_all(&staging);
    fs::create_dir_all(&staging).map_err(|e| e.to_string())?;
    let result = install_in(opts, target, &base, &dir, &staging);
    let _ = fs::remove_dir_all(&staging);
    result
}

fn install_in(opts: &Options, target: &str, base: &str, dir: &Path, staging: &Path) -> Result<(), String> {
    let version = match &opts.version {
        Some(v) => v.clone(),
        None => {
            let file = staging.join("VERSION");
            curl(&format!("{base}/latest/download/VERSION"), &file)?;
            let text = fs::read_to_string(&file).map_err(|e| e.to_string())?.trim().trim_start_matches('v').to_string();
            if !valid_version(&text) {
                return Err(format!("发布仓库返回的版本号格式不对：{text}"));
            }
            text
        }
    };
    let current = dir.join("hb");
    let prev = dir.join("hb.prev");
    let before = version_of(&current);
    let current_is_rust = exists(&current) && !fs::symlink_metadata(&current).map(|m| m.file_type().is_symlink()).unwrap_or(true);
    if !opts.force && current_is_rust && before.as_deref() == Some(version.as_str()) {
        println!("hb 已是 {version}");
        return Ok(());
    }

    // 没有指定版本时不降级，--force 也一样：发布仓库被改指旧版本时，签名仍然有效。
    if let Some(now) = before.as_deref().filter(|now| current_is_rust && opts.version.is_none() && older(&version, now)) {
        return Err(format!("发布仓库的最新版本 {version} 比本机的 {now} 旧，没有改动；确实要换成它时执行 hb upgrade {version}"));
    }

    // 1. 下载并校验，全部通过之前不动已安装的文件。
    let asset = format!("hf-{target}");
    let binary = staging.join(&asset);
    let sums = staging.join("SHA256SUMS");
    curl(&format!("{base}/download/v{version}/{asset}"), &binary)?;
    curl(&format!("{base}/download/v{version}/SHA256SUMS"), &sums)?;
    let sig = staging.join("SHA256SUMS.sig");
    curl(&format!("{base}/download/v{version}/SHA256SUMS.sig"), &sig)?;
    verify_signature(&sums, &sig, staging)?;
    let expected = fs::read_to_string(&sums)
        .map_err(|e| e.to_string())?
        .lines()
        .filter_map(|line| line.split_once(char::is_whitespace))
        .find(|(_, name)| name.trim().trim_start_matches('*') == asset)
        .map(|(sum, _)| sum.to_lowercase())
        .ok_or_else(|| format!("SHA256SUMS 中没有 {asset}，已放弃安装，本机的 hb 没有改动"))?;
    let actual = sha256_file(&binary)?;
    if actual != expected {
        return Err(format!("{asset} 与 SHA256SUMS 校验和不符，已放弃安装，本机的 hb 没有改动（期望 {expected}，实际 {actual}）"));
    }
    fs::set_permissions(&binary, fs::Permissions::from_mode(0o755)).map_err(|e| e.to_string())?;
    match version_of(&binary) {
        Some(v) if v == version => {}
        other => return Err(format!("下载的 hb 报告版本 {}，与 {version} 不符", other.unwrap_or_else(|| "（无法运行）".into()))),
    }

    // 2. 保留当前版本，供 --rollback 使用。
    if exists(&current) {
        save_previous(&current, &prev)?;
    }

    // 4. 原子替换（rename 会连同符号链接一起替换）。
    fs::rename(&binary, &current).map_err(|e| format!("替换 {}：{e}", current.display()))?;
    println!("hb {} → {version}", before.unwrap_or_else(|| "未安装".into()));
    if exists(&prev) {
        println!("上一个版本保存在 {}，hb upgrade --rollback 可回滚", prev.display());
    }
    if !opts.no_restart {
        restart(&current);
    }
    Ok(())
}

pub fn main(args: &[OsString]) -> i32 {
    let opts = match parse(args) {
        Ok(opts) => opts,
        Err(message) if message.is_empty() => {
            println!("{USAGE}\n\n从发布仓库下载并替换本机 hb，旧版本保存为 hb.prev。\n\n\
                      options:\n  -h, --help            显示帮助\n  --rollback            与 hb.prev 对调\n  \
                      --probe               只检查本机 hb 是否支持 upgrade\n  \
                      --no-restart          不重启守护进程\n  --force               版本相同也重新安装");
            return 0;
        }
        Err(message) => {
            eprintln!("{USAGE}\nhb upgrade: error: {message}");
            return 2;
        }
    };
    if opts.probe {
        return 0;
    }
    let result = if opts.rollback { rollback(&opts) } else { install(&opts) };
    match result {
        Ok(()) => 0,
        Err(message) => {
            eprintln!("hb upgrade：{message}");
            1
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compares_versions_as_numbers() {
        assert!(older("0.2.9", "0.2.10") && older("0.9.0", "1.0.0"));
        assert!(!older("0.3.0", "0.3.0") && !older("0.3.1", "0.3.0") && !older("x", "0.3.0"));
    }

    #[test]
    fn versions() {
        assert!(valid_version("0.1.160"));
        assert!(valid_version("0.2.0"));
        assert!(!valid_version("0.2"));
        assert!(!valid_version("latest"));
        assert!(!valid_version("1..2"));
    }
}
