//! 约定：hb derp、punch-guard、easytier、traffic 的输出与文件。
//!
//! 沙盒里用假的 tailscale、systemctl、cat、ssh 和 sudo 代替设备：ssh 按远端命令回放服务状态、证书名和守护脚本的回复，
//! 并记下推送的内容；sudo 记下守护脚本的参数摘要、操作名和标准输入的任务，再回放 home/reply 里的回复。
//! 比较 stdout、stderr、退出码、状态目录里的 derp-allow.json 与 traffic.json，以及 home 下记录的文件；
//! 期望值在 golden/snapshots/derp_traffic.json。用例在 cases/derp_traffic.json。
//! 读数时间取很久以前，“读取于 N 小时前”随运行时刻增长：比较前把小时数抹成 N。

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use regex::Regex;
use serde_json::{Value, json};

use crate::harness::{Sandbox, Snapshots, argparse_neutral};

/// 只比较这些状态文件。
const STATE_FILES: &[&str] = &["derp-allow.json", "traffic.json"];

/// “N 小时前”之类的相对时间随运行时刻变化。
fn ago_neutral(text: &str) -> String {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\d+ (秒|分钟|小时)前").unwrap()).replace_all(text, "N ${1}前").into_owned()
}

fn walk(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(dir) else { return };
    for e in entries.flatten() {
        let p = e.path();
        let Ok(meta) = std::fs::symlink_metadata(&p) else { continue };
        if meta.is_dir() {
            walk(&p, out);
        } else if p.is_file() {
            out.push(p);
        }
    }
}

#[test]
fn derp_traffic() {
    let path = crate::harness::data_dir().join("cases/derp_traffic.json");
    let cases: Vec<Value> = serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
    let mut snap = Snapshots::open("derp_traffic");
    for case in &cases {
        let b = Sandbox::new();
        for (rel, content) in case["files"].as_object().unwrap() {
            b.write(rel, content.as_str().unwrap());
        }
        let argv: Vec<&str> = case["argv"].as_array().unwrap().iter().map(|a| a.as_str().unwrap()).collect();
        let env: Vec<(&str, &str)> = case["env"].as_object().unwrap().iter().map(|(k, v)| (k.as_str(), v.as_str().unwrap())).collect();
        let out = b.run(&argv, None, &env);
        let mut paths = vec![];
        walk(&b.home, &mut paths);
        paths.extend(STATE_FILES.iter().map(|n| b.state.join(n)).filter(|p| p.is_file()));
        let files: BTreeMap<String, String> = paths
            .into_iter()
            .map(|p| {
                let rel = p.strip_prefix(&b.root).unwrap().display().to_string();
                (rel, b.normalize(&String::from_utf8_lossy(&std::fs::read(&p).unwrap())))
            })
            .collect();
        let files: Vec<Value> = files.into_iter().map(|(k, v)| json!([k, v])).collect();
        snap.check(
            case["title"].as_str().unwrap(),
            json!([out.code, ago_neutral(&b.normalize(&out.stdout)), argparse_neutral(&ago_neutral(&b.normalize(&out.stderr))), files]),
        );
    }
    snap.finish();
}
