//! 资源采样。
//!
//! `hb monitor --now` 用这里的 run_once 立即采样全部设备，守护进程的定时采样也复用它。

use serde_json::{Map, Value, json};

use crate::config::{self, Fleet};
use crate::{paths, pyjson, residue, roles, util};

const HISTORY: usize = 60;
const SAMPLE_TIMEOUT: u64 = 15;
const GB: i64 = 1_000_000_000;

/// Linux 用两次 /proc/stat 的差值算 CPU；macOS 用 top 的第二次采样。
/// 设了 HB_CONTAINER 时同时读本 cgroup 的 CPU 用时、限额和内存，宿主机上不读（根 cgroup 就是整机）。
pub const SCRIPT: &str = r#"
printf 'os\t%s\n' "$(uname -s)"
printf 'cores\t%s\n' "$(getconf _NPROCESSORS_ONLN 2>/dev/null || sysctl -n hw.ncpu 2>/dev/null)"
if [ -r /proc/stat ]; then
  cg=
  if [ -n "${HB_CONTAINER:-}" ] && [ -r /sys/fs/cgroup/cpu.stat ]; then cg=/sys/fs/cgroup; fi
  usage() { awk '/^usage_usec /{ print $2; exit }' "$cg/cpu.stat"; }
  a=$(awk '/^cpu /{ print $2+$3+$4+$5+$6+$7+$8+$9, $5+$6; exit }' /proc/stat)
  if [ -n "$cg" ]; then ca=$(usage); fi
  sleep 0.5
  b=$(awk '/^cpu /{ print $2+$3+$4+$5+$6+$7+$8+$9, $5+$6; exit }' /proc/stat)
  if [ -n "$cg" ]; then cb=$(usage); fi
  printf 'cpustat\t%s\t%s\n' "$a" "$b"
  if [ -n "$cg" ]; then
    printf 'cgcpu\t%s\t%s\t%s\n' "$ca" "$cb" "$(head -n 1 "$cg/cpu.max" 2>/dev/null)"
    printf 'cgmem\t%s\t%s\t%s\n' "$(head -n 1 "$cg/memory.current" 2>/dev/null)" \
      "$(head -n 1 "$cg/memory.max" 2>/dev/null)" "$(awk '/^inactive_file /{ print $2; exit }' "$cg/memory.stat" 2>/dev/null)"
  fi
  printf 'load\t%s\n' "$(cut -d' ' -f1-3 /proc/loadavg)"
  awk '/^MemTotal:/ { t=$2 } /^MemAvailable:/ { a=$2 } END { printf "memory\t%.0f\t%.0f\n", t*1024, (t-a)*1024 }' /proc/meminfo
  ps -eo pcpu=,pmem=,comm= --sort=-pcpu 2>/dev/null | head -5 | sed 's/^/proc\t/'
else
  PATH="$PATH:/usr/sbin:/sbin"  # sysctl 在 /usr/sbin，launchd 与非交互 ssh 的 PATH 里没有
  top -l 2 -n 0 -s 1 2>/dev/null | awk '/CPU usage/ { idle=$7 } END { sub("%", "", idle); if (idle != "") printf "cpuidle\t%s\n", idle }'
  printf 'load\t%s\n' "$(sysctl -n vm.loadavg 2>/dev/null | tr -d '{}' | awk '{ print $1, $2, $3 }')"
  vm_stat 2>/dev/null | awk -v t="$(sysctl -n hw.memsize 2>/dev/null)" '/page size of/ { p=$8 } /Pages active/ { a=$3 } /Pages wired/ { w=$4 } /occupied by compressor/ { c=$5 } END { printf "memory\t%.0f\t%.0f\n", t, (a+w+c)*p }'
  ps -Ao pcpu=,pmem=,comm= -r 2>/dev/null | head -5 | sed 's/^/proc\t/'
fi
df -Pk 2>/dev/null | awk 'NR > 1 { printf "df"; for (i = 1; i <= NF; i++) printf "\t%s", $i; printf "\n" }'
exit 0
"#;

/// 只显示真实数据盘：系统只读快照、引导分区和打包镜像都不算。
const SKIP_MOUNTS: [&str; 8] = ["/boot", "/snap/", "/System/Volumes/", "/private/var/vm", "/dev", "/run", "/sys", "/proc"];

