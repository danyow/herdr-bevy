//! 约定：容易让人误以为“已经关掉”“只是看看”的几处行为。

use std::fs;

use crate::harness::Sandbox;

fn repo(b: &Sandbox) -> impl Fn(&[&str]) -> String + '_ {
    let git = |args: &[&str]| {
        let out = std::process::Command::new("git").arg("-C").arg(b.config.join("fleet")).args(["-c", "user.name=t", "-c", "user.email=t@example.com"]).args(args).output().unwrap();
        assert!(out.status.success(), "git {args:?}：{}", String::from_utf8_lossy(&out.stderr));
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    };
    git(&["init", "-q", "-b", "main"]);
    git(&["add", "-A"]);
    git(&["commit", "-qm", "初始"]);
    git
}

fn append(b: &Sandbox, text: &str) {
    let path = b.config.join("fleet/fleet.toml");
    fs::write(&path, fs::read_to_string(&path).unwrap() + text).unwrap();
}

/// 关闭默认值之后，列出仍然单独开启的位置；别名换成登记名；写错的取值不当成开启。
#[test]
fn set_reports_remaining_overrides() {
    let b = Sandbox::new();
    append(&b, "\n[agents.codex]\nyolo = true\n\n[nodes.zz]\nuser = \"x\"\nyolo = true\n\n[nodes.zz.agents.claude]\nyolo = false\n");
    let path = b.config.join("fleet/fleet.toml");
    fs::write(&path, fs::read_to_string(&path).unwrap().replace("[node_aliases]\n", "[node_aliases]\nzz = \"zebra\"\n")).unwrap();
    let _git = repo(&b);
    let out = b.hf(&["set", "all", "yolo", "off"]);
    assert_eq!(out.code, 0, "{}", out.stderr);
    let note = out.stdout.lines().find(|l| l.contains("仍然有效")).unwrap_or_else(|| panic!("{}", out.stdout));
    assert!(note.contains("agents.codex.yolo") && note.contains("nodes.zz.yolo") && !note.contains("claude"), "{note}");
    let out = b.hf(&["set", "zebra", "yolo", "off"]);
    assert_eq!(out.code, 0, "{}", out.stderr);
    assert!(b.hf(&["config", "show"]).stdout.contains("[nodes.zz]\nuser = \"x\"\nyolo = false\n"));
    let out = b.hf(&["set", "zz", "maintenance", "offf"]);
    assert_eq!(out.code, 2, "{}", out.stdout);
    assert!(!b.hf(&["config", "show"]).stdout.contains("maintenance = "));
}

/// 直接改坏的配置不提交；写成字符串的开关也算坏。编辑器异常退出时不发布。
#[test]
fn broken_config_is_not_published() {
    let b = Sandbox::new();
    let git = repo(&b);
    let head = git(&["rev-parse", "HEAD"]);
    let good = fs::read_to_string(b.config.join("fleet/fleet.toml")).unwrap();
    for (extra, want) in [("\n[nodes.zz]\nyolo = \"false\"\n", "yolo 应为 true 或 false"), ("\n[nodes.zz\n", "没有发布")] {
        append(&b, extra);
        for args in [&["config", "publish"][..], &["config", "edit"]] {
            let out = b.run(args, None, &[("EDITOR", "true"), ("VISUAL", "")]);
            assert_eq!(out.code, 1, "{args:?}：{}", out.stdout);
            assert!(out.stderr.contains(want) && out.stderr.contains("没有发布"), "{args:?}：{}", out.stderr);
        }
        assert_eq!(git(&["rev-parse", "HEAD"]), head);
        fs::write(b.config.join("fleet/fleet.toml"), &good).unwrap();
    }
    append(&b, "\n[nodes.zz]\nuser = \"x\"\n");
    let out = b.run(&["config", "edit"], None, &[("EDITOR", "false"), ("VISUAL", "")]);
    assert_eq!(out.code, 1, "{}", out.stdout);
    assert_eq!(git(&["rev-parse", "HEAD"]), head);
    let out = b.hf(&["config", "publish"]);
    assert_eq!(out.code, 0, "{}", out.stderr);
    assert_ne!(git(&["rev-parse", "HEAD"]), head);
}

/// 撤掉的 shell 改动不会随下一次应用配置回来。
#[test]
fn shell_uninstall_persists() {
    let b = Sandbox::new();
    let rc = || fs::read_to_string(b.home.join(".bashrc")).unwrap_or_default();
    assert_eq!(b.hf(&["config", "apply"]).code, 0);
    assert!(rc().contains("shell.sh"), "{}", rc());
    assert_eq!(b.hf(&["shell", "uninstall"]).code, 0);
    assert_eq!(b.hf(&["config", "apply"]).code, 0);
    assert!(!rc().contains("herdr-bevy"), "{}", rc());
    assert_eq!(b.hf(&["shell", "install"]).code, 0);
    assert_eq!(b.hf(&["config", "apply"]).code, 0);
    assert!(rc().contains("shell.sh"), "{}", rc());
}
