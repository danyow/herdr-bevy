//! role_live 用到的设施：用例文件、沙盒准备、并行执行、假 sh。
//!
//! 用例文件的格式：`blobs` 是去重后的文件内容表，用例的 `files` 是“沙盒相对路径 → blobs 下标”。
//! 内容里的占位符由 [`prepare`] 展开：`{version}` → 被测程序的版本号；`{stub:sh}` → 假 sh（见 [`FAKE_SH`]）；
//! `{now-60}` → 当前时间减 60 秒。

use std::fs;
use std::path::PathBuf;
use std::sync::Mutex;
use std::time::Duration;

use serde_json::Value;

use crate::harness::{Sandbox, Snapshots, data_dir, git_neutral, hf_version};

// ---- 用例文件 ----

/// 一份导出的用例文件：去重的文件内容表与其余数据。
pub struct Cases {
    blobs: Vec<String>,
    pub data: Value,
}

impl Cases {
    pub fn load(name: &str) -> Self {
        let path = data_dir().join("cases").join(format!("{name}.json"));
        let data: Value = serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        let blobs = data["blobs"].as_array().unwrap().iter().map(|b| b.as_str().unwrap().to_string()).collect();
        Self { blobs, data }
    }

    /// 文件表（相对路径 → blobs 下标）换成 (相对路径, 内容)。
    pub fn files(&self, table: &Value) -> Vec<(String, String)> {
        table.as_object().unwrap().iter().map(|(rel, i)| (rel.clone(), self.blobs[i.as_u64().unwrap() as usize].clone())).collect()
    }

    pub fn list(&self, key: &str) -> &Vec<Value> {
        self.data[key].as_array().unwrap_or_else(|| panic!("用例文件缺少 {key}"))
    }
}

/// 一条导出的用例：标题、参数、文件。
pub struct Case {
    pub title: String,
    pub argv: Vec<String>,
    pub files: Vec<(String, String)>,
}

pub fn load_cases(cases: &Cases, key: &str) -> Vec<Case> {
    cases
        .list(key)
        .iter()
        .map(|c| Case {
            title: c["title"].as_str().unwrap().to_string(),
            argv: strs(&c["argv"]),
            files: cases.files(&c["files"]),
        })
        .collect()
}

pub fn strs(v: &Value) -> Vec<String> {
    v.as_array().unwrap().iter().map(|a| a.as_str().unwrap().to_string()).collect()
}

pub fn refs(v: &[String]) -> Vec<&str> {
    v.iter().map(String::as_str).collect()
}

/// 展开文件内容里的占位符（`{stub:sh}`、`{version}`、`{now-60}`）。
pub fn expand_content(content: &str) -> String {
    if content == "{stub:sh}" {
        return FAKE_SH.to_string();
    }
    let mut text = content.replace("{version}", &hf_version());
    if text.contains("{now-60}") {
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs_f64() - 60.0;
        text = text.replace("{now-60}", &format!("{now}"));
    }
    text
}

/// 按文件表准备沙盒（`bin/` 下的设为可执行）。
pub fn prepare(b: &Sandbox, files: &[(String, String)]) {
    for (rel, content) in files {
        let text = expand_content(content);
        if rel.starts_with("bin/") {
            write_exec_file(b, rel, &text);
        } else {
            b.write(rel, &text);
        }
    }
}

/// 写入可执行文件（相对沙盒根）。由子进程删掉旧文件后新建并写入：本进程里别的线程同时 fork 时，
/// 子进程会继承本进程打开的写句柄，被测程序随后执行这个文件就会因 ETXTBSY（Text file busy）失败。
pub fn write_exec_file(b: &Sandbox, rel: &str, content: &str) -> PathBuf {
    let path = b.root.join(rel);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    let mut c = std::process::Command::new("/bin/sh");
    c.args(["-c", "rm -f \"$1\" && cat > \"$1\" && chmod 755 \"$1\"", "sh"]).arg(&path);
    let out = crate::harness::run_command(&mut c, Some(content), Duration::from_secs(30));
    assert_eq!(out.code, 0, "无法写入 {}：{}", path.display(), out.stderr);
    path
}

/// 并行执行（保持结果次序）：每个用例都在自己的沙盒里运行，互不影响。
pub fn par_map<T: Sync, R: Send>(items: &[T], f: impl Fn(&T) -> R + Sync) -> Vec<R> {
    let workers = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(4).clamp(2, 8);
    let next = Mutex::new(0usize);
    let results: Mutex<Vec<Option<R>>> = Mutex::new((0..items.len()).map(|_| None).collect());
    std::thread::scope(|s| {
        for _ in 0..workers {
            s.spawn(|| {
                loop {
                    let i = {
                        let mut n = next.lock().unwrap();
                        let i = *n;
                        *n += 1;
                        i
                    };
                    if i >= items.len() {
                        break;
                    }
                    let r = f(&items[i]);
                    results.lock().unwrap()[i] = Some(r);
                }
            });
        }
    });
    results.into_inner().unwrap().into_iter().map(|r| r.expect("并行用例没有结果")).collect()
}