/// 解析十进制整数，允许首尾空白、正负号与数字间的下划线。
fn py_int(text: &str) -> Option<i64> {
    let t = text.trim();
    let (sign, digits) = match t.strip_prefix('-') {
        Some(rest) => (-1, rest),
        None => (1, t.strip_prefix('+').unwrap_or(t)),
    };
    if digits.is_empty() || digits.starts_with('_') || digits.ends_with('_') || digits.contains("__") || !digits.chars().all(|c| c.is_ascii_digit() || c == '_') {
        return None;
    }
    digits.replace('_', "").parse::<i64>().ok().map(|n| sign * n)
}

/// 解析浮点数。
fn py_float(text: &str) -> Option<f64> {
    let t = text.trim().replace('_', "");
    if t.is_empty() {
        return None;
    }
    t.parse::<f64>().ok()
}

/// 保留一位小数，恰好一半时取偶数。
fn round1(x: f64) -> f64 {
    format!("{x:.1}").parse().unwrap_or(x)
}

fn clamp100(x: f64) -> f64 {
    x.clamp(0.0, 100.0).max(0.0)
}

/// 整串非空且都是数字（采样输出只有 ASCII，只看 ASCII 数字即可）。
fn isdigit(text: &str) -> bool {
    !text.is_empty() && text.chars().all(|c| c.is_ascii_digit())
}

struct RawDisk {
    source: String,
    mount: String,
    total: i64,
    used: i64,
    free: i64,
}

#[derive(Default)]
struct Raw {
    os: Option<String>,
    cores: Option<i64>,
    cpu: Option<Option<f64>>,
    span: Option<i64>,
    cgcpu: Option<(i64, f64)>,
    cgmem: Option<(i64, i64, i64)>,
    load: Option<Vec<f64>>,
    memory: Option<(i64, i64)>,
    top: Vec<String>,
    disks: Vec<RawDisk>,
    container: bool,
    cpu_limit: Option<f64>,
    memory_limited: bool,
}

/// 解析采样输出，未知或残缺的行直接忽略。
fn parse(text: &str) -> (Raw, Vec<Value>) {
    let mut out = Raw::default();
    for line in roles::splitlines(text) {
        let parts: Vec<&str> = line.split('\t').collect();
        let tag = parts[0];
        let n = parts.len();
        match tag {
            "os" if n == 2 => out.os = Some(parts[1].to_string()),
            "cores" if n == 2 => {
                if let Some(v) = py_int(parts[1]) {
                    out.cores = Some(v);
                }
            }
            "cpustat" if n == 3 => {
                let pair = |s: &str| -> Option<(i64, i64)> {
                    let f: Vec<&str> = s.split_whitespace().collect();
                    if f.len() != 2 {
                        return None;
                    }
                    Some((py_int(f[0])?, py_int(f[1])?))
                };
                let (Some((t0, i0)), Some((t1, i1))) = (pair(parts[1]), pair(parts[2])) else { continue };
                let (busy, span) = ((t1 - t0) - (i1 - i0), t1 - t0);
                out.cpu = Some(Some(if span > 0 { round1(clamp100(busy as f64 * 100.0 / span as f64)) } else { 0.0 }));
                out.span = Some(span);
            }
            "cgcpu" if n == 4 => {
                let (quota, period) = parts[3].split_once(' ').unwrap_or((parts[3], ""));
                let limit = if isdigit(quota) && isdigit(period) && py_int(period).unwrap_or(0) != 0 {
                    py_int(quota).unwrap_or(0) as f64 / py_int(period).unwrap_or(1) as f64
                } else {
                    0.0
                };
                let (Some(b), Some(a)) = (py_int(parts[2]), py_int(parts[1])) else { continue };
                out.cgcpu = Some((b - a, limit));
            }
            "cgmem" if n == 4 => {
                let Some(current) = py_int(parts[1]) else { continue };
                let limit = if isdigit(parts[2]) { py_int(parts[2]).unwrap_or(0) } else { 0 };
                let inactive = if parts[3].is_empty() { Some(0) } else { py_int(parts[3]) };
                let Some(inactive) = inactive else { continue };
                out.cgmem = Some((current, limit, inactive));
            }
            "cpuidle" if n == 2 => {
                let Some(idle) = py_float(parts[1]) else { continue };
                out.cpu = Some(Some(round1(clamp100(100.0 - idle))));
            }
            "load" if n == 2 => {
                let values: Option<Vec<f64>> = parts[1].split_whitespace().take(3).map(py_float).collect();
                let Some(values) = values else { continue };
                out.load = Some(values);
            }
            "memory" if n == 3 => {
                let (Some(a), Some(b)) = (py_int(parts[1]), py_int(parts[2])) else { continue };
                out.memory = Some((a, b));
            }
            "proc" if n == 2 => {
                // 连续空白算一处分隔，第三段保留原样（去掉开头空白）。
                let fields: Vec<String> = split_none(parts[1], 2);
                if fields.len() == 3 {
                    let name = fields[2].rsplit('/').next().unwrap_or("");
                    out.top.push(format!("{name}  CPU {}%  内存 {}%", fields[0], fields[1]));
                }
            }
            "df" if n >= 7 => {
                let (Some(total), Some(used), Some(free)) = (py_int(parts[2]), py_int(parts[3]), py_int(parts[4])) else { continue };
                out.disks.push(RawDisk { source: parts[1].to_string(), mount: parts[6..].join(" "), total: total * 1024, used: used * 1024, free: free * 1024 });
            }
            _ => {}
        }
    }
    let mac = out.os.as_deref() == Some("Darwin");
    let disks = real_disks(std::mem::take(&mut out.disks), mac);
    container(&mut out);
    (out, disks)
}

