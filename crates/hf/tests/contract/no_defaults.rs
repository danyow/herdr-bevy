//! 程序不带任何具体舰队的默认值：没有配置时给出提示，不去访问写死的地址；配置源按 config_source → 环境变量 → origin 取。

use crate::harness::Sandbox;

const HINT: &str = "没有设置舰队配置的来源：执行 hb config remote <Git 地址>，或用 hb join --repo <Git 地址> 接入已有的舰队";

/// 去掉沙盒预设的默认来源，并记录所有会访问网络的工具调用。
fn bare(fixture: &str) -> Sandbox {
    let mut b = Sandbox::with(fixture, "ctl-linux");
    b.env.remove("HB_CONFIG_SOURCE");
    for tool in ["curl", "ssh", "scp", "gh"] {
        b.write(&format!("bin/{tool}"), "#!/bin/sh\necho \"$0 $*\" >> \"$HB_STATE_DIR/net.log\"\nexit 1\n");
    }
    b
}

fn git(b: &Sandbox, args: &[&str]) -> String {
    let dir = b.config.join("fleet").display().to_string();
    let mut argv = vec!["-C", dir.as_str(), "-c", "user.name=t", "-c", "user.email=t@example.invalid"];
    argv.extend(args);
    let r = b.run_bin("git", &argv, None, &[], std::time::Duration::from_secs(30));
    assert_eq!(r.code, 0, "git {args:?}：{}", r.stderr);
    r.stdout.trim().to_string()
}

#[test]
fn empty_config_has_hints_and_no_network() {
    let b = bare("");
    for (args, want) in [
        (&["config", "status"][..], "配置来源　未配置"),
        (&["config", "pull"], "本机还没有舰队配置仓库"),
        (&["fleet", "github-keys"], "无需管理 Deploy Key"),
        (&["clash", "compose", "x"], "舰队配置缺少 [clash_compose]"),
        (&["doctor"], "没有舰队配置：hb join [--repo <git 地址>]"),
        (&["derp", "status"], "没有设备声明 tailnet-derp 角色"),
        (&["role", "check"], ""),
    ] {
        let r = b.hf(args);
        let text = format!("{}{}", r.stdout, r.stderr);
        assert!(text.contains(want), "{args:?}：{text}");
        assert!(!text.contains("github.com"), "{args:?} 提到了写死的地址：{text}");
    }
    assert_eq!(b.read("state/net.log"), None, "空配置时不应访问网络");
}

#[test]
fn config_source_falls_back_to_origin() {
    let b = bare("config");
    git(&b, &["init", "-q", "-b", "main"]);
    git(&b, &["add", "."]);
    git(&b, &["commit", "-qm", "x"]);
    // 没有登记、没有环境变量、也没有 origin：给出提示，不猜地址。
    let r = b.hf(&["config", "pull"]);
    assert!(format!("{}{}", r.stdout, r.stderr).contains("无 remote") || r.stderr.contains(HINT), "{r:?}");
    let r = b.hf(&["config", "receive", "--expected", &"0".repeat(40)]);
    assert_ne!(r.code, 0);
    // 有 origin 时沿用它，不改写。
    let origin = b.root.join("origin.git").display().to_string();
    git(&b, &["init", "-q", "--bare", "-b", "main", &origin]);
    git(&b, &["remote", "add", "origin", &origin]);
    git(&b, &["push", "-q", "origin", "main"]);
    assert_eq!(b.hf(&["config", "status", "--json"]).json()["config_source"], origin.as_str());
    let r = b.hf(&["config", "pull"]);
    assert_eq!(r.code, 0, "{r:?}");
    assert_eq!(git(&b, &["config", "--get", "remote.origin.url"]), origin);
    // 环境变量优先于 origin，配置里登记的优先于环境变量。
    let env = [("HB_CONFIG_SOURCE", "git@github.com:alice/other.git")];
    assert_eq!(b.run(&["config", "status", "--json"], None, &env).json()["config_source"], env[0].1);
    let text = b.read("config/fleet/fleet.toml").unwrap().replace("[fleet]\n", "[fleet]\nconfig_source = \"git@github.com:alice/fleet-config.git\"\n");
    b.write("config/fleet/fleet.toml", &text);
    assert_eq!(b.run(&["config", "status", "--json"], None, &env).json()["config_source"], "git@github.com:alice/fleet-config.git");
}