/// 记入快照：记录里的全部文字先抹掉随宿主变化的 git 报错（见 [`git_neutral`]）。
pub fn check(snap: &mut Snapshots, title: &str, record: Value) {
    fn walk(v: Value) -> Value {
        match v {
            Value::String(s) => Value::String(git_neutral(&s)),
            Value::Array(a) => Value::Array(a.into_iter().map(walk).collect()),
            Value::Object(m) => Value::Object(m.into_iter().map(|(k, v)| (k, walk(v))).collect()),
            other => other,
        }
    }
    snap.check(title, walk(record));
}

// ---- JSON 排版 ----

/// 默认分隔符（", " 与 ": "）的 JSON，非 ASCII 原样写出，键按原有次序。
pub fn py_dumps(v: &Value) -> String {
    match v {
        Value::Array(a) => format!("[{}]", a.iter().map(py_dumps).collect::<Vec<_>>().join(", ")),
        Value::Object(m) => {
            format!(
                "{{{}}}",
                m.iter().map(|(k, v)| format!("{}: {}", serde_json::to_string(k).unwrap(), py_dumps(v))).collect::<Vec<_>>().join(", ")
            )
        }
        _ => serde_json::to_string(v).unwrap(),
    }
}

/// 键按字母排序（`sort_keys=True`）。
pub fn sort_keys(v: &Value) -> Value {
    match v {
        Value::Object(m) => {
            let mut keys: Vec<_> = m.keys().collect();
            keys.sort();
            Value::Object(keys.into_iter().map(|k| (k.clone(), sort_keys(&m[k]))).collect())
        }
        Value::Array(a) => Value::Array(a.iter().map(sort_keys).collect()),
        _ => v.clone(),
    }
}

// ---- 沙盒里的文件与 Git ----

/// 路径按组成部分比较。
pub fn path_key(rel: &str) -> Vec<String> {
    rel.split('/').map(str::to_string).collect()
}

/// `dir`（相对沙盒根）下全部文件的相对路径，跳过名为 .git 的目录；按字符串排序。
pub fn rel_files(b: &Sandbox, dir: &str) -> Vec<String> {
    let mut out = vec![];
    let mut stack = vec![b.root.join(dir)];
    while let Some(d) = stack.pop() {
        let Ok(entries) = fs::read_dir(&d) else { continue };
        for e in entries.flatten() {
            let p = e.path();
            let Ok(meta) = fs::symlink_metadata(&p) else { continue };
            if meta.is_dir() {
                if e.file_name() != ".git" {
                    stack.push(p);
                }
            } else if fs::metadata(&p).is_ok_and(|m| m.is_file()) {
                out.push(p.strip_prefix(&b.root).unwrap().display().to_string());
            }
        }
    }
    out.sort();
    out
}

/// 读沙盒内文件，不存在时为 `missing`。
pub fn read_or(b: &Sandbox, rel: &str, missing: &str) -> String {
    b.read(rel).unwrap_or_else(|| missing.to_string())
}

/// 在配置仓库 config/fleet 里运行 git（固定作者与时间）。
pub fn git_with(b: &Sandbox, date: &str, email: &str, args: &[&str]) -> String {
    let dir = b.config.join("fleet").display().to_string();
    let mut argv = vec!["-C", dir.as_str()];
    argv.extend_from_slice(args);
    let env = [
        ("GIT_AUTHOR_DATE", date),
        ("GIT_COMMITTER_DATE", date),
        ("GIT_AUTHOR_NAME", "t"),
        ("GIT_AUTHOR_EMAIL", email),
        ("GIT_COMMITTER_NAME", "t"),
        ("GIT_COMMITTER_EMAIL", email),
    ];
    b.run_bin("git", &argv, None, &env, Duration::from_secs(60)).stdout
}

pub fn has_git(b: &Sandbox) -> bool {
    b.config.join("fleet/.git").exists()
}

// ---- 假 sh ----

/// 假 sh：认出局域网网关的探测、状态与部署脚本，在 home/tick-calls 记下
/// 脚本摘要与标准输入（部署脚本才读；反斜杠与换行转义成 `\\`、`\n`），按 home/gw/<类别>.{out,err,code} 回放；其余交给 /bin/sh。
pub const FAKE_SH: &str = r#"#!/bin/sh
script=
[ "$1" = -c ] && [ $# -gt 1 ] && script=$2
case "$script" in
  *HostConfig.NetworkMode*) kind=status ;;
  *'docker run -d --name hf-tailnet-gw'*) kind=deploy ;;
  *'ip -4 route show table main default'*) kind=detect ;;
  *) exec /bin/sh "$@" ;;
esac
data=
if [ $kind = deploy ]; then data=$(cat; printf x); data=${data%x}; fi
hash=$(printf '%s' "$script" | { sha256sum 2>/dev/null || shasum -a 256; } | cut -c1-16)
enc=$(printf '%s' "$data" | awk 'BEGIN { ORS = "" } { gsub(/\\/, "\\\\"); if (NR > 1) print "\\n"; print }')
case "$data" in *'
') enc="$enc\\n" ;; esac
printf 'sh %s %s %s\n' "$kind" "$hash" "$enc" >> "$HOME/tick-calls"
base="$HOME/gw/$kind"
[ -f "$base.out" ] && cat "$base.out"
[ -f "$base.err" ] && cat "$base.err" >&2
[ -f "$base.code" ] && exit "$(cat "$base.code")"
exit 0
"#;