/// 按空白切分，最多切 maxsplit 次；连续空白算一处。
fn split_none(text: &str, maxsplit: usize) -> Vec<String> {
    let mut out = Vec::new();
    let mut rest = text.trim_start();
    while !rest.is_empty() {
        if out.len() == maxsplit {
            out.push(rest.to_string());
            break;
        }
        match rest.find(char::is_whitespace) {
            Some(i) => {
                out.push(rest[..i].to_string());
                rest = rest[i..].trim_start();
            }
            None => {
                out.push(rest.to_string());
                break;
            }
        }
    }
    out
}

/// 有 cgroup 读数时改用容器自己的 CPU 和内存；负载是宿主机的，不显示。
fn container(out: &mut Raw) {
    if out.cgcpu.is_none() && out.cgmem.is_none() {
        return;
    }
    out.container = true;
    out.load = Some(vec![]);
    let cores = out.cores.filter(|c| *c != 0).unwrap_or(1);
    if let Some((used_usec, limit)) = out.cgcpu {
        out.cpu_limit = Some(limit);
        // /proc/stat 的差值是全部核的 jiffies（每秒 100 个），换成单核经过的微秒数。
        let elapsed = out.span.unwrap_or(0) as f64 * 10000.0 / cores as f64;
        let factor = if limit != 0.0 { limit.min(cores as f64) } else { cores as f64 };
        let capacity = elapsed * factor;
        out.cpu = Some(if capacity > 0.0 { Some(round1(clamp100(used_usec as f64 * 100.0 / capacity))) } else { None });
    }
    if let Some((current, limit, inactive)) = out.cgmem {
        let host_total = out.memory.map(|m| m.0).unwrap_or(0);
        let total = if limit != 0 && (host_total == 0 || limit < host_total) { limit } else { host_total };
        out.memory_limited = total == limit && limit != 0;
        if total != 0 {
            out.memory = Some((total, (current - inactive).max(0)));
        }
    }
}

