//! 约定：会改动会话、挂载与 tailnet 的子命令。
//!
//! - `session_write`：`hb session new/mount/start/stop/restart/delete/rename`、`hb session-machines` 设置挂载、
//!   `hb session-route` 设置线路、`hb herdr <会话>` 打开会话与 `hb tailscale up`（用例在 cases/session_write.json）。
//!   假的 herdr 把会话与入口状态记在沙盒文件里（按 HB_FAKE_MACHINE 区分机器），只记录会改动状态的调用；
//!   假的 hc 在本机执行 `hc exec` 的脚本。配置仓库的提交时间固定，提交哈希因此固定；挂载待办里的标识与耗时比较前抹平。
//! - `open_write`：rules 复杂模板（桩与比较方式沿用 services.rs，
//!   用例在 cases/session_write_open.json）；需要 Herdr socket 的场景由测试线程应答（[`FakeSocket`]）。
//! - `open_forward_session`、`open_forward_rebuild`：`hb open` 打开远端服务与常驻 `hb forward`，转发到测试线程里的回显服务。
//!
//! 桩都是 sh/awk；桩需要的 socket（tailscaled 的 unix socket、假 ssh 的端口转发）
//! 由测试线程按桩写下的请求建立（见 [`SockBinder`]、[`Forwarder`]）。
//! 期望值在 golden/snapshots/session_write*.json。

use std::collections::BTreeMap;
use std::fs;
use std::io::{Read, Write};
use std::net::{Shutdown, TcpListener, TcpStream};
use std::os::unix::net::UnixListener;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use regex::Regex;
use serde_json::{Value, json};

use crate::harness::{Sandbox, Snapshots, argparse_neutral, hf_bin, run_command};
use crate::session::{FakeSocket, git, has_part, is_file, load_cases, log_neutral, put, read_text, rglob, s, strings};

/// 假 herdr：会话（每行“名称<TAB>是否运行”）记在 $FAKE_ROOT/herdr-<机器>.state，入口记在
/// ${XDG_STATE_HOME:-$FAKE_ROOT/plain}/fake-profiles.json；会改动状态的调用写进 $FAKE_ROOT/calls.log（沙盒根换成 <R>）。
const FAKE_HERDR: &str = r#"#!/bin/sh
root=$FAKE_ROOT
machine=${HB_FAKE_MACHINE-}
xdg=${XDG_STATE_HOME-}
log() {
  printf '%s\n' "$1" | R="$root" awk 'BEGIN { r = ENVIRON["R"] } { o = ""; s = $0; while ((i = index(s, r)) > 0) { o = o substr(s, 1, i - 1) "<R>"; s = substr(s, i + length(r)) } print o s }' >> "$root/calls.log"
}
# 扁平的 JSON（对象或对象数组，值为字符串或布尔）→ 每个键值一行“键<TAB>值”，每个对象结束时一行“-”；字符串保持 JSON 转义。
flat() {
  awk 'BEGIN { RS = "\001" } {
    s = $0; n = length(s); i = 1; key = ""
    while (i <= n) {
      c = substr(s, i, 1)
      if (c == "\"") {
        j = i + 1; v = ""
        while (j <= n) { d = substr(s, j, 1); if (d == "\\") { v = v d substr(s, j + 1, 1); j += 2; continue } if (d == "\"") break; v = v d; j++ }
        i = j + 1
        if (key == "") key = v; else { print key "\t" v; key = "" }
        continue
      }
      if (c == "}") print "-"
      if (substr(s, i, 4) == "true") { print key "\ttrue"; key = ""; i += 4; continue }
      if (substr(s, i, 5) == "false") { print key "\tfalse"; key = ""; i += 5; continue }
      i++
    }
  }'
}
sfile="$root/herdr-${machine:-local}.state"
def='{"default": false, "main": true, "work": false}'
load() { if [ -e "$sfile" ]; then cat "$sfile"; else printf '%s' "${FAKE_SESSIONS-$def}" | flat | grep -v '^-$'; fi; }
get() { load | N="$1" awk -F '\t' '$1 == ENVIRON["N"] { print $2; f = 1 } END { exit !f }'; }
put() { load | N="$1" V="$2" awk -F '\t' '$1 == ENVIRON["N"] { if (ENVIRON["V"] == "-") next; $0 = $1 "\t" ENVIRON["V"]; f = 1 } { print } END { if (!f && ENVIRON["V"] != "-") print ENVIRON["N"] "\t" ENVIRON["V"] }' > "$sfile.tmp"; mv "$sfile.tmp" "$sfile"; }
if [ "$1 $2" = "session list" ]; then
  load | awk -F '\t' 'BEGIN { printf "{\"sessions\": [" } { printf "%s{\"name\": \"%s\", \"socket_path\": \"/nonexistent/%s\", \"running\": %s}", (NR > 1 ? ", " : ""), $1, $1, $2 } END { print "]}" }'
elif [ $# -eq 2 ] && [ "$1" = server ] && [ "$2" = reload-config ]; then
  log "herdr[$machine] reload-config ${HERDR_SOCKET_PATH-}"
elif [ "$1" = server ]; then
  log "herdr[$machine] server session=${HERDR_SESSION-}"
  if [ -z "${FAKE_SERVER_FAIL-}" ]; then
    [ -n "${HERDR_SESSION+x}" ] || exit 1
    put "$HERDR_SESSION" true
  fi
elif [ "$1 $2" = "session stop" ] || [ "$1 $2" = "session delete" ] || [ "$1 $2" = "session attach" ]; then
  log "herdr[$machine] $* xdg=$xdg state=${HB_STATE_DIR-}"
  [ $# -ge 3 ] || exit 1
  name=$3
  st=$(get "$name") || { echo "error: session $name not found" >&2; exit 1; }
  case "$2" in
  stop)
    if [ -n "${FAKE_STOP_FAIL-}" ]; then echo "stop refused" >&2; exit 2; fi
    put "$name" false; echo stopped;;
  delete)
    if [ "$st" = true ]; then echo "session is running" >&2; exit 1; fi
    put "$name" -;;
  *) put "$name" "$st";;
  esac
