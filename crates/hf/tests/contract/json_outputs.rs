//! 约定：--json 输出与退出码。
//!
//! 每个用例在独立沙盒中对虚构舰队运行一次，与 golden/json/ 下的金样比较。
//! - exact：抹掉沙盒路径和时间戳后逐值相等；
//! - shape：输出取决于宿主机（磁盘、已装工具等），只比较键和类型。

use serde_json::{Value, json};

use crate::harness::{Sandbox, SubTests, golden_json, scrub, shape, shape_matches};

const EXACT: &str = "exact";
const SHAPE: &str = "shape";

const CASES: &[(&[&str], &str)] = &[
    (&["fleet", "status", "--json"], EXACT),
    (&["ssh", "status", "--json"], EXACT),
    (&["ssh", "inventory", "--json"], SHAPE),
    (&["traffic", "--json"], EXACT),
    (&["latency", "status", "--json"], EXACT),
    (&["role", "ls", "--json"], EXACT),
    (&["role", "show", "ctl-linux", "--json"], EXACT),
    (&["role", "show", "vps-a", "--json"], EXACT),
    (&["role", "show", "box-mnt", "--json"], EXACT),
    (&["role", "map", "--json"], EXACT),
    (&["role", "map", "--json"], EXACT),
    (&["role", "check", "--json"], SHAPE),
    (&["role", "audit", "--json"], SHAPE),
    (&["role", "residue", "--json"], SHAPE),
    (&["node", "--json"], EXACT),
    (&["backup", "status", "--json"], SHAPE),
    (&["doctor", "--json"], SHAPE),
    (&["monitor", "--json"], EXACT),
    (&["service", "status", "--json"], EXACT),
    (&["open", "--json"], EXACT),
    (&["session", "ls", "--json"], EXACT),
    (&["route", "ls", "--json"], EXACT),
    (&["route", "--json"], EXACT),
    (&["clash", "status", "--json"], EXACT),
    (&["skill", "status", "--json"], EXACT),
    (&["rules", "status", "--json"], EXACT),
    (&["work", "trees", "--json"], EXACT),
    (&["work", "sessions", "--json"], EXACT),
    (&["status", "--json"], EXACT),
];

fn slug(argv: &[&str]) -> String {
    let joined = argv.iter().filter(|a| **a != "--json").copied().collect::<Vec<_>>().join(" ").to_lowercase();
    let mut out = String::new();
    for c in joined.chars() {
        if c.is_ascii_lowercase() || c.is_ascii_digit() {
            out.push(c);
        } else if !out.ends_with('-') {
            out.push('-');
        }
    }
    out.trim_matches('-').to_string()
}

#[test]
fn json_outputs() {
    let mut t = SubTests::default();
    for (argv, mode) in CASES {
        t.run(&argv.join(" "), || {
            let b = Sandbox::new();
            let out = b.hf(argv);
            let stdout = b.normalize(&out.stdout);
            let data = if stdout.trim().is_empty() {
                Value::Null
            } else {
                scrub(&serde_json::from_str(&stdout).unwrap_or_else(|_| panic!("输出不是 JSON：{}", &stdout[..stdout.len().min(300)])))
            };
            let actual = json!({"exit": out.code, "mode": mode, "stdout": if *mode == SHAPE { shape(&data) } else { data }});
            let expected = golden_json(&format!("json/{}.json", slug(argv)), &actual);
            if *mode == SHAPE {
                assert_eq!(actual["exit"], expected["exit"]);
                assert!(shape_matches(&expected["stdout"], &actual["stdout"]), "结构不符：\n期望 {}\n实际 {}", expected["stdout"], actual["stdout"]);
            } else {
                assert_eq!(actual, expected);
            }
        });
    }
    t.finish();
}