/// 筛掉内存盘和小分区；macOS 用数据卷代替只读的系统卷 /，并且只看外接卷 /Volumes。
fn real_disks(rows: Vec<RawDisk>, mac: bool) -> Vec<Value> {
    let has_data = rows.iter().any(|r| r.mount == "/System/Volumes/Data");
    let mut disks: Vec<(String, RawDisk)> = Vec::new();
    for mut row in rows {
        if row.mount == "/System/Volumes/Data" {
            row.mount = "/".into();
        } else if row.mount == "/" && has_data {
            continue;
        } else if mac && row.mount != "/" && !row.mount.starts_with("/Volumes/") {
            continue;
        } else if row.mount != "/"
            && (!row.source.starts_with("/dev/") || row.source.starts_with("/dev/loop") || SKIP_MOUNTS.iter().any(|p| row.mount.starts_with(p)) || row.total < GB)
        {
            // 根分区总是保留，即使它来自 ZFS 或 overlay。
            continue;
        }
        // 同一设备挂在多处（bind mount）时只留路径最短的那一个。
        match disks.iter_mut().find(|(s, _)| *s == row.source) {
            Some((_, existing)) if existing.mount.chars().count() <= row.mount.chars().count() => continue,
            Some((_, existing)) => *existing = row,
            None => disks.push((row.source.clone(), row)),
        }
    }
    let mut list: Vec<RawDisk> = disks.into_iter().map(|(_, d)| d).collect();
    list.sort_by(|a, b| (a.mount != "/", &a.mount).cmp(&(b.mount != "/", &b.mount)));
    list.into_iter().map(|d| json!({"mount": d.mount, "total": d.total, "used": d.used, "free": d.free})).collect()
}

/// Sample 的默认字段。
fn blank(name: &str, checked: f64, error: &str) -> Map<String, Value> {
    let mut row = Map::new();
    for (k, v) in [
        ("device", json!(name)), ("at", json!(0)), ("checked", json!(checked)), ("error", json!(error)), ("cpu", Value::Null), ("cores", json!(0)),
        ("load", json!([])), ("memory_total", json!(0)), ("memory_used", json!(0)), ("disks", json!([])), ("top", json!([])), ("history", json!([])),
        ("container", json!(false)), ("cpu_limit", json!(0)), ("memory_limited", json!(false)),
    ] {
        row.insert(k.into(), v);
    }
    row
}

fn float_value(x: f64) -> Value {
    serde_json::Number::from_f64(x).map(Value::Number).unwrap_or(Value::Null)
}

fn build(name: &str, raw: Raw, disks: Vec<Value>, now: f64) -> Map<String, Value> {
    if raw.memory.is_none() && disks.is_empty() {
        return blank(name, now, "采样输出不完整");
    }
    let (total, used) = raw.memory.unwrap_or((0, 0));
    let mut row = blank(name, now, "");
    row.insert("at".into(), json!(now));
    row.insert("cpu".into(), raw.cpu.flatten().map(float_value).unwrap_or(Value::Null));
    row.insert("cores".into(), json!(raw.cores.unwrap_or(0)));
    row.insert("load".into(), Value::Array(raw.load.unwrap_or_default().into_iter().map(float_value).collect()));
    row.insert("memory_total".into(), json!(total));
    row.insert("memory_used".into(), json!(used));
    row.insert("disks".into(), Value::Array(disks));
    row.insert("top".into(), json!(raw.top));
    row.insert("container".into(), json!(raw.container));
    row.insert("cpu_limit".into(), raw.cpu_limit.map(float_value).unwrap_or(json!(0)));
    row.insert("memory_limited".into(), json!(raw.memory_limited));
    row
}

fn is_container(fleet: &Fleet, node: &config::Node) -> bool {
    node.raw.get("parent").is_some_and(config::truthy)
        || node.raw.get("container").is_some_and(config::truthy)
        || fleet.container_hosts.iter().any(|(k, _)| *k == node.name)
}

/// 并行采样；离线、超时或维护中都记错误，绝不当作正常。
fn sample(fleet: &Fleet, names: &[String]) -> Vec<Map<String, Value>> {
    let connected = roles::connected_machines();
    let local = config::load_node().name;
    let one = |name: &String| -> Map<String, Value> {
        let now = crate::pyos::now();
        let node = fleet.node(name).unwrap();
        if node.raw.get("maintenance").is_some_and(config::truthy) {
            return blank(name, now, "维护中");
        }
        let script = if is_container(fleet, node) { format!("HB_CONTAINER=1\n{SCRIPT}") } else { SCRIPT.to_string() };
        let (text, error) = residue::read(fleet, name, &script, &connected, &local, SAMPLE_TIMEOUT);
        if !error.is_empty() {
            return blank(name, now, &error);
        }
        let (raw, disks) = parse(&text);
        build(name, raw, disks, now)
    };
    let mut out = Vec::new();
    for batch in names.chunks(8) {
        let rows: Vec<Map<String, Value>> = std::thread::scope(|scope| {
            let handles: Vec<_> = batch.iter().map(|n| scope.spawn(|| one(n))).collect();
            handles.into_iter().map(|h| h.join().unwrap_or_default()).collect()
        });
        out.extend(rows);
    }
    out
}