elif [ "$1" = machine ]; then
  pfile="${xdg:-$root/plain}/fake-profiles.json"
  if [ -e "$pfile" ]; then profiles=$(cat "$pfile"); else profiles=${FAKE_PROFILES-[]}; fi
  if [ "$2" = list ]; then
    if [ -n "${FAKE_LIST_FAIL-}" ]; then echo '  machine list exploded  ' >&2; exit 3; fi
  else
    log "herdr[$machine] $* xdg=$xdg"
    if [ "$2" = add ]; then case "$3" in *fail*) echo "cannot connect to $3" >&2; exit 1;; esac; fi
  fi
  new=$(printf '%s' "$profiles" | flat | OP="$2" ID="$3" A5="$5" A7="$7" awk -F '\t' '
    function esc(s,   o, i, c) {
      o = ""
      for (i = 1; i <= length(s); i++) {
        c = substr(s, i, 1)
        if (c == "\\" || c == "\"") o = o "\\" c; else if (c == "\n") o = o "\\n"; else if (c == "\t") o = o "\\t"; else if (c == "\r") o = o "\\r"; else o = o c
      }
      return o
    }
    BEGIN { n = 0 }
    $0 == "-" { n++; next }
    { rec[n, $1] = $2 }
    END {
      op = ENVIRON["OP"]; id = ENVIRON["ID"]
      if (op == "add") { rec[n, "id"] = "p" (n + 10); rec[n, "label"] = esc(ENVIRON["A5"]); rec[n, "target"] = esc(id); rec[n, "session"] = esc(ENVIRON["A7"]); rec[n, "enabled"] = "true"; n++ }
      out = ""
      for (i = 0; i < n; i++) {
        if (rec[i, "id"] == id) {
          if (op == "remove") continue
          if (op == "rename") rec[i, "label"] = esc(ENVIRON["A5"])
          if (op == "disable") rec[i, "enabled"] = "false"
        }
        out = out (out == "" ? "" : ", ") sprintf("{\"id\": \"%s\", \"label\": \"%s\", \"target\": \"%s\", \"session\": \"%s\", \"enabled\": %s}", rec[i, "id"], rec[i, "label"], rec[i, "target"], rec[i, "session"], rec[i, "enabled"])
      }
      printf "[%s]", out
    }')
  if [ "$2" = list ]; then
    if [ -n "${FAKE_LIST_RAW-}" ]; then printf '%s\n' "$FAKE_LIST_RAW"; else printf '{"machines": %s}\n' "$new"; fi
    exit 0
  fi
  mkdir -p "$(dirname "$pfile")"
  printf '%s' "$new" > "$pfile"
elif [ "$1 $2" = "api snapshot" ]; then
  echo '{}'
else
  exit 1
fi
"#;

/// 假 hc：machine ls 报告各机器状态；exec 记下脚本的最后一行（比较前截到 160 个字符），在本机执行并告诉假 herdr 是哪台机器。
const FAKE_HC: &str = r#"#!/bin/sh
case "$1 $2" in
"machine ls") echo '{"machines": [{"name": "mac-arm", "state": "connected"}, {"name": "box-mnt", "state": "offline"}]}';;
"exec --on")
  m=$3; shift 5
  [ "$1" = -i ] && shift
  eval "last=\${$#}"
  line=$(printf '%s' "$last" | tail -n 1)
  printf 'hc exec --on %s %s\n' "$m" "$line" >> "$FAKE_ROOT/calls.log"
  HB_FAKE_MACHINE=$m PATH="$FAKE_ROOT/bin/remote:$PATH" exec "$@";;
*) exit 1;;
esac
"#;

/// 假 herdr-app：调用记成 JSON 数组；ls 列出 space，其余操作回 FAKE_DO。
const FAKE_APP: &str = r#"#!/bin/sh
j=""
for a in "$@"; do
  e=$(A="$a" awk 'BEGIN { s = ENVIRON["A"]; o = ""; for (i = 1; i <= length(s); i++) { c = substr(s, i, 1); if (c == "\\" || c == "\"") o = o "\\" c; else if (c == "\n") o = o "\\n"; else if (c == "\t") o = o "\\t"; else o = o c } printf "%s", o }')
  j="$j${j:+, }\"$e\""
done
printf 'herdr-app [%s]\n' "$j" >> "$FAKE_ROOT/calls.log"
if [ "$1" = ls ]; then
  if [ -n "${FAKE_SPACES+x}" ]; then printf '%s\n' "$FAKE_SPACES"; else echo '{"spaces": [{"id": "s1", "name": "Herdr 会话", "machine": "mac"}, {"id": "s2", "name": "Herdr 会话", "machine": ""}]}'; fi
elif [ -n "${FAKE_DO+x}" ]; then printf '%s\n' "$FAKE_DO"
else echo '{"ok": true}'
fi
"#;

