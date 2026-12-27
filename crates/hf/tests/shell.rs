//! 可执行文件自身的行为：顶层参数解析、hb upgrade 的下载替换与回滚。
//! 对外约定由 crates/hf/tests/contract 覆盖。

use std::fs;
use std::io::Write;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

use hf_testkit::harness::{release_key, sign_sums};
use sha2::{Digest, Sha256};

const HF: &str = env!("CARGO_BIN_EXE_hb");
const VERSION: &str = env!("CARGO_PKG_VERSION");

struct Box_ {
    root: PathBuf,
}

impl Box_ {
    fn new(name: &str) -> Self {
        let root = std::env::temp_dir().join(format!("hf-shell-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        for dir in ["home/.local/bin", "state", "config", "release"] {
            fs::create_dir_all(root.join(dir)).unwrap();
        }
        Self { root }
    }
    fn home(&self) -> PathBuf {
        self.root.join("home")
    }
    fn bin(&self) -> PathBuf {
        self.home().join(".local/bin")
    }
    fn command(&self, binary: &Path) -> Command {
        let mut c = Command::new(binary);
        c.env_clear()
            .env("HOME", self.home())
            .env("PATH", "/usr/bin:/bin")
            .env("HB_STATE_DIR", self.root.join("state"))
            .env("HB_CONFIG_DIR", self.root.join("config"))
            .env("HB_RELEASE_KEY", release_key())
            .env("HB_RELEASE_BASE", format!("file://{}", self.root.join("release").display()));
        c
    }
    fn run(&self, binary: &Path, args: &[&str], stdin: &str) -> Output {
        let mut child = self
            .command(binary)
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        child.stdin.take().unwrap().write_all(stdin.as_bytes()).unwrap();
        child.wait_with_output().unwrap()
    }
    fn script(&self, path: &Path, body: &str) {
        fs::write(path, format!("#!/bin/sh\n{body}\n")).unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
    }
    /// 在 file:// 发布目录里放一个版本：二进制就是被测的 hb 本身。
    fn publish(&self, version: &str, corrupt: bool) {
        let asset = format!("hf-{}", target());
        let dir = self.root.join("release/download").join(format!("v{version}"));
        fs::create_dir_all(&dir).unwrap();
        fs::copy(HF, dir.join(&asset)).unwrap();
        let mut sum: String = Sha256::digest(fs::read(HF).unwrap()).iter().map(|b| format!("{b:02x}")).collect();
        if corrupt {
            sum = "0".repeat(64);
        }
        fs::write(dir.join("SHA256SUMS"), format!("{sum}  {asset}\n")).unwrap();
        sign_sums(&dir);
        let latest = self.root.join("release/latest/download");
        fs::create_dir_all(&latest).unwrap();
        fs::write(latest.join("VERSION"), format!("{version}\n")).unwrap();
    }
}

impl Drop for Box_ {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

fn target() -> &'static str {
    if cfg!(all(target_os = "linux", target_arch = "x86_64")) {
        "x86_64-unknown-linux-musl"
    } else if cfg!(all(target_os = "linux", target_arch = "aarch64")) {
        "aarch64-unknown-linux-musl"
    } else if cfg!(target_arch = "aarch64") {
        "aarch64-apple-darwin"
    } else {
        "x86_64-apple-darwin"
    }
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

#[test]
fn version_is_native() {
    let b = Box_::new("version");
    let out = b.run(Path::new(HF), &["--version"], "");
    assert!(out.status.success());
    assert_eq!(text(&out.stdout), format!("{VERSION}\n"));
}

#[test]
fn unknown_command_is_rejected_without_python() {
    // 未知命令报 invalid choice，不调用外部程序。
    let b = Box_::new("unknown");
    let fake = b.root.join("hb-py");
    b.script(&fake, "echo called; exit 7");
    let out = b.command(Path::new(HF)).env("HB_PY", &fake).args(["zz-unported", "set", "token", "s3cret"]).output().unwrap();
    assert_eq!(out.status.code(), Some(2));
    assert!(text(&out.stdout).is_empty());
    let stderr = text(&out.stderr);
    assert!(stderr.starts_with("usage: hb [-h] [--version] [-v] <命令> ...\nhb: error: argument <命令>: invalid choice: 'zz-unported'"), "{stderr}");
    assert!(!b.root.join("state/forward.jsonl").exists());
}

#[test]
fn top_level_help_and_options_are_native() {
    let b = Box_::new("toplevel");
    let out = b.command(Path::new(HF)).env("HB_PY", "").env("COLUMNS", "80").args(["--help"]).output().unwrap();
    assert!(out.status.success());
    let stdout = text(&out.stdout);
    assert!(stdout.starts_with("usage: hb [-h] [--version] [-v] <命令> ...\n\nherdr-bevy："), "{stdout}");
    assert!(stdout.contains("    session-machines\n                    设置远程会话挂载"), "{stdout}");
    let out = b.command(Path::new(HF)).env("HB_PY", "").args(["-v", "--version"]).output().unwrap();
    assert_eq!(text(&out.stdout), format!("{VERSION}\n"));
    let out = b.command(Path::new(HF)).env("HB_PY", "").args(["--verbose=1"]).output().unwrap();
    assert_eq!(out.status.code(), Some(2));
    assert!(text(&out.stderr).ends_with("hb: error: argument -v/--verbose: ignored explicit argument '1'\n"));
    assert!(!b.root.join("state/forward.jsonl").exists());
}

#[test]
fn upgrade_usage_errors() {
    let b = Box_::new("usage");
    for args in [vec!["upgrade", "--bogus"], vec!["upgrade", "latest"], vec!["upgrade", "1.2.3", "--rollback"]] {
        let out = b.run(Path::new(HF), &args, "");
        assert_eq!(out.status.code(), Some(2), "{args:?}");
    }
    assert!(b.run(Path::new(HF), &["upgrade", "--probe"], "").status.success());
    assert!(b.run(Path::new(HF), &["upgrade", "--help"], "").status.success());
}

#[test]
fn upgrade_replaces_python_symlink_and_rolls_back() {
    let b = Box_::new("upgrade");
    b.publish(VERSION, false);
    // 现状：~/.local/bin/hb 是指向别处脚本的符号链接。
    let python = b.root.join("python-hf");
    b.script(&python, "echo 0.0.1");
    symlink(&python, b.bin().join("hb")).unwrap();
    let current = b.bin().join("hb");
    let out = b.run(Path::new(HF), &["upgrade", "--no-restart"], "");
    assert!(out.status.success(), "{}", text(&out.stderr));
    assert!(text(&out.stdout).contains(&format!("hb 0.0.1 → {VERSION}")), "{}", text(&out.stdout));
    let meta = fs::symlink_metadata(&current).unwrap();
    assert!(meta.file_type().is_file(), "hb 应为普通文件（静态二进制）");
    assert_eq!(fs::read(&current).unwrap(), fs::read(HF).unwrap());
    assert_eq!(fs::read_link(b.bin().join("hb.prev")).unwrap(), python);
    assert!(!fs::read_dir(b.bin()).unwrap().any(|e| e.unwrap().file_name().to_string_lossy().starts_with(".hf-upgrade")));

    // 同版本再升级不做任何事。
    let again = b.run(&current, &["upgrade", "--no-restart"], "");
    assert!(text(&again.stdout).contains("已是"), "{}", text(&again.stdout));

    // 回滚回到原来的脚本，再回滚回到新版本。
    let out = b.run(&current, &["upgrade", "--rollback", "--no-restart"], "");
    assert!(out.status.success(), "{}", text(&out.stderr));
    assert_eq!(fs::read_link(&current).unwrap(), python);
    let out = b.run(Path::new(HF), &["upgrade", "--rollback", "--no-restart"], "");
    assert!(out.status.success());
    assert_eq!(fs::read(&current).unwrap(), fs::read(HF).unwrap());
}

#[test]
fn checksum_mismatch_changes_nothing() {
    let b = Box_::new("checksum");
    b.publish(VERSION, true);
    let old = b.bin().join("hb");
    b.script(&old, "echo 0.0.1");
    let out = b.run(Path::new(HF), &["upgrade", VERSION, "--no-restart"], "");
    assert_eq!(out.status.code(), Some(1));
    assert!(text(&out.stderr).contains("校验和不符"), "{}", text(&out.stderr));
    assert_eq!(fs::read_to_string(&old).unwrap(), "#!/bin/sh\necho 0.0.1\n");
    assert!(!b.bin().join("hb.prev").exists());
}

/// 没有 SHA256SUMS，或其中没有本平台的文件时，不安装。
#[test]
fn missing_checksum_changes_nothing() {
    let b = Box_::new("nosum");
    b.publish(VERSION, false);
    let old = b.bin().join("hb");
    b.script(&old, "echo 0.0.1");
    let sums = b.root.join("release/download").join(format!("v{VERSION}")).join("SHA256SUMS");
    fs::write(&sums, format!("{}  hf-other\n", "1".repeat(64))).unwrap();
    sign_sums(sums.parent().unwrap());
    for want in ["SHA256SUMS 中没有 hf-", "SHA256SUMS 失败"] {
        let out = b.run(Path::new(HF), &["upgrade", VERSION, "--no-restart"], "");
        assert_eq!(out.status.code(), Some(1));
        assert!(text(&out.stderr).contains(want), "{}", text(&out.stderr));
        assert_eq!(fs::read_to_string(&old).unwrap(), "#!/bin/sh\necho 0.0.1\n");
        assert!(!b.bin().join("hb.prev").exists());
        let _ = fs::remove_file(&sums);
    }
}

#[test]
fn missing_release_fails_cleanly() {
    let b = Box_::new("missing");
    let out = b.run(Path::new(HF), &["upgrade", "9.9.9", "--no-restart"], "");
    assert_eq!(out.status.code(), Some(1));
    assert!(text(&out.stderr).contains("下载"), "{}", text(&out.stderr));
    assert!(!b.bin().join("hb").exists());
}

#[test]
fn upgrade_without_uv() {
    let b = Box_::new("nouv");
    b.publish(VERSION, false);
    let python = b.root.join("python-hf");
    b.script(&python, "echo 0.0.1");
    symlink(&python, b.bin().join("hb")).unwrap();
    let out = b.run(Path::new(HF), &["upgrade", "--no-restart"], "");
    assert!(out.status.success(), "{}", text(&out.stderr));
    assert_eq!(fs::read(b.bin().join("hb")).unwrap(), fs::read(HF).unwrap());
    let help = b.run(Path::new(HF), &["upgrade", "--help"], "");
    assert!(!text(&help.stdout).contains("python"), "{}", text(&help.stdout));
}

/// 程序和校验和一起被换掉时，签名对不上，不安装。
#[test]
fn unsigned_release_changes_nothing() {
    let b = Box_::new("nosig");
    b.publish(VERSION, false);
    let old = b.bin().join("hb");
    b.script(&old, "echo 0.0.1");
    let dir = b.root.join("release/download").join(format!("v{VERSION}"));
    let sums = fs::read_to_string(dir.join("SHA256SUMS")).unwrap();
    fs::write(dir.join("SHA256SUMS"), sums + "# 改动\n").unwrap();
    for want in ["发布签名核对不通过", "SHA256SUMS.sig 失败"] {
        let out = b.run(Path::new(HF), &["upgrade", VERSION, "--no-restart"], "");
        assert_eq!(out.status.code(), Some(1));
        assert!(text(&out.stderr).contains(want), "{}", text(&out.stderr));
        assert_eq!(fs::read_to_string(&old).unwrap(), "#!/bin/sh\necho 0.0.1\n");
        let _ = fs::remove_file(dir.join("SHA256SUMS.sig"));
    }
}

/// 发布仓库的最新版本比本机旧时不自动降级；写明版本号才换。
#[test]
fn latest_does_not_downgrade() {
    let b = Box_::new("older");
    b.publish(VERSION, false);
    let old = b.bin().join("hb");
    b.script(&old, "echo 999.0.0");
    for args in [&["upgrade", "--no-restart"][..], &["upgrade", "--no-restart", "--force"]] {
        let out = b.run(Path::new(HF), args, "");
        assert_eq!(out.status.code(), Some(1));
        assert!(text(&out.stderr).contains("比本机的 999.0.0 旧"), "{}", text(&out.stderr));
        assert_eq!(fs::read_to_string(&old).unwrap(), "#!/bin/sh\necho 999.0.0\n");
    }
    let out = b.run(Path::new(HF), &["upgrade", VERSION, "--no-restart"], "");
    assert!(out.status.success(), "{}", text(&out.stderr));
}
