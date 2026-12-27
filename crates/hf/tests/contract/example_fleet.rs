//! 约定：`examples/fleet/` 是完整可用的示例配置，并与主夹具描述同一支虚构舰队。

use std::path::Path;

use hf_testkit::ext::{DIR, sha256};

use crate::harness::{Output, Sandbox, fixture_dir};

fn example(rel: &str) -> String {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../examples/fleet").join(rel);
    std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("读不了 {}：{e}", path.display()))
}

/// 以示例为舰队配置，并装好它登记的示例扩展（示例里的哈希是占位的）。
fn sandbox() -> Sandbox {
    let b = Sandbox::with("", "ctl-linux");
    let hello = crate::ext::place_hello(&b);
    b.write("config/node.toml", &example("node.toml"));
    b.write("config/fleet/roles.d/media.toml", &example("roles.d/media.toml"));
    let text = example("fleet.toml");
    let placeholder = format!("sha256 = [\"{}\"]", "0".repeat(64));
    assert_eq!(text.matches(&placeholder).count(), 1);
    b.write("config/fleet/fleet.toml", &text.replace(&placeholder, &format!("sha256 = [\"{}\"]", sha256(&hello))));
    b
}

#[track_caller]
fn clean(argv: &[&str], out: &Output) {
    assert_eq!(out.code, 0, "{argv:?}：{}{}", out.stdout, out.stderr);
    assert_eq!(out.stderr, "", "{argv:?}");
}

/// 只读命令没有警告、没有报错，静态核对没有偏差。
#[test]
fn read_only_commands_are_clean() {
    let b = sandbox();
    for argv in [
        &["config", "show"][..],
        &["role", "ls"],
        &["role", "map"],
        &["role", "catalog", "check"],
        &["role", "show", "ctl-linux"],
        &["role", "show", "mac-arm"],
        &["role", "show", "box-mnt"],
        &["role", "show", "cmd-node"],
        &["role", "show", "vps-a"],
        &["traffic", "show"],
        &["hello"],
    ] {
        clean(argv, &b.run(argv, None, &[]));
    }
    let check = b.run(&["role", "check", "--static"], None, &[]);
    clean(&["role", "check", "--static"], &check);
    assert!(check.stdout.contains("偏差 0  缺失 0  未知 0  阻断 0"), "{}", check.stdout);
    // 自定义角色与方案生效。
    let shown = b.run(&["role", "show", "cmd-node"], None, &[]).stdout;
    assert!(shown.contains("media") && shown.contains("docker-host"), "{shown}");
    // 登记的扩展能用。
    assert!(b.root.join(DIR).join("hb-x-hello").exists());
}

/// 主夹具是示例的子集：同名设备的用户、形态、线路地址与别名都一致，避免出现两支虚构舰队。
///
/// 两处有意不同：容器的 sshd 在示例里经宿主机跳转，夹具里直连，好让用例覆盖直连线路；
/// 夹具的挂载列表里多一项不是“节点/会话”格式的值，用来核对它会被忽略。
#[test]
fn fixture_describes_the_same_fleet() {
    let parse = |text: &str| toml::from_str::<toml::Table>(text).unwrap();
    let full = parse(&example("fleet.toml"));
    let small = parse(&std::fs::read_to_string(fixture_dir().join("config/fleet/fleet.toml")).unwrap());
    let mut seen = 0;
    for section in ["nodes", "ssh_hosts"] {
        let (full, small) = (full[section].as_table().unwrap(), small[section].as_table().unwrap());
        assert_eq!(full.keys().collect::<Vec<_>>(), small.keys().collect::<Vec<_>>(), "{section}");
        for (name, node) in small {
            let there = &full[name];
            assert_eq!(node["user"], there["user"], "{name}");
            if let Some(form) = node.get("form") {
                assert_eq!(form, &there["form"], "{name}");
            }
            let routes = |v: &toml::Value| -> Vec<(String, String)> {
                let text = |r: &toml::Value, k: &str| r.get(k).map(|v| v.to_string()).unwrap_or_default();
                v["routes"].as_array().unwrap().iter().map(|r| (text(r, "name"), text(r, "host") + &text(r, "command"))).collect()
            };
            let all = routes(there);
            for route in routes(node) {
                seen += 1;
                if name == "box-mnt" && route.0 == "\"sshd\"" {
                    continue;
                }
                assert!(all.contains(&route), "{name} 的线路 {route:?} 与示例不同");
            }
        }
    }
    assert_eq!(seen, 6);
    for section in ["node_aliases", "container_hosts"] {
        for (k, v) in small[section].as_table().unwrap() {
            assert_eq!(full[section].get(k), Some(v), "{section}.{k}");
        }
    }
    let machines = |t: &toml::Table| -> Vec<String> {
        t["sessions"]["main"]["machines"].as_array().unwrap().iter().map(|v| v.as_str().unwrap().to_string()).filter(|v| v.contains('/')).collect()
    };
    assert_eq!(machines(&full), machines(&small));
}