/// userspace 模式：hb keep 起 tailscaled，这里请测试线程在 --socket 指定的位置建出 socket（见 [`SockBinder`]）。
const FAKE_KEEP: &str = r#"#!/bin/sh
echo "hb $*" >> "$FAKE_ROOT/calls.log"
for a in "$@"; do
  case "$a" in
  --socket=*)
    s=${a#--socket=}
    printf '%s\n' "$s" > "$FAKE_ROOT/bind.tmp"; mv "$FAKE_ROOT/bind.tmp" "$FAKE_ROOT/bind.req"
    i=0; while [ ! -S "$s" ] && [ $i -lt 500 ]; do sleep 0.01; i=$((i+1)); done;;
  esac
done
"#;

/// 测试线程按桩写下的 $FAKE_ROOT/bind.req 在指定路径建 unix socket。
struct SockBinder {
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl SockBinder {
    fn start(root: &Path) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let (stop2, req) = (stop.clone(), root.join("bind.req"));
        let thread = std::thread::spawn(move || {
            let mut held = vec![];
            while !stop2.load(Ordering::Relaxed) {
                if let Ok(path) = fs::read_to_string(&req) {
                    let _ = fs::remove_file(&req);
                    if let Ok(l) = UnixListener::bind(path.trim_end_matches('\n')) {
                        held.push(l);
                    }
                }
                std::thread::sleep(Duration::from_millis(5));
            }
        });
        Self { stop, thread: Some(thread) }
    }
}

impl Drop for SockBinder {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

// ---- 会话、挂载与 tailnet ----

const GIT_ENV: &[(&str, &str)] = &[("GIT_AUTHOR_DATE", "2026-01-01T00:00:00Z"), ("GIT_COMMITTER_DATE", "2026-01-01T00:00:00Z")];

fn re(cell: &'static OnceLock<Regex>, pattern: &str) -> &'static Regex {
    cell.get_or_init(|| Regex::new(pattern).unwrap())
}

fn seconds_neutral(text: &str) -> String {
    static RE: OnceLock<Regex> = OnceLock::new();
    re(&RE, r"（\d+\.\d\d 秒）").replace_all(text, "（S 秒）").into_owned()
}

const TIMES: &[&str] = &["saved_at", "save_seconds", "seconds", "finished_at", "retry_at", "pulled", "at", "queued_at", "updated_at"];

fn ids(text: &str) -> String {
    static RE: OnceLock<Regex> = OnceLock::new();
    re(&RE, r"\b[0-9a-f]{32}\b").replace_all(text, "<ID>").into_owned()
}

/// 挂载待办里的标识换成 <ID>，耗时与时间换成 0。
fn scrub_ids(v: &Value) -> Value {
    match v {
        Value::Object(m) => {
            Value::Object(m.iter().map(|(k, v)| (ids(k), if TIMES.contains(&k.as_str()) { json!(0) } else { scrub_ids(v) })).collect())
        }
        Value::Array(a) => Value::Array(a.iter().map(scrub_ids).collect()),
        Value::String(t) => json!(ids(t)),
        _ => v.clone(),
    }
}

/// 文件内容：config apply 生成的部署密钥每次不同，只比较其余内容；JSON 文件抹掉标识与时间（保留键的顺序）。
fn file_text(b: &Sandbox, p: &Path) -> String {
    static KEYS: OnceLock<Regex> = OnceLock::new();
    let keys = re(&KEYS, r"(?s)-----BEGIN OPENSSH PRIVATE KEY-----.*?-----END OPENSSH PRIVATE KEY-----|ssh-ed25519 AAAA\S+");
    let text = keys.replace_all(&b.normalize(&read_text(p)), "<KEY>").into_owned();
    if p.extension().is_some_and(|x| x == "json")
        && let Ok(v) = serde_json::from_str::<Value>(&text)
    {
        return serde_json::to_string(&scrub_ids(&v)).unwrap();
    }
    text
}

/// 预置文件：标记换成桩，`{now-N}` 换成 N 秒前的时间戳，换过的值记进 `times`。
fn stub_content(content: &str, times: &mut Vec<(String, String)>) -> String {
    static NOW: OnceLock<Regex> = OnceLock::new();
    match content {
        "@FAKE_HERDR" => return FAKE_HERDR.into(),
        "@FAKE_HC" => return FAKE_HC.into(),
        "@FAKE_APP" => return FAKE_APP.into(),
        "@FAKE_KEEP" => return FAKE_KEEP.into(),
        _ => {}
    }
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs_f64();
    re(&NOW, r"\{now-(\d+)\}")
        .replace_all(content, |c: &regex::Captures| {
            let value = format!("{}", (now - c[1].parse::<f64>().unwrap()).floor() as i64);
            times.push((value.clone(), c[0].to_string()));
            value
        })
        .into_owned()
}

/// 按当前时间写入的 key 设置时间换回 `{now-N}`；它进了配置仓库，提交哈希也随之每次不同，
/// 这时把仓库里的提交（及输出中的缩写）按新旧顺序换成 <COMMIT0>、<COMMIT1>…。
fn time_neutral(text: &str, times: &[(String, String)], commits: &[String]) -> String {
    static HEX: OnceLock<Regex> = OnceLock::new();
    let mut text = text.to_string();
    for (value, placeholder) in times {
        text = Regex::new(&format!(r"\b{value}\b")).unwrap().replace_all(&text, placeholder.as_str()).into_owned();
    }
    if commits.is_empty() {
        return text;
    }
    re(&HEX, r"\b[0-9a-f]{7,40}\b")
        .replace_all(&text, |c: &regex::Captures| match commits.iter().position(|h| h.starts_with(&c[0])) {
            Some(i) => format!("<COMMIT{i}>"),
            None => c[0].to_string(),
        })
        .into_owned()
}

/// hc 记下的脚本末行截到 160 个字符。
fn calls_text(raw: &str) -> String {
    raw.split_inclusive('\n')
        .map(|line| {
            let Some(rest) = line.strip_prefix("hc exec --on ") else { return line.to_string() };
            let body = rest.strip_suffix('\n').unwrap_or(rest);
            let (machine, script) = body.split_once(' ').unwrap_or((body, ""));
            let end = if line.ends_with('\n') { "\n" } else { "" };
            format!("hc exec --on {machine} {}{end}", script.chars().take(160).collect::<String>())
        })
        .collect()
}

struct Run {
    code: i32,
    stdout: String,
    stderr: String,
}

fn run(b: &Sandbox, argv: &[String], env: &[(String, String)]) -> Run {
    let argv: Vec<&str> = argv.iter().map(String::as_str).collect();
    let env: Vec<(&str, &str)> = env.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect();
    let out = b.run(&argv, Some(""), &env);
    Run { code: out.code, stdout: b.normalize(&out.stdout), stderr: argparse_neutral(&b.normalize(&out.stderr)) }
}

fn session_case(case: &Value) -> Value {
    let b = Sandbox::new();
    let mut env: Vec<(String, String)> = GIT_ENV.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect();
    env.push(("FAKE_ROOT".into(), b.root_str()));
    for (k, v) in case["env"].as_object().unwrap() {
        env.retain(|(x, _)| x != k);
        env.push((k.clone(), b.expand(s(v))));
    }
    // macOS 用 osascript 打开终端；放一个成功的桩，Linux 上的终端桩在用例里。
    if cfg!(target_os = "macos") {
        put(&b, "bin/osascript", "#!/bin/sh\nexit 0\n", true);
    }
    let files = case["files"].as_object().unwrap();
    let mut times = vec![];
    for (rel, content) in files {
        if rel != "remote" {
            put(&b, rel, &stub_content(s(content), &mut times), rel.starts_with("bin/") || rel.contains("/bin/"));
            if s(content) == "@FAKE_HC" {
                // 远端会话启动经 `hb internal herdr-start`：假 hc 执行远端脚本时 PATH 前面多一个 bin/remote，
                // 那里的 hb 只执行内部子命令；不放进本机 PATH，免得改变本机 hb 认出自身路径的结果。
                put(&b, "bin/remote/hb", &crate::harness::internal_hf_stub(), true);
            }
        }
    }
    let fleet = b.config.join("fleet");
    let fleet_s = fleet.display().to_string();
    if case["repo"].as_bool().unwrap() {
        let g = ["-C", fleet_s.as_str(), "-c", "user.name=t", "-c", "user.email=t@x"];
        git(&b, &[&g[..], &["init", "-q", "-b", "main"]].concat(), &[]);
        git(&b, &[&g[..], &["add", "-A"]].concat(), &[]);
        git(&b, &[&g[..], &["commit", "-q", "-m", "init"]].concat(), GIT_ENV);
        if files.contains_key("remote") {
            let origin = b.root.join("origin.git").display().to_string();
            git(&b, &["init", "-q", "--bare", &origin], &[]);
            git(&b, &[&g[..], &["remote", "add", "origin", &origin]].concat(), &[]);
            git(&b, &[&g[..], &["push", "-q", "-u", "origin", "main"]].concat(), &[]);
        }
    }
    let _binder = files.values().any(|v| v == "@FAKE_KEEP").then(|| SockBinder::start(&b.root));
    for pre in case["pre"].as_array().unwrap() {
        run(&b, &strings(pre), &env);
    }
    fs::write(b.root.join("calls.log"), "").unwrap();
    let argv = strings(&case["argv"]);
    let r = run(&b, &argv, &env);
    let mut out = seconds_neutral(&r.stdout);
    let err = log_neutral(&seconds_neutral(&r.stderr));
    let mut watched: Vec<PathBuf> = rglob(&b.home);
    watched.extend(rglob(&b.state).into_iter().filter(|p| p.extension().is_some_and(|x| x == "json")));
    watched.extend(rglob(&b.config).into_iter().filter(|p| !has_part(p.strip_prefix(&b.config).unwrap(), ".git")));
    let mut files_after: Vec<(String, String)> = watched
        .iter()
        .filter(|p| is_file(p) && !has_part(p, "herdr-clients"))
        .map(|p| (p.strip_prefix(&b.root).unwrap().display().to_string(), file_text(&b, p)))
        .collect();
    files_after.sort();
    let mut clients: Vec<String> = rglob(&b.state)
        .into_iter()
        .filter(|p| has_part(p, "herdr-clients") && !p.file_name().unwrap().to_string_lossy().ends_with(".lock"))
        .map(|p| p.strip_prefix(&b.state).unwrap().display().to_string())
        .collect();
    clients.sort();
    let log = if fleet.join(".git").exists() {
        git(&b, &["-C", &fleet_s, "log", "--format=%H|%s|%an|%ae", "--stat"], &[])
    } else {
        String::new()
    };
    let mut calls = b.normalize(&calls_text(&fs::read_to_string(b.root.join("calls.log")).unwrap_or_default()));
    if argv[0] == "session-machines" || argv[0] == "session-route" {
        static NOTES: OnceLock<Regex> = OnceLock::new();
        static NOTES_JSON: OnceLock<Regex> = OnceLock::new();
        // 本机挂载与配置分发在两个线程里并行，调用的先后不固定。
        let mut lines: Vec<&str> = calls.split_inclusive('\n').collect();
        lines.sort();
        calls = lines.concat();
        // 两个线程都可能先生成 ~/.ssh/hf_config，生成说明落在哪一边随时序而定：比较前去掉。
        out = re(&NOTES, r"(?m)^(已更新 \S+/\.ssh/hf_config|已在 \S+/\.ssh/config 开头加入 Include hf_config)\n")
            .replace_all(&out, "")
            .into_owned();
        let notes = re(&NOTES_JSON, r#""(已更新 [^"]+/\.ssh/hf_config|已在 [^"]+/\.ssh/config 开头加入 Include hf_config)", ?"#);
        for (_, v) in files_after.iter_mut() {
            *v = notes.replace_all(v, "").into_owned();
        }
    }
    if argv[0] == "herdr" && r.code == 0 {
        // 打开 Herdr 之前打印的说明不比较；
        // 入口的增删由调用记录比较。
        out = String::new();
    }
    let commits: Vec<String> = if !times.is_empty() && fleet.join(".git").exists() {
        git(&b, &["-C", &fleet_s, "rev-list", "--all"], &[]).lines().map(String::from).collect()
    } else {
        vec![]
    };
    let tn = |text: &str| time_neutral(text, &times, &commits);
    let files_after: Vec<(String, String)> = files_after.into_iter().map(|(k, v)| (k, tn(&v))).collect();
    json!([r.code, tn(&out), tn(&err), files_after, clients, tn(&log), tn(&calls)])
}

#[test]
fn session_write() {
    let mut snap = Snapshots::open("session_write");
    for case in load_cases("session_write").as_array().unwrap() {
        // 这几条模拟带 systemd 的 Linux 节点，按 /run/systemd/system 判断，macOS 上造不出来。
        if cfg!(target_os = "macos") && ["tailscale up 系统服务", "tailscale up 系统服务登录失败", "tailscale up 远端"].contains(&s(&case["title"])) {
            snap.skip(s(&case["title"]));
            continue;
        }
        snap.check(s(&case["title"]), session_case(case));
    }
    snap.finish();
}

// ---- rules 复杂模板 ----

/// traceback 只保留最后一行（错误类型与说明），写成 `hb: …`。
fn ow_traceback(err: &str) -> String {
    if !err.contains("Traceback (most recent call last)") {
        return err.to_string();
    }
    format!("hb: {}\n", err.trim_end_matches('\n').lines().last().unwrap_or(""))
}

/// 假 Herdr socket 的应答。
fn ow_reply(method: &str, params: &Value) -> Value {
    match method {
        "session.snapshot" => json!({"result": {"snapshot": {"panes": [{"pane_id": "p1"}, {"pane_id": "p2"}, {"pane_id": "p3"}]}}}),
        "tab.create" => match params.get("label").and_then(Value::as_str) {
            Some("notab") => json!({"result": null}),
            Some("err") => json!({"error": {"code": "bad_request", "message": "不行"}}),
            _ => {
                let ws = params.get("workspace_id").filter(|v| truthy(v)).cloned().unwrap_or(json!(""));
                json!({"result": {"tab": {"tab_id": "tab9", "workspace_id": ws}}})
            }
        },
        _ => json!({"error": {"code": "unknown", "message": method}}),
    }
}

fn truthy(v: &Value) -> bool {
    match v {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64() != Some(0.0),
        Value::String(x) => !x.is_empty(),
        Value::Array(a) => !a.is_empty(),
        Value::Object(m) => !m.is_empty(),
    }
}

/// 比较的文件：home、state/forwards.json 与配置目录（不含 .git）下的文件（符号链接记目标），
/// 以及假 socket 收到的请求。
fn ow_case(case: &Value) -> Value {
    let b = Sandbox::new();
    for (rel, content) in case["files"].as_object().unwrap() {
        let content = s(content);
        put(&b, rel, content, rel.starts_with("bin/") || content.starts_with("#!"));
    }
    let server = case["herdr"]
        .as_bool()
        .unwrap()
        .then(|| FakeSocket::start(&b.root.join("sessions/main/herdr.sock"), Box::new(|m: &str, p: &Value| ow_reply(m, p))));
    let argv: Vec<String> = strings(&case["argv"]).iter().map(|a| b.expand(a)).collect();
    let env: Vec<(String, String)> = case["env"].as_object().unwrap().iter().map(|(k, v)| (k.clone(), b.expand(s(v)))).collect();
    let argv_ref: Vec<&str> = argv.iter().map(String::as_str).collect();
    let env_ref: Vec<(&str, &str)> = env.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect();
    let out = b.run(&argv_ref, None, &env_ref);
    let requests: Vec<String> = server.map(FakeSocket::close).unwrap_or_default().iter().map(|r| b.normalize(r)).collect();
    let mut watched: Vec<PathBuf> = rglob(&b.home);
    watched.push(b.state.join("forwards.json"));
    watched.extend(rglob(&b.config).into_iter().filter(|p| !has_part(p.strip_prefix(&b.config).unwrap(), ".git")));
    let mut after: Vec<(String, String)> = watched
        .iter()
        .filter_map(|p| {
            let link = fs::symlink_metadata(p).ok()?.file_type().is_symlink();
            if !link && !is_file(p) {
                return None;
            }
            let rel = p.strip_prefix(&b.root).unwrap().display().to_string();
            let text = if link { format!("link:{}", fs::read_link(p).unwrap().display()) } else { b.normalize(&read_text(p)) };
            Some((rel, text))
        })
        .collect();
    after.sort();
    json!([out.code, b.normalize(&out.stdout), ow_traceback(&argparse_neutral(&b.normalize(&out.stderr))), after, requests])
}

#[test]
fn open_write() {
    let mut snap = Snapshots::open("session_write_open");
    for case in load_cases("session_write_open").as_array().unwrap() {
        snap.check(s(&case["title"]), ow_case(case));
    }
    snap.finish();
}

// ---- open 远端与常驻 forward：本地 TCP 服务 ----

/// 假 ssh：记下参数；带 -L 时请测试线程在本地端口上转发到远端端口（见 [`Forwarder`]），然后一直运行到被结束。
const OW_SSH: &str = r#"#!/bin/sh
echo "ssh $*" >> "$HOME/ssh.log"
if [ -e "$HOME/ssh.fail" ]; then
  case "$*" in *"$(cat "$HOME/ssh.fail")"*) echo "Connection timed out during banner exchange" >&2; exit 255;; esac
fi
spec=""
while [ $# -gt 0 ]; do [ "$1" = "-L" ] && spec="$2"; shift; done
[ -n "$spec" ] || exit 255
d="$HOME/../fwd"; mkdir -p "$d"
printf '%s\n' "$spec" > "$d/$$.tmp"; mv "$d/$$.tmp" "$d/$$.req"
i=0; while [ ! -e "$d/$$.ok" ] && [ ! -e "$d/$$.err" ] && [ $i -lt 1000 ]; do sleep 0.01; i=$((i+1)); done
[ -e "$d/$$.ok" ] || { cat "$d/$$.err" >&2; exit 1; }
exec sleep 86400
"#;

fn alive(pid: i32) -> bool {
    crate::harness::running(pid as u32)
}

fn pump(mut from: TcpStream, mut to: TcpStream) {
    let mut buf = [0u8; 65536];
    loop {
        match from.read(&mut buf) {
            Ok(0) | Err(_) => break,
            Ok(n) => {
                if to.write_all(&buf[..n]).is_err() {
                    break;
                }
            }
        }
    }
    let _ = to.shutdown(Shutdown::Write);
}

/// 测试线程里的端口转发：假 ssh 在 <沙盒>/fwd/<pid>.req 写下 `-L` 的参数，这里监听本地端口、把连接转到远端端口，
/// 假 ssh 进程退出后关闭端口。misc_rest_open 也用它。
pub(crate) struct Forwarder {
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl Forwarder {
    pub(crate) fn start(dir: PathBuf) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let stop2 = stop.clone();
        let thread = std::thread::spawn(move || {
            let mut workers = vec![];
            while !stop2.load(Ordering::Relaxed) {
                for e in fs::read_dir(&dir).into_iter().flatten().flatten() {
                    let name = e.file_name().to_string_lossy().to_string();
                    let Some(pid) = name.strip_suffix(".req").and_then(|p| p.parse::<i32>().ok()) else { continue };
                    let spec = fs::read_to_string(e.path()).unwrap_or_default();
                    let _ = fs::remove_file(e.path());
                    let (dir, stop) = (dir.clone(), stop2.clone());
                    workers.push(std::thread::spawn(move || Self::serve(&dir, pid, spec.trim(), &stop)));
                }
                std::thread::sleep(Duration::from_millis(5));
            }
            for w in workers {
                let _ = w.join();
            }
        });
        Self { stop, thread: Some(thread) }
    }

    fn serve(dir: &Path, pid: i32, spec: &str, stop: &AtomicBool) {
        let parts: Vec<&str> = spec.split(':').collect();
        let (lport, rport) = (parts[1].to_string(), parts[3].parse::<u16>().unwrap());
        // 旧的转发进程刚被结束时端口可能还没放开，稍等重试。
        let deadline = Instant::now() + Duration::from_secs(3);
        let listener = loop {
            match TcpListener::bind(format!("127.0.0.1:{lport}")) {
                Ok(l) => break l,
                Err(e) if Instant::now() > deadline => {
                    let _ = fs::write(dir.join(format!("{pid}.err")), format!("{e}\n"));
                    return;
                }
                Err(_) => std::thread::sleep(Duration::from_millis(20)),
            }
        };
        listener.set_nonblocking(true).unwrap();
        fs::write(dir.join(format!("{pid}.ok")), "").unwrap();
        while !stop.load(Ordering::Relaxed) && alive(pid) {
            match listener.accept() {
                Ok((c, _)) => {
                    c.set_nonblocking(false).unwrap();
                    let Ok(r) = TcpStream::connect(("127.0.0.1", rport)) else { continue };
                    let (c2, r2) = (c.try_clone().unwrap(), r.try_clone().unwrap());
                    std::thread::spawn(move || pump(c, r));
                    std::thread::spawn(move || pump(r2, c2));
                }
                Err(_) => std::thread::sleep(Duration::from_millis(5)),
            }
        }
    }
}

impl Drop for Forwarder {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

/// 本地 TCP 服务：回显收到的数据并加前缀，充当远端节点上的网页服务。
struct Echo {
    port: u16,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl Echo {
    fn start() -> Self {
        let server = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = server.local_addr().unwrap().port();
        server.set_nonblocking(true).unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let stop2 = stop.clone();
        let thread = std::thread::spawn(move || {
            while !stop2.load(Ordering::Relaxed) {
                match server.accept() {
                    Ok((mut conn, _)) => {
                        conn.set_nonblocking(false).unwrap();
                        std::thread::spawn(move || {
                            let mut buf = [0u8; 65536];
                            if let Ok(n) = conn.read(&mut buf)
                                && n > 0
                            {
                                let _ = conn.write_all(&[b"echo:", &buf[..n]].concat());
                            }
                        });
                    }
                    Err(_) => std::thread::sleep(Duration::from_millis(5)),
                }
            }
        });
        Self { port, stop, thread: Some(thread) }
    }
}

impl Drop for Echo {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

/// 互不相同的空闲端口：同时占住再一起放开，逐个取时偶尔会两次拿到同一个。
fn free_ports<const N: usize>() -> [u16; N] {
    let held = [(); N].map(|_| TcpListener::bind("127.0.0.1:0").unwrap());
    held.each_ref().map(|l| l.local_addr().unwrap().port())
}

fn roundtrip(port: u16) -> String {
    let attempt = || -> std::io::Result<String> {
        let mut sock = TcpStream::connect_timeout(&([127, 0, 0, 1], port).into(), Duration::from_secs(10))?;
        sock.set_read_timeout(Some(Duration::from_secs(10)))?;
        sock.write_all(b"hi")?;
        sock.shutdown(Shutdown::Write)?;
        let mut data = vec![];
        sock.read_to_end(&mut data)?;
        Ok(String::from_utf8_lossy(&data).into_owned())
    };
    attempt().unwrap_or_else(|e| {
        let kind = match e.kind() {
            std::io::ErrorKind::ConnectionRefused => "ConnectionRefusedError",
            std::io::ErrorKind::ConnectionReset => "ConnectionResetError",
            std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock => "TimeoutError",
            _ => "OSError",
        };
        format!("连接失败：{kind}")
    })
}

fn port_open(port: u16) -> bool {
    TcpStream::connect_timeout(&([127, 0, 0, 1], port).into(), Duration::from_secs(1)).is_ok()
}

fn wait(timeout: f64, mut check: impl FnMut() -> bool) -> bool {
    let deadline = Instant::now() + Duration::from_secs_f64(timeout);
    while Instant::now() < deadline {
        if check() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    false
}

/// 本次运行随机分到的端口换成占位符。
fn port_neutral(text: &str, ports: &BTreeMap<&str, u16>) -> String {
    let mut text = text.to_string();
    for (name, port) in ports {
        text = Regex::new(&format!(r"\b{port}\b")).unwrap().replace_all(&text, format!("<{}>", name.to_uppercase())).into_owned();
    }
    text
}

fn open_fleet(ports: &BTreeMap<&str, u16>) -> String {
    let mut fleet = s(&load_cases("session_write_forward")["fleet"]).to_string();
    for (name, port) in ports {
        fleet = fleet.replace(&format!("{{{name}}}"), &port.to_string());
    }
    fleet
}

fn ports(echo: &Echo) -> BTreeMap<&'static str, u16> {
    let [lp1, lp2, lp3] = free_ports();
    BTreeMap::from([("echo", echo.port), ("lp1", lp1), ("lp2", lp2), ("lp3", lp3)])
}

fn kill_groups(pids: &[i32], sig: i32) {
    for pid in pids {
        unsafe { libc::killpg(*pid, sig) };
    }
}

/// 在同一个沙盒里依次打开、复用、停止远端服务，记录输出、转发效果、forwards.json 与进程清理。
fn forward_session(ports: &BTreeMap<&str, u16>) -> Vec<Value> {
    let b = Sandbox::new();
    let tools = load_cases("session_write_forward")["tools"].clone();
    for (rel, content) in tools.as_object().unwrap() {
        put(&b, rel, s(content), true);
    }
    put(&b, "bin/ssh", OW_SSH, true);
    put(&b, "config/fleet/fleet.toml", &open_fleet(ports), false);
    put(&b, "home/docker.state", "exited\n", false);
    let _fwd = Forwarder::start(b.root.join("fwd"));
    let norm = |text: &str| port_neutral(&b.normalize(text), ports);
    let forwards = b.state.join("forwards.json");
    let mut pids: Vec<i32> = vec![];
    let mut steps: Vec<Value> = vec![];
    let hf = |argv: &[&str], steps: &mut Vec<Value>, pids: &mut Vec<i32>| {
        let mut c = b.command(&hf_bin(), argv, &[]);
        let out = run_command(&mut c, None, Duration::from_secs(90));
        let mut record = Value::Null;
        if let Ok(text) = fs::read_to_string(&forwards) {
            let data: Value = serde_json::from_str(&text).unwrap();
            let mut rec = serde_json::Map::new();
            for (key, item) in data.as_object().unwrap() {
                let pid = item["pid"].as_i64().unwrap() as i32;
                if !pids.contains(&pid) {
                    pids.push(pid);
                }
                let fields = item
                    .as_object()
                    .unwrap()
                    .iter()
                    .map(|(k, v)| {
                        (
                            k.clone(),
                            if k == "pid" {
                                json!("<PID>")
                            } else if k == "started" {
                                json!("<T>")
                            } else {
                                v.clone()
                            },
                        )
                    })
                    .collect();
                rec.insert(key.clone(), Value::Object(fields));
            }
            record = json!(norm(&serde_json::to_string(&rec).unwrap()));
        }
        steps.push(json!([argv, out.code, norm(&out.stdout), ow_traceback(&norm(&out.stderr)), record]));
    };
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        for (service, port) in [("cmd/web", ports["lp1"]), ("ssh-node/web", ports["lp3"]), ("cmd/desk", ports["lp2"])] {
            hf(&["open", service, "--no-browser"], &mut steps, &mut pids);
            steps.push(json!(["转发", service, roundtrip(port)]));
            hf(&["open", service, "--no-browser"], &mut steps, &mut pids); // 复用运行中的转发
            hf(&["open", service, "--stop"], &mut steps, &mut pids);
            let closed = wait(10.0, || !port_open(port));
            let gone = wait(10.0, || !pids.iter().any(|p| unsafe { libc::kill(*p, 0) } == 0));
            steps.push(json!(["停止后", service, closed, gone]));
        }
        // 本地端口被其他程序占用时报错，不记录转发。
        {
            let _busy = TcpListener::bind(("127.0.0.1", ports["lp1"])).unwrap();
            hf(&["open", "cmd/web", "--no-browser"], &mut steps, &mut pids);
        }
        hf(&["forward", "nope/x"], &mut steps, &mut pids);
        for rel in ["home/ssh.log", "home/docker.log"] {
            steps.push(json!([rel, b.read(rel).map(|t| norm(&t))]));
        }
    }));
    kill_groups(&pids, libc::SIGTERM);
    if let Err(e) = result {
        std::panic::resume_unwind(e);
    }
    steps
}

#[test]
fn open_forward_session() {
    let echo = Echo::start();
    let ports = ports(&echo);
    let steps = forward_session(&ports);
    // 转发确实可用：经命令线路中继、经 SSH 转发和先启动容器再转发三种情形都拿到回显。
    let echoed: Vec<&Value> = steps.iter().filter(|s| s[0] == "转发").map(|s| &s[2]).collect();
    assert_eq!(echoed, vec![&json!("echo:hi"); 3], "转发结果：{steps:?}");
    assert!(steps.iter().filter(|s| s[0] == "停止后").all(|s| s[2] == true && s[3] == true), "停止后：{steps:?}");
    let mut snap = Snapshots::open("session_write_forward");
    snap.check("open 远端与常驻 forward", json!(steps));
    snap.finish();
}

/// 线路变化时重建：常驻转发运行中把节点固定到另一条线路，15 秒内的下一次检查改用新线路并仍能转发。
fn rebuild_session(ports: &BTreeMap<&str, u16>) -> Vec<Value> {
    let b = Sandbox::new();
    let fleet = open_fleet(ports).replace(
        "port = 2222\n",
        "port = 2222\n\n[[nodes.ssh-node.routes]]\nname = \"lan2\"\ntype = \"ssh\"\nhost = \"127.0.0.1\"\nport = 2322\n",
    );
    put(&b, "bin/ssh", OW_SSH, true);
    put(&b, "config/fleet/fleet.toml", &fleet, true);
    let _fwd = Forwarder::start(b.root.join("fwd"));
    let norm = |text: &str| port_neutral(&b.normalize(text), ports);
    let mut steps: Vec<Value> = vec![];
    let mut pid = 0;
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let mut c = b.command(&hf_bin(), &["open", "ssh-node/web", "--no-browser"], &[]);
        let out = run_command(&mut c, None, Duration::from_secs(90));
        steps.push(json!([out.code, norm(&out.stdout), norm(&out.stderr)]));
        let forwards: Value = serde_json::from_str(&b.read("state/forwards.json").unwrap()).unwrap();
        pid = forwards["ssh-node/web"]["pid"].as_i64().unwrap() as i32;
        steps.push(json!(roundtrip(ports["lp3"])));
        b.write("state/routes.json", &json!({"ssh-node": {"current": null, "pinned": "lan2", "history": {}}}).to_string());
        steps.push(json!(wait(25.0, || b.read("home/ssh.log").unwrap_or_default().matches('\n').count() >= 2)));
        std::thread::sleep(Duration::from_millis(500));
        steps.push(json!(wait(10.0, || roundtrip(ports["lp3"]) == "echo:hi")));
        steps.push(json!(norm(&b.read("home/ssh.log").unwrap_or_default())));
        steps.push(json!(log_neutral(&norm(&b.read("state/forward.log").unwrap_or_default()))));
        kill_groups(&[pid], libc::SIGTERM);
        steps.push(json!(wait(10.0, || !port_open(ports["lp3"]))));
    }));
    if pid != 0 {
        kill_groups(&[pid], libc::SIGKILL);
    }
    if let Err(e) = result {
        std::panic::resume_unwind(e);
    }
    steps
}

#[test]
fn open_forward_rebuild() {
    let echo = Echo::start();
    let ports = ports(&echo);
    let steps = rebuild_session(&ports);
    assert_eq!(steps[1..4], [json!("echo:hi"), json!(true), json!(true)], "重建：{steps:?}");
    let mut snap = Snapshots::open("session_write_rebuild");
    snap.check("线路变化时重建", json!(steps));
    snap.finish();
}

/// 两条线路的 ssh-node 沙盒；`home/ssh.fail` 存在时，参数含其内容的假 ssh 按横幅超时失败。
fn reconnect_sandbox(ports: &BTreeMap<&str, u16>) -> (Sandbox, Forwarder) {
    let b = Sandbox::new();
    let fleet = open_fleet(ports).replace(
        "port = 2222\n",
        "port = 2222\n\n[[nodes.ssh-node.routes]]\nname = \"lan2\"\ntype = \"ssh\"\nhost = \"127.0.0.1\"\nport = 2322\n",
    );
    put(&b, "bin/ssh", OW_SSH, true);
    put(&b, "config/fleet/fleet.toml", &fleet, true);
    let fwd = Forwarder::start(b.root.join("fwd"));
    (b, fwd)
}

fn open_web(b: &Sandbox) -> (i32, String) {
    let mut c = b.command(&hf_bin(), &["open", "ssh-node/web", "--no-browser"], &[]);
    let out = run_command(&mut c, None, Duration::from_secs(90));
    (out.code, format!("{}{}", out.stdout, out.stderr))
}

fn forward_pid(b: &Sandbox) -> i32 {
    let data: Value = serde_json::from_str(&b.read("state/forwards.json").unwrap()).unwrap();
    data["ssh-node/web"]["pid"].as_i64().unwrap() as i32
}

/// 结束测试时关闭转发进程组，断言失败也不留下进程。
struct KillGroup(i32);

impl Drop for KillGroup {
    fn drop(&mut self) {
        kill_groups(&[self.0], libc::SIGKILL);
    }
}

/// 首选线路连不上时换另一条；断线后再次打开会等原来的转发重连，不结束它。
#[test]
fn open_forward_reconnect() {
    let echo = Echo::start();
    let ports = ports(&echo);
    let (b, _fwd) = reconnect_sandbox(&ports);
    b.write("home/ssh.fail", "-p 2222");
    let (code, text) = open_web(&b);
    assert_eq!(code, 0, "{text}");
    let pid = forward_pid(&b);
    let _guard = KillGroup(pid);
    assert_eq!(roundtrip(ports["lp3"]), "echo:hi");
    let log = b.read("state/forward.log").unwrap();
    assert!(log.contains("经 lan 的 SSH 连接已断开") && log.contains("经 lan2"), "{log}");

    // 所有线路都断开，2 秒后恢复。
    b.write("home/ssh.fail", "bob@");
    for e in fs::read_dir(b.root.join("fwd")).unwrap().flatten() {
        if let Some(ssh) = e.file_name().to_string_lossy().strip_suffix(".ok").and_then(|p| p.parse::<i32>().ok()) {
            unsafe { libc::kill(ssh, libc::SIGTERM) };
        }
    }
    assert!(wait(10.0, || !port_open(ports["lp3"])));
    let fail = b.root.join("home/ssh.fail");
    let recover = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_secs(2));
        fs::remove_file(fail).unwrap();
    });
    let (code, text) = open_web(&b);
    recover.join().unwrap();
    assert_eq!(code, 0, "{text}");
    assert_eq!(forward_pid(&b), pid, "应当等原来的转发重连");
    assert_eq!(roundtrip(ports["lp3"]), "echo:hi");
}

/// 等待结束仍未连通：报错但转发留在后台，线路恢复后自己连上。
#[test]
fn open_forward_keeps_retrying() {
    let echo = Echo::start();
    let ports = ports(&echo);
    let (b, _fwd) = reconnect_sandbox(&ports);
    b.write("home/ssh.fail", "bob@");
    let (code, text) = open_web(&b);
    let pid = forward_pid(&b);
    let _guard = KillGroup(pid);
    assert_eq!(code, 1, "{text}");
    assert!(text.contains("banner exchange") && text.contains("已留在后台继续重连"), "{text}");
    fs::remove_file(b.root.join("home/ssh.fail")).unwrap();
    assert!(wait(45.0, || port_open(ports["lp3"])), "{}", b.read("state/forward.log").unwrap_or_default());
    assert_eq!(roundtrip(ports["lp3"]), "echo:hi");
    assert_eq!(forward_pid(&b), pid);
}
