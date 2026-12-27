//! 约定：`install.sh` 只安装有发布者签名、与 SHA256SUMS 相符的 hb，失败时说明原因，不留下文件。
//!
//! 发布仓库是沙盒里的目录，经 `HB_RELEASE_BASE=file://…` 指过去；其中的 hb 是记账的脚本，不会真的安装。

use std::fs;
use std::path::Path;
use std::process::Command;
use std::time::Duration;

use sha2::{Digest, Sha256};

use crate::fleet::put;
use crate::harness::{Output, Sandbox, SubTests};

/// 假的 hb：收到 upgrade 时把自己装好，其余命令只记账。
const HF: &str = r#"#!/bin/sh
echo "$*" >> "$HOME/calls"
if [ "$1" = upgrade ]; then mkdir -p "$HOME/.local/bin"; cp "$0" "$HOME/.local/bin/hb"; fi
"#;

fn sign(b: &Sandbox) {
    crate::harness::sign_sums(&b.root.join("release/download/v9.9.9"));
}

/// install.sh 与程序内置同一把公钥。
#[test]
fn same_key_as_binary() {
    let script = fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join("../../install.sh")).unwrap();
    for key in hf::upgrade::RELEASE_KEYS {
        assert!(script.contains(key), "install.sh 缺少公钥 {key}");
    }
}

/// 发布仓库的地址。文件名覆盖四个平台，测试在哪个平台上跑都一样。
fn release(b: &Sandbox) -> String {
    let mut sums = String::new();
    for target in ["x86_64-unknown-linux-musl", "aarch64-unknown-linux-musl", "aarch64-apple-darwin", "x86_64-apple-darwin"] {
        put(b, &format!("release/download/v9.9.9/hf-{target}"), HF, true);
        let digest: String = Sha256::digest(HF.as_bytes()).iter().map(|x| format!("{x:02x}")).collect();
        sums += &format!("{digest}  hf-{target}\n");
    }
    put(b, "release/download/v9.9.9/SHA256SUMS", &sums, false);
    sign(b);
    put(b, "release/latest/download/VERSION", "9.9.9\n", false);
    format!("file://{}/release", b.root_str())
}

fn install(b: &Sandbox, base: &str) -> Output {
    // 沙盒里的 curl 是立即失败的桩，这里换成真的，只访问 file://。
    let curl = Command::new("sh").args(["-c", "command -v curl"]).output().unwrap();
    let curl = String::from_utf8(curl.stdout).unwrap();
    put(b, "bin/curl", &format!("#!/bin/sh\nfor a; do case $a in http*) exit 9;; esac; done\nexec {} \"$@\"\n", curl.trim()), true);
    put(b, "bin/hc", "#!/bin/sh\nexit 0\n", true);
    put(b, "bin/tailscale", "#!/bin/sh\nexit 0\n", true);
    let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../install.sh");
    b.run_bin(&script.to_string_lossy(), &["--name", "ctl-linux"], None, &[("HB_RELEASE_BASE", base), ("HB_RELEASE_KEY", crate::harness::release_key())], Duration::from_secs(60))
}

fn calls(b: &Sandbox) -> String {
    fs::read_to_string(b.home.join("calls")).unwrap_or_default()
}

#[test]
fn installs_verified_binary() {
    let b = Sandbox::new();
    let base = release(&b);
    let r = install(&b, &base);
    assert_eq!(r.code, 0, "{}{}", r.stdout, r.stderr);
    assert_eq!(calls(&b), "upgrade 9.9.9 --no-restart\nshell-path\njoin --name ctl-linux\n");
    assert_eq!(fs::read_to_string(b.home.join(".local/bin/hb")).unwrap(), HF);
}

#[test]
fn refuses_unverified_binary() {
    let mut t = SubTests::default();
    let cases: [(&str, fn(&Sandbox), &str); 8] = [
        ("内容被改过", |b| {
            for e in fs::read_dir(b.root.join("release/download/v9.9.9")).unwrap().flatten() {
                if e.file_name().to_string_lossy().starts_with("hf-") {
                    fs::write(e.path(), format!("{HF}# 多出一行\n")).unwrap();
                }
            }
        }, "与 SHA256SUMS 不符，已放弃安装"),
        ("程序与校验和一起被换掉", |b| {
            let d = b.root.join("release/download/v9.9.9");
            let fake = format!("{HF}# 多出一行\n");
            let digest: String = Sha256::digest(fake.as_bytes()).iter().map(|x| format!("{x:02x}")).collect();
            let old = fs::read_to_string(d.join("SHA256SUMS")).unwrap();
            let sums: String = old.lines().map(|l| format!("{digest}  {}\n", l.split_whitespace().last().unwrap())).collect();
            for e in fs::read_dir(&d).unwrap().flatten().filter(|e| e.file_name().to_string_lossy().starts_with("hf-")) {
                fs::write(e.path(), &fake).unwrap();
            }
            fs::write(d.join("SHA256SUMS"), sums).unwrap();
        }, "发布签名核对不通过"),
        ("别人的签名", |b| crate::harness::sign_sums_as_stranger(&b.root.join("release/download/v9.9.9")), "发布签名核对不通过"),
        ("没有签名", |b| fs::remove_file(b.root.join("release/download/v9.9.9/SHA256SUMS.sig")).unwrap(), "SHA256SUMS.sig 失败，已放弃安装"),
        ("没有本平台的校验和", |b| { put(b, "release/download/v9.9.9/SHA256SUMS", "00  hf-other\n", false); sign(b) }, "SHA256SUMS 中没有 hf-"),
        ("缺少校验和文件", |b| fs::remove_file(b.root.join("release/download/v9.9.9/SHA256SUMS")).unwrap(), "download/v9.9.9/SHA256SUMS 失败，已放弃安装"),
        ("缺少版本", |b| fs::remove_file(b.root.join("release/latest/download/VERSION")).unwrap(), "读取发布版本失败"),
        ("版本格式不对", |b| put(b, "release/latest/download/VERSION", "<html>\n", false), "发布版本的格式不对"),
    ];
    for (name, damage, want) in cases {
        t.run(name, || {
            let b = Sandbox::new();
            let base = release(&b);
            damage(&b);
            let r = install(&b, &base);
            assert_eq!(r.code, 1, "{}{}", r.stdout, r.stderr);
            assert!(r.stderr.contains(want), "{}", r.stderr);
            assert_eq!(calls(&b), "", "不应执行下载的文件");
            assert!(!b.home.join(".local/bin/hb").exists());
            let left = fs::read_dir(b.home.join(".cache/hf-tmp")).unwrap().count();
            assert_eq!(left, 0, "临时目录没有清理");
        });
    }
    t.finish();
}
