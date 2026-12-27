//! 约定：hb traffic calibrate、traffic --refresh、easytier apply/bootstrap。
//!
//! 沿用 derp_traffic.rs 的假 ssh、sudo：sudo 回放 home/reply 作为流量脚本的回复。
//! 校准比较改写后的 fleet.toml、traffic.json（抹掉读取时间）和输出；部署比较下发的命令行与部署包解开后的文件
//! （名称、类型和内容；tar 的属主、时间与 gzip 字节随运行环境变化，不比较）。
//!
//! 用例在 cases/rcvw_easytier.json（`.b64` 结尾的文件解码后去掉后缀写入，例如发布包 zip）；
//! 期望值在 golden/snapshots/rcvw_easytier.json。

use std::io::Read;
use std::path::Path;
use std::sync::OnceLock;

use base64::Engine;
use regex::Regex;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::harness::{Sandbox, Snapshots, argparse_neutral};
use crate::cases::{content, env_of, exec, load, read_lossy, strs, walk, write_bytes};

fn scrub(text: &str) -> String {
    static TS: OnceLock<Regex> = OnceLock::new();
    TS.get_or_init(|| Regex::new(r#""(at|checked)": [0-9.]+"#).unwrap()).replace_all(text, "\"$1\": <TS>").into_owned()
}

/// 单字节 tar 条目类型的文本写法。
fn bytes_repr(b: u8) -> String {
    match b {
        b'\'' => "b\"'\"".into(),
        b'\\' => "b'\\\\'".into(),
        0x20..=0x7e => format!("b'{}'", b as char),
        b'\t' => "b'\\t'".into(),
        b'\n' => "b'\\n'".into(),
        b'\r' => "b'\\r'".into(),
        _ => format!("b'\\x{b:02x}'"),
    }
}

fn cstr(field: &[u8]) -> String {
    let end = field.iter().position(|&c| c == 0).unwrap_or(field.len());
    String::from_utf8_lossy(&field[..end]).into_owned()
}

fn octal(field: &[u8]) -> u64 {
    let s = cstr(field);
    u64::from_str_radix(s.trim_matches(|c: char| c == ' ' || c == '\0'), 8).unwrap_or(0)
}

/// 部署包解开后的条目：名称、类型、是否可执行与内容摘要；随机生成的网络密钥抹平。
fn bundle_summary(text: &str) -> String {
    let gz = base64::engine::general_purpose::STANDARD.decode(text.trim()).expect("部署包不是 base64");
    let mut tar = vec![];
    flate2::read::GzDecoder::new(&gz[..]).read_to_end(&mut tar).expect("部署包不是 gzip");
    let mut rows = vec![];
    let (mut pos, mut long_name): (usize, Option<String>) = (0, None);
    while pos + 512 <= tar.len() {
        let h = &tar[pos..pos + 512];
        if h.iter().all(|&c| c == 0) {
            break;
        }
        let size = octal(&h[124..136]) as usize;
        let typ = h[156];
        let data = &tar[pos + 512..(pos + 512 + size).min(tar.len())];
        pos += 512 + size.div_ceil(512) * 512;
        match typ {
            b'L' => {
                long_name = Some(cstr(data));
                continue;
            }
            b'x' => {
                // pax 扩展头：“长度 键=值\n”。
                for rec in String::from_utf8_lossy(data).split('\n') {
                    if let Some((_, kv)) = rec.split_once(' ')
                        && let Some(path) = kv.strip_prefix("path=")
                    {
                        long_name = Some(path.to_string());
                    }
                }
                continue;
            }
            b'g' => continue,
            _ => {}
        }
        let mut name = long_name.take().unwrap_or_else(|| {
            let (name, prefix) = (cstr(&h[0..100]), cstr(&h[345..500]));
            if &h[257..262] == b"ustar" && !prefix.is_empty() { format!("{prefix}/{name}") } else { name }
        });
        let mut typ = typ;
        if typ == 0 && name.ends_with('/') {
            typ = b'5';
        }
        if typ == b'5' {
            name = name.trim_end_matches('/').to_string();
        }
        let mode = octal(&h[100..108]);
        let is_file = typ == b'0' || typ == 0 || typ == b'7';
        let bytes: &[u8] = if is_file { data } else { b"" };
        let mut digest: String = Sha256::digest(bytes).iter().map(|b| format!("{b:02x}")).collect::<String>()[..16].to_string();
        if name == "easytier/secret" && bytes != b"s3cret" {
            digest = format!("<随机 {} 字节>", bytes.len());
        }
        let exec = if mode & 0o100 != 0 { "True" } else { "False" };
        rows.push(format!("{name} {} {exec} 0o{:o} {digest}", bytes_repr(typ), mode & 0o7));
    }
    rows.join("\n")
}

fn file_content(b: &Sandbox, path: &Path) -> String {
    static SECRET: OnceLock<Regex> = OnceLock::new();
    let name = path.file_name().unwrap().to_string_lossy();
    if name.starts_with("bundle-") {
        return bundle_summary(&read_lossy(path));
    }
    if name == "release.zip" {
        return "<zip>".into();
    }
    let mut text = read_lossy(path);
    if name == "secrets.age" {
        let re = SECRET.get_or_init(|| Regex::new(r#""easytier-secret": "[^"]*""#).unwrap());
        text = re.replace_all(&text, "\"easytier-secret\": \"<随机>\"").into_owned();
    }
    scrub(&b.normalize(&text))
}

fn run_case(data: &Value, case: &Value) -> Value {
    let b = Sandbox::new();
    for (rel, v) in case["files"].as_object().unwrap() {
        let bytes = content(data, v);
        if let Some(stem) = rel.strip_suffix(".b64") {
            let raw = base64::engine::general_purpose::STANDARD.decode(&bytes).unwrap();
            write_bytes(&b.root.join(stem), &raw, false);
        } else {
            write_bytes(&b.root.join(rel), &bytes, rel.starts_with("bin/"));
        }
    }
    let out = exec(&b, &strs(&case["argv"]), None, &env_of(&b, &case["env"]));
    let mut watched = walk(&b, &b.home);
    watched.extend(walk(&b, &b.state.join("easytier")));
    for rel in ["state/traffic.json", "config/fleet/fleet.toml", "config/fleet/secrets.age"] {
        if b.root.join(rel).is_file() {
            watched.push(rel.into());
        }
    }
    let mut files: Vec<(String, String)> =
        watched.iter().map(|rel| (rel.display().to_string(), file_content(&b, &b.root.join(rel)))).collect();
    files.sort();
    let mut stderr = out.stderr.clone();
    if stderr.contains("Traceback (most recent call last)") {
        // 把 traceback 折成一行 `hb: 说明`，与 hb 的报错方式统一。
        let last = stderr.trim_end_matches('\n').lines().last().unwrap_or("").to_string();
        stderr = format!("hb: {}\n", last.split_once(": ").map_or(last.as_str(), |(_, r)| r));
    }
    // 读取流量到输出之间可能跨过几秒。
    static AGO: OnceLock<Regex> = OnceLock::new();
    let ago = AGO.get_or_init(|| Regex::new(r"读取于 [0-9] 秒前").unwrap());
    json!([
        out.code,
        ago.replace_all(&scrub(&b.normalize(&out.stdout)), "读取于 0 秒前"),
        argparse_neutral(&b.normalize(&stderr)),
        files.iter().map(|(k, v)| json!([k, v])).collect::<Vec<_>>(),
    ])
}

#[test]
fn rcvw_easytier() {
    let data = load("rcvw_easytier");
    let mut snap = Snapshots::open("rcvw_easytier");
    for case in data["cases"].as_array().unwrap() {
        snap.check(case["title"].as_str().unwrap(), run_case(&data, case));
    }
    snap.finish();
}

#[test]
fn bundle_summary_reads_tar() {
    // 自检：tar 解析去掉目录名末尾的斜杠，条目类型按单字节的文本写法记录。
    let mut tar = vec![];
    for (name, typ, mode, body) in [("easytier/", b'5', 0o755, &b""[..]), ("easytier/secret", b'0', 0o600, b"s3cret")] {
        let mut h = [0u8; 512];
        h[..name.len()].copy_from_slice(name.as_bytes());
        h[100..107].copy_from_slice(format!("{mode:07o}").as_bytes());
        h[124..135].copy_from_slice(format!("{:011o}", body.len()).as_bytes());
        h[156] = typ;
        h[257..262].copy_from_slice(b"ustar");
        tar.extend_from_slice(&h);
        tar.extend_from_slice(body);
        tar.resize(tar.len().div_ceil(512) * 512, 0);
    }
    tar.resize(tar.len() + 1024, 0);
    let mut gz = flate2::write::GzEncoder::new(vec![], flate2::Compression::default());
    std::io::Write::write_all(&mut gz, &tar).unwrap();
    let text = base64::engine::general_purpose::STANDARD.encode(gz.finish().unwrap());
    let digest: String = Sha256::digest(b"s3cret").iter().map(|b| format!("{b:02x}")).collect();
    let empty: String = Sha256::digest(b"").iter().map(|b| format!("{b:02x}")).collect();
    assert_eq!(bundle_summary(&text), format!("easytier b'5' True 0o5 {}\neasytier/secret b'0' False 0o0 {}", &empty[..16], &digest[..16]));
}