/// 合并新采样：失败时保留上次成功的数字并标注错误；成功时追加 CPU 历史。
fn merge(previous: Vec<(String, Map<String, Value>)>, rows: Vec<Map<String, Value>>) -> Vec<(String, Map<String, Value>)> {
    let mut merged = previous.clone();
    for mut row in rows {
        let device = row["device"].as_str().unwrap_or("").to_string();
        let old = previous.iter().find(|(k, _)| *k == device).map(|(_, v)| v);
        let error = row["error"].as_str().is_some_and(|e| !e.is_empty());
        let value = match old {
            Some(old) if error => {
                let mut kept = old.clone();
                kept.insert("checked".into(), row["checked"].clone());
                kept.insert("error".into(), row["error"].clone());
                kept
            }
            _ => {
                let mut history: Vec<Value> = old.and_then(|o| o.get("history")).and_then(Value::as_array).cloned().unwrap_or_default();
                if !row["cpu"].is_null() {
                    history.push(row["cpu"].clone());
                    let skip = history.len().saturating_sub(HISTORY);
                    history.drain(..skip);
                }
                row.insert("history".into(), Value::Array(history));
                row
            }
        };
        match merged.iter_mut().find(|(k, _)| *k == device) {
            Some(slot) => slot.1 = value,
            None => merged.push((device, value)),
        }
    }
    merged
}

/// 立即采样全部设备并保存；返回合并后的结果。
pub fn run_once(fleet: &Fleet, previous: Vec<(String, Map<String, Value>)>) -> Result<Vec<(String, Map<String, Value>)>, String> {
    let names: Vec<String> = fleet.nodes.iter().map(|n| n.name.clone()).collect();
    let rows = sample(fleet, &names);
    let merged: Vec<(String, Map<String, Value>)> = merge(previous, rows).into_iter().filter(|(k, _)| names.contains(k)).collect();
    let payload = json!({"at": crate::pyos::now(), "rows": merged.iter().map(|(_, r)| Value::Object(r.clone())).collect::<Vec<_>>()});
    let path = paths::state_dir().join("monitor.json");
    util::atomic_write(&path, pyjson::dumps(&payload).as_bytes(), 0o600).map_err(|e| util::os_error(&e, None))?;
    Ok(merged)
}

/// 看板顶栏用的本机采样，不经过 hc。
pub fn sample_local() -> Map<String, Value> {
    let result = crate::hc::run(&["sh".into(), "-c".into(), SCRIPT.into()], std::time::Duration::from_secs(SAMPLE_TIMEOUT), None);
    let now = crate::pyos::now();
    match result {
        Some(out) if out.status.success() => {
            let (raw, disks) = parse(&String::from_utf8_lossy(&out.stdout));
            build("", raw, disks, now)
        }
        _ => blank("", now, "本机采样失败"),
    }
}

/// 看板的“重新采样”：只采样指定设备，
/// 与已有结果合并后保存，不丢弃其他设备。
pub fn sample_names(fleet: &Fleet, names: &[String]) -> Result<(), String> {
    let wanted: Vec<String> = names.iter().filter(|n| fleet.nodes.iter().any(|node| node.name == **n)).cloned().collect();
    let rows = sample(fleet, &wanted);
    let previous: Vec<(String, Map<String, Value>)> = crate::monitor::load_state_at().1.into_iter().map(|(k, s)| (k, s.0)).collect();
    let merged = merge(previous, rows);
    let payload = json!({"at": crate::pyos::now(), "rows": merged.iter().map(|(_, r)| Value::Object(r.clone())).collect::<Vec<_>>()});
    let path = paths::state_dir().join("monitor.json");
    util::atomic_write(&path, pyjson::dumps(&payload).as_bytes(), 0o600).map_err(|e| util::os_error(&e, None))
}

