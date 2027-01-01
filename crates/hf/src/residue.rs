//! 残留监测：只读盘点设备资源，与角色目录比对并分类。不做任何清理。

use std::time::Duration;

use serde_json::{Map, Value, json};

use crate::config::{self, Fleet};
use crate::role_catalog::{self, Catalog, py_str};
use crate::roles::{self, Devices};
use crate::{hc, paths, pyjson, util};

const CATEGORIES: [&str; 5] = ["residue", "reclaimable", "unknown", "ignored", "active"];
const SUMMARY_FIELDS: [&str; 5] = ["running", "created", "exited", "other", "volumes"];
const DOCKER_KINDS: [&str; 4] = ["container", "volume", "image", "cache"];
/// 可以标记保留的资源类型，与盘点列出的一致。
const IGNORE_KINDS: [&str; 6] = ["container", "volume", "image", "cache", "unit", "path"];
const RENDER_LIMIT: usize = 8;
const SCAN_TIMEOUT: u64 = 75;
const DEFAULTS: [(&str, i64); 4] = [("disk_percent", 85), ("memory_percent", 90), ("stopped_days", 14), ("large_bytes", 1024 * 1024 * 1024)];

pub fn category_label(category: &str) -> &'static str {
    match category {
        "active" => "在用",
        "residue" => "残留",
        "reclaimable" => "可回收",
        "unknown" => "未知",
        _ => "已忽略",
    }
}

// 只取列出的字段：不读取容器环境变量，也不读取配置和凭据文件内容。
const SCRIPT: &str = r#"
limit() { s=$1; shift; if command -v timeout >/dev/null 2>&1; then timeout "$s" "$@"; else "$@"; fi; }
printf 'os\t%s\n' "$(uname -s)"
root=/; [ -d /System/Volumes/Data ] && root=/System/Volumes/Data
df -Pk "$root" 2>/dev/null | awk 'NR==2 { printf "disk\t%.0f\t%.0f\n", $2*1024, $3*1024 }'
if [ -r /proc/meminfo ]; then
  awk '/^MemTotal:/ { t=$2 } /^MemAvailable:/ { a=$2 } END { printf "memory\t%.0f\t%.0f\n", t*1024, (t-a)*1024 }' /proc/meminfo
elif command -v vm_stat >/dev/null 2>&1; then
  PATH="$PATH:/usr/sbin:/sbin"  # sysctl 在 /usr/sbin，launchd 与非交互 ssh 的 PATH 里没有
  vm_stat | awk -v t="$(sysctl -n hw.memsize 2>/dev/null)" '/page size of/ { p=$8 } /Pages active/ { a=$3 } /Pages wired/ { w=$4 } /occupied by compressor/ { c=$5 } END { printf "memory\t%.0f\t%.0f\n", t, (a+w+c)*p }'
fi
if [ -n "$inventory_contexts" ]; then
  printf 'docker\tcontexts\n'
elif command -v docker >/dev/null 2>&1; then
  if limit 8 docker version --format x >/dev/null 2>&1; then
    printf 'docker\tok\n'
    limit 45 docker system df -v --format '{{json .}}' 2>/dev/null | sed 's/^/dockerdf\t/'
    printf '\n'
    ids=$(limit 10 docker ps -aq 2>/dev/null)
    if [ -n "$ids" ]; then
      limit 15 docker inspect --format 'inspect	{{.Name}}	{{.State.Status}}	{{.State.FinishedAt}}	{{.Config.Image}}	{{range .Mounts}}{{if .Name}}{{.Name}},{{end}}{{end}}' $ids 2>/dev/null
      limit 15 docker stats --no-stream --format 'stats	{{.Name}}	{{.MemUsage}}' 2>/dev/null
    fi
  else
    printf 'docker\tdenied\n'
  fi
else
  printf 'docker\tnone\n'
fi
emit_summary() {
  counts=$(printf '%s\n' "$states" | awk '
    $1=="running" { running++; next }
    $1=="created" || $1=="configured" { created++; next }
    $1=="exited" { exited++; next }
    NF { other++ }
    END { printf "%d\t%d\t%d\t%d", running, created, exited, other }')
  count=$(printf '%s\n' "$volumes" | awk 'NF { count++ } END { print count+0 }')
  printf 'summary\t%s\t%s\t%s\n' "$1" "$counts" "$count"
}
if [ -n "$inventory_podman_user" ] && [ -n "$inventory_podman_prefix" ] && [ "$(id -un)" = "$inventory_podman_user" ] && [ "$(id -u)" != 0 ]; then
  if states=$(limit 10 podman --remote=false ps -a --filter "name=^$inventory_podman_prefix" --format '{{.State}}') &&
     volumes=$(limit 10 podman --remote=false volume ls --filter "name=^$inventory_podman_prefix" --format '{{.Name}}'); then
    emit_summary "podman:$inventory_podman_prefix*"
  fi
fi
if [ -n "$inventory_contexts" ]; then
  PATH="$PATH:/opt/homebrew/bin:/usr/local/bin"
  export PATH
  for context in $inventory_contexts; do
    endpoint=$(limit 5 docker context inspect "$context" --format '{{.Endpoints.docker.Host}}') || continue
    [ "$endpoint" = "unix://$HOME/.colima/${context#colima-}/docker.sock" ] || continue
    if states=$(limit 8 docker --context "$context" ps -a --format '{{.State}}') &&
       volumes=$(limit 8 docker --context "$context" volume ls --format '{{.Name}}'); then
      emit_summary "docker:$context"
    fi
  done
fi
for dir in /etc/systemd/system "$HOME/.config/systemd/user"; do
  [ -d "$dir" ] || continue
  find "$dir" -maxdepth 1 -type f \( -name '*.service' -o -name '*.timer' \) 2>/dev/null | while read -r f; do
    u=${f##*/}
    if [ "$dir" = /etc/systemd/system ]; then s=$(systemctl is-active "$u" 2>/dev/null); else s=$(systemctl --user is-active "$u" 2>/dev/null); fi
    printf 'unit\t%s\t%s\n' "$u" "${s:-unknown}"
  done
done
# 纯扩展状态目录不能当成整套成员环境。若混有其他状态，仍按原规则核对。
state="$HOME/.local/state/hb"
if [ -d "$state/ext" ] && [ "$(ls -A "$state" 2>/dev/null)" = ext ]; then
  printf 'extonly\t1\n'
fi
for p in /opt/* /etc/hf-* "$HOME/.config/hb" "$HOME/.local/state/hb"; do
  [ -e "$p" ] || continue
  kb=$(limit 6 du -sk "$p" 2>/dev/null | awk '{print $1}')
  case "$p" in "$HOME"/*) p="~/${p#"$HOME"/}" ;; esac
  printf 'path\t%s\t%s\n' "$p" "${kb:-}"
done
exit 0
"#;

/// 设备上的一项资源及其分类结果。
#[derive(Clone, Debug)]
pub struct Item {
    pub device: String,
    pub resource: String,
    pub category: String,
    pub size: i64,
    pub memory: i64,
    pub state: String,
    pub owner: String,
    pub note: String,
}

impl Item {
    fn to_json(&self) -> Value {
        json!({"device": self.device, "resource": self.resource, "category": self.category, "size": self.size, "memory": self.memory,
               "state": self.state, "owner": self.owner, "note": self.note})
    }
    fn from_json(v: &Value) -> Option<Item> {
        let o = v.as_object()?;
        let s = |k: &str| o.get(k).map(py_str).unwrap_or_default();
        let n = |k: &str| o.get(k).and_then(Value::as_i64).unwrap_or(0);
        Some(Item { device: s("device"), resource: s("resource"), category: s("category"), size: n("size"), memory: n("memory"), state: s("state"), owner: s("owner"), note: s("note") })
    }
}

#[derive(Clone, Debug, Default)]
pub struct DeviceScan {
    pub device: String,
    pub error: String,
    pub docker: String,
    pub disk_total: i64,
    pub disk_used: i64,
    pub memory_total: i64,
    pub memory_used: i64,
    pub items: Vec<Item>,
    pub alerts: Vec<String>,
    /// (来源, 计数)；None 表示没读到。
    pub container_summary: Vec<(String, Option<Vec<i64>>)>,
}

impl DeviceScan {
    pub fn to_json(&self) -> Value {
        let summary: Map<String, Value> = self
            .container_summary
            .iter()
            .map(|(k, v)| (k.clone(), v.as_ref().map(|c| Value::Object(SUMMARY_FIELDS.iter().zip(c).map(|(f, n)| (f.to_string(), json!(n))).collect())).unwrap_or(Value::Null)))
            .collect();
        json!({
            "device": self.device, "error": self.error, "docker": self.docker, "disk_total": self.disk_total, "disk_used": self.disk_used,
            "memory_total": self.memory_total, "memory_used": self.memory_used, "items": self.items.iter().map(Item::to_json).collect::<Vec<_>>(),
            "alerts": self.alerts, "container_summary": summary,
        })
    }
    fn from_json(v: &Value) -> Option<DeviceScan> {
        let o = v.as_object()?;
        let s = |k: &str| o.get(k).map(py_str).unwrap_or_default();
        let n = |k: &str| o.get(k).and_then(Value::as_i64).unwrap_or(0);
        let mut items = Vec::new();
        for item in o.get("items").and_then(Value::as_array).into_iter().flatten() {
            items.push(Item::from_json(item)?);
        }
        let container_summary = o
            .get("container_summary")
            .and_then(Value::as_object)
            .map(|m| {
                m.iter()
                    .map(|(k, v)| (k.clone(), v.as_object().map(|c| SUMMARY_FIELDS.iter().map(|f| c.get(*f).and_then(Value::as_i64).unwrap_or(0)).collect())))
                    .collect()
            })
            .unwrap_or_default();
        Some(DeviceScan {
            device: s("device"), error: s("error"), docker: s("docker"), disk_total: n("disk_total"), disk_used: n("disk_used"),
            memory_total: n("memory_total"), memory_used: n("memory_used"), items,
            alerts: o.get("alerts").and_then(Value::as_array).map(|a| a.iter().map(py_str).collect()).unwrap_or_default(),
            container_summary,
        })
    }
}

/// 解析 Docker 的大小文本，例如 1.2GB、512MiB；括号里的虚拟大小不计入。
pub fn parse_size(text: &str) -> i64 {
    let text = text.trim_start();
    let number: String = text.chars().take_while(|c| c.is_ascii_digit() || *c == '.').collect();
    if number.is_empty() {
        return 0;
    }
    let unit: String = text[number.len()..].trim_start().chars().take_while(|c| c.is_ascii_alphabetic()).collect();
    let factor: Option<f64> = match unit.to_uppercase().as_str() {
        "" | "B" => Some(1.0),
        "KB" => Some(1e3),
        "MB" => Some(1e6),
        "GB" => Some(1e9),
        "TB" => Some(1e12),
        "KIB" => Some(1024.0),
        "MIB" => Some(1024f64.powi(2)),
        "GIB" => Some(1024f64.powi(3)),
        "TIB" => Some(1024f64.powi(4)),
        _ => None,
    };
    match (number.parse::<f64>(), factor) {
        (Ok(n), Some(f)) => (n * f) as i64,
        _ => 0,
    }
}

fn size_of(value: Option<&Value>) -> i64 {
    match value {
        None | Some(Value::Null) => 0,
        Some(v) if !config::truthy(v) => 0,
        Some(v) => parse_size(&py_str(v)),
    }
}

#[derive(Default)]
struct Raw {
    ext_only: bool,
    docker: String,
    df: Map<String, Value>,
    /// 名称 → (状态, 结束时间, 镜像, 卷)
    inspect: Vec<(String, String, String, String, Vec<String>)>,
    stats: Vec<(String, i64)>,
    units: Vec<(String, String)>,
    paths: Vec<(String, i64)>,
    summary: Vec<(String, Vec<i64>)>,
    disk: Option<(i64, i64)>,
    memory: Option<(i64, i64)>,
    /// 扩展报告的资源。
    extra: Vec<String>,
}

fn digits(text: &str) -> bool {
    !text.is_empty() && text.chars().all(|c| c.is_ascii_digit())
}

/// 写入一项：同名的覆盖取值，没有时追加。
fn upsert<T>(list: &mut Vec<(String, T)>, key: String, value: T) {
    match list.iter_mut().find(|(k, _)| *k == key) {
        Some(slot) => slot.1 = value,
        None => list.push((key, value)),
    }
}

fn parse(text: &str) -> Raw {
    let mut out = Raw::default();
    for line in roles::splitlines(text) {
        let parts: Vec<&str> = line.split('\t').collect();
        match (parts[0], parts.len()) {
            ("disk", 3) if digits(parts[1]) && digits(parts[2]) => out.disk = Some((parts[1].parse().unwrap_or(0), parts[2].parse().unwrap_or(0))),
            ("memory", 3) if digits(parts[1]) && digits(parts[2]) => out.memory = Some((parts[1].parse().unwrap_or(0), parts[2].parse().unwrap_or(0))),
            ("extonly", 2) => out.ext_only = parts[1] == "1",
            ("docker", 2) => out.docker = parts[1].into(),
            ("dockerdf", n) if n >= 2 => {
                if let Ok(data) = serde_json::from_str::<Value>(&parts[1..].join("\t")) {
                    out.df = data.as_object().cloned().unwrap_or_default();
                }
            }
            ("inspect", 6) => {
                let name = parts[1].trim_start_matches('/').to_string();
                let volumes = parts[5].split(',').filter(|v| !v.is_empty()).map(str::to_string).collect();
                let entry = (name.clone(), parts[2].to_string(), parts[3].to_string(), parts[4].to_string(), volumes);
                match out.inspect.iter_mut().find(|e| e.0 == name) {
                    Some(slot) => *slot = entry,
                    None => out.inspect.push(entry),
                }
            }
            ("stats", 3) => upsert(&mut out.stats, parts[1].into(), parse_size(parts[2].split('/').next().unwrap_or(""))),
            ("summary", 7) if parts[2..].iter().all(|v| digits(v)) => {
                upsert(&mut out.summary, parts[1].into(), parts[2..].iter().map(|v| v.parse().unwrap_or(0)).collect())
            }
            ("unit", 3) => upsert(&mut out.units, parts[1].into(), parts[2].into()),
            ("path", 3) => upsert(&mut out.paths, parts[1].into(), if digits(parts[2]) { parts[2].parse::<i64>().unwrap_or(0) * 1024 } else { 0 }),
            _ => {}
        }
    }
    out
}

/// 日期（含时分秒与时区）换算成 Unix 秒；Docker 的零值时间视为未知。
fn parse_iso(text: &str) -> Option<f64> {
    let re = regex::Regex::new(r"^(\d{4})-(\d{2})-(\d{2})[T ](\d{2}):(\d{2})(?::(\d{2})(?:\.(\d{1,6}))?)?(Z|[+-]\d{2}:?\d{2})$").unwrap();
    let c = re.captures(text)?;
    let n = |i: usize| c.get(i).map(|m| m.as_str().parse::<i64>().unwrap_or(0)).unwrap_or(0);
    let (y, mo, d) = (n(1), n(2), n(3));
    if !(1..=12).contains(&mo) || d < 1 || d > days_in_month(y, mo) {
        return None;
    }
    let days = days_from_civil(y, mo, d);
    let frac = c.get(7).map(|m| format!("0.{}", m.as_str()).parse::<f64>().unwrap_or(0.0)).unwrap_or(0.0);
    let tz = c.get(8).unwrap().as_str();
    let offset = if tz == "Z" {
        0
    } else {
        let sign = if tz.starts_with('-') { -1 } else { 1 };
        let digits: String = tz[1..].chars().filter(char::is_ascii_digit).collect();
        sign * (digits[..2].parse::<i64>().unwrap_or(0) * 3600 + digits[2..].parse::<i64>().unwrap_or(0) * 60)
    };
    Some((days * 86400 + n(4) * 3600 + n(5) * 60 + n(6) - offset) as f64 + frac)
}

fn days_in_month(y: i64, m: i64) -> i64 {
    match m {
        2 if (y % 4 == 0 && y % 100 != 0) || y % 400 == 0 => 29,
        2 => 28,
        4 | 6 | 9 | 11 => 30,
        _ => 31,
    }
}

pub(crate) fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146097 + doe - 719468
}

fn now() -> f64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs_f64()).unwrap_or(0.0)
}

/// 今天的日期（UTC，YYYY-MM-DD）。
fn today() -> String {
    let days = (now() / 86400.0).floor() as i64;
    let z = days + 719468;
    let era = if z >= 0 { z } else { z - 146096 } / 146097;
    let doe = z - era * 146097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + if m <= 2 { 1 } else { 0 };
    format!("{y:04}-{m:02}-{d:02}")
}

fn stopped_days(finished: &str) -> Option<f64> {
    if finished.is_empty() || finished.starts_with("0001-") {
        return None;
    }
    let trimmed = regex::Regex::new(r"(\.\d{6})\d+").unwrap().replace(finished, "$1").into_owned();
    Some((now() - parse_iso(&trimmed)?) / 86400.0)
}

fn rows<'a>(data: &'a Map<String, Value>, key: &str) -> Vec<&'a Map<String, Value>> {
    data.get(key).and_then(Value::as_array).map(|a| a.iter().filter_map(Value::as_object).collect()).unwrap_or_default()
}

/// 设备自身的角色，加上运行在这台宿主机上的容器节点的角色。
fn expected_roles(fleet: &Fleet, devices: &Devices, name: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let mut push = |r: &String| {
        if !out.contains(r) {
            out.push(r.clone());
        }
    };
    roles::find(devices, name).unwrap().effective.iter().for_each(&mut push);
    for other in devices.iter().filter(|d| d.name != name && d.form == "container" && roles::physical_host(fleet, &d.name) == name) {
        other.effective.iter().for_each(&mut push);
    }
    out
}

/// 舰队配置里登记在这台宿主机上的 Docker 容器和服务单元，它们都算在用。
fn hosted_resources(fleet: &Fleet, name: &str, raw: &Raw) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let mut push = |s: String| {
        if !out.contains(&s) {
            out.push(s);
        }
    };
    for host in fleet.hosts() {
        if let Some(container) = host.raw.get("container").and_then(Value::as_str).filter(|c| !c.is_empty()) {
            if host.name != name && roles::physical_host(fleet, &host.name) == name {
                push(format!("container:{container}"));
            }
        }
    }
    if let Some(services) = fleet.host(name).and_then(|h| h.raw.get("services")).and_then(Value::as_object) {
        for service in services.values() {
            if let Some(c) = service.get("docker_container").and_then(Value::as_str).filter(|c| !c.is_empty()) {
                push(format!("container:{c}"));
            }
            if let Some(u) = service.get("systemd_unit").and_then(Value::as_str).filter(|u| !u.is_empty()) {
                push(format!("unit:{u}"));
            }
        }
    }
    // 按需服务停止后仍需要挂载卷。只跟随已登记的容器，不凭卷名推断。
    for (container, _, _, _, volumes) in &raw.inspect {
        if out.contains(&format!("container:{container}")) {
            out.extend(volumes.iter().map(|v| format!("volume:{v}")));
        }
    }
    if raw.ext_only && fleet.node(name).is_none() {
        out.push("path:~/.local/state/hb".into());
    }
    out
}

fn limit(limits: &[(&str, i64)], key: &str) -> i64 {
    limits.iter().find(|(k, _)| *k == key).map(|(_, v)| *v).unwrap_or(0)
}

/// 按“实际资源 − 角色应有资源”给每项资源分类。
fn classify(device: &str, raw: &Raw, catalog: &Catalog, roles: &[String], limits: &[(&str, i64)], extra: &[String]) -> Vec<Item> {
    let mut expected = catalog.expected(roles);
    expected.extend(extra.iter().cloned());
    let sizes: Vec<(String, i64)> = rows(&raw.df, "Containers")
        .iter()
        .map(|r| (r.get("Names").map(py_str).unwrap_or_default().trim_start_matches('/').to_string(), size_of(r.get("Size"))))
        .collect();
    let size_for = |name: &str| sizes.iter().rev().find(|(n, _)| n == name).map(|(_, s)| *s).unwrap_or(0);
    let make = |resource: String, fallback: &str, size: i64, memory: i64, state: &str, note: &str| -> Item {
        let base = Item { device: device.into(), resource: resource.clone(), category: String::new(), size, memory, state: state.into(), owner: String::new(), note: note.into() };
        if expected.iter().any(|p| role_catalog::matches(p, &resource)) {
            return Item { category: "active".into(), ..base };
        }
        let owners = catalog.owners(&resource);
        if !owners.is_empty() {
            let mut names: Vec<String> = Vec::new();
            for (r, _) in owners {
                if !names.contains(&r) {
                    names.push(r);
                }
            }
            let owner = names.join("、");
            let note = if note.is_empty() { format!("属于 {owner}，设备没有这些角色") } else { note.to_string() };
            return Item { category: "residue".into(), owner, note, ..base };
        }
        Item { category: fallback.into(), ..base }
    };
    let mut items: Vec<Item> = Vec::new();
    for (name, state, finished, _, _) in &raw.inspect {
        let days = if matches!(state.as_str(), "exited" | "dead" | "created") { stopped_days(finished) } else { None };
        let stale = days.is_some_and(|d| d >= limit(limits, "stopped_days") as f64);
        let note = if stale { format!("已停止 {} 天", days.unwrap() as i64) } else { String::new() };
        let memory = raw.stats.iter().find(|(n, _)| n == name).map(|(_, m)| *m).unwrap_or(0);
        items.push(make(format!("container:{name}"), if stale { "reclaimable" } else { "unknown" }, size_for(name), memory, state, &note));
    }
    let referenced: Vec<&String> = raw.inspect.iter().flat_map(|e| e.4.iter()).collect();
    for row in rows(&raw.df, "Volumes") {
        let name = row.get("Name").map(py_str).unwrap_or_default();
        if name.is_empty() {
            continue;
        }
        let used = referenced.contains(&&name);
        items.push(make(format!("volume:{name}"), if used { "unknown" } else { "reclaimable" }, size_of(row.get("Size")), 0,
            if used { "在用" } else { "无引用" }, if used { "" } else { "没有容器引用，可能含数据" }));
    }
    for row in rows(&raw.df, "Images") {
        let repo = row.get("Repository").map(py_str).unwrap_or_default();
        let tag = row.get("Tag").map(py_str).unwrap_or_default();
        let links = row.get("Containers").map(py_str).unwrap_or_else(|| "0".into());
        if links != "0" && links != "N/A" {
            continue;
        }
        let dangling = repo == "<none>" || tag == "<none>";
        let name = if dangling {
            let id = row.get("ID").map(py_str).unwrap_or_default();
            id.strip_prefix("sha256:").unwrap_or(&id).chars().take(12).collect()
        } else {
            format!("{repo}:{tag}")
        };
        let size = size_of(row.get("UniqueSize").filter(|v| config::truthy(v)).or(row.get("Size")));
        items.push(make(format!("image:{name}"), if dangling { "reclaimable" } else { "unknown" }, size, 0,
            if dangling { "悬空" } else { "未使用" }, if dangling { "" } else { "可能用于回滚，确认后再处理" }));
    }
    let flag = |v: Option<&Value>| v.map(py_str).unwrap_or_else(|| "None".into()).to_lowercase() == "true";
    let cache: i64 = rows(&raw.df, "BuildCache").iter().filter(|r| !flag(r.get("InUse")) && !flag(r.get("Shared"))).map(|r| size_of(r.get("Size"))).sum();
    if cache != 0 {
        items.push(Item {
            device: device.into(), resource: "cache:docker-build".into(), category: "reclaimable".into(), size: cache, memory: 0,
            state: "未使用".into(), owner: String::new(), note: "可重建的构建缓存".into(),
        });
    }
    for (unit, state) in &raw.units {
        items.push(make(format!("unit:{unit}"), "unknown", 0, 0, state, ""));
    }
    for (path, size) in &raw.paths {
        items.push(make(format!("path:{path}"), "unknown", *size, 0, "", ""));
    }
    // 扩展报告的资源，内置扫描已经列出的不重复。
    for resource in &raw.extra {
        if !items.iter().any(|i| i.resource == *resource) {
            items.push(make(resource.clone(), "unknown", 0, 0, "", ""));
        }
    }
    items.sort_by(|a, b| {
        let key = |i: &Item| (CATEGORIES.iter().position(|c| *c == i.category).unwrap_or(9), -(i.size + i.memory), i.resource.clone());
        key(a).cmp(&key(b))
    });
    items
}

pub fn human(value: i64) -> String {
    let mut size = value as f64;
    for unit in ["B", "KB", "MB", "GB"] {
        if size < 1024.0 {
            return if unit == "B" { format!("{}{unit}", py_round0(size)) } else { format!("{size:.1}{unit}") };
        }
        size /= 1024.0;
    }
    format!("{size:.1}TB")
}

/// f"{x:.0f}"：四舍六入五成双。
fn py_round0(x: f64) -> String {
    format!("{x:.0}")
}

fn alerts(scan: &DeviceScan, limits: &[(&str, i64)]) -> Vec<String> {
    let mut out = Vec::new();
    if scan.disk_total != 0 && scan.disk_used * 100 >= limit(limits, "disk_percent") * scan.disk_total {
        out.push(format!("磁盘已用 {}%", (scan.disk_used * 100).div_euclid(scan.disk_total)));
    }
    if scan.memory_total != 0 && scan.memory_used * 100 >= limit(limits, "memory_percent") * scan.memory_total {
        out.push(format!("内存已用 {}%", (scan.memory_used * 100).div_euclid(scan.memory_total)));
    }
    // 普通软件目录不算舰队残留，只对 Docker 资源告警。
    let docker: Vec<&Item> = scan
        .items
        .iter()
        .filter(|i| i.category != "active" && i.category != "ignored" && DOCKER_KINDS.contains(&i.resource.split(':').next().unwrap_or("")))
        .collect();
    let large = limit(limits, "large_bytes");
    out.extend(docker.iter().filter(|i| i.size >= large).map(|i| format!("{} 占用 {}", i.resource, human(i.size))));
    let spare: i64 = docker.iter().filter(|i| i.category == "residue" || i.category == "reclaimable").map(|i| i.size).sum();
    if spare >= large {
        out.push(format!("可回收或残留合计 {}", human(spare)));
    }
    out
}

/// 读取 [residue] 阈值，非法值回退默认。
fn settings(fleet: &Fleet) -> Vec<(&'static str, i64)> {
    let raw = fleet.raw.get("residue").and_then(Value::as_object);
    DEFAULTS
        .iter()
        .map(|(k, d)| {
            let v = raw.and_then(|r| r.get(*k)).and_then(|v| if v.is_i64() { v.as_i64() } else { None }).filter(|v| *v > 0);
            (*k, v.unwrap_or(*d))
        })
        .collect()
}

/// 一台设备的额外盘点设置。
#[derive(Default)]
struct Inventory {
    /// 只在以这个用户运行时统计 rootless Podman；没有配置前缀时为空。
    podman_user: String,
    podman_prefix: String,
    contexts: Vec<String>,
}

fn inventory_settings(fleet: &Fleet, name: &str) -> Inventory {
    let host = fleet.host(name).unwrap();
    let raw = fleet.raw.get("residue").and_then(Value::as_object).and_then(|r| r.get("inventory")).and_then(Value::as_object).and_then(|i| i.get(name)).and_then(Value::as_object);
    let Some(raw) = raw else { return Inventory::default() };
    // 前缀会放进 podman 的正则过滤条件，只接受普通名字字符。
    let name_re = regex::Regex::new(r"\A[A-Za-z0-9][A-Za-z0-9_-]*\z").unwrap();
    let podman_prefix = raw.get("podman_prefix").and_then(Value::as_str).filter(|p| name_re.is_match(p)).unwrap_or_default().to_string();
    let podman_user = if podman_prefix.is_empty() { String::new() } else { host.user.clone() };
    let re = regex::Regex::new(r"^colima-[A-Za-z0-9_-]+$").unwrap();
    let mut contexts: Vec<String> = Vec::new();
    if let Some(items) = raw.get("colima_contexts").and_then(Value::as_array) {
        for item in items.iter().filter_map(Value::as_str) {
            if re.is_match(item) && !item.ends_with('\n') && !contexts.iter().any(|c| c == item) {
                contexts.push(item.into());
            }
        }
    }
    Inventory { podman_user, podman_prefix, contexts }
}

pub fn inventory_sources(fleet: &Fleet, name: &str) -> Vec<String> {
    let set = inventory_settings(fleet, name);
    let mut out: Vec<String> = if set.podman_user.is_empty() { vec![] } else { vec![format!("podman:{}*", set.podman_prefix)] };
    out.extend(set.contexts.iter().map(|c| format!("docker:{c}")));
    out
}

pub fn inventory_lines(sources: &[(String, Option<Vec<i64>>)]) -> Vec<String> {
    let labels = ["运行", "已创建", "已退出", "其他", "数据卷"];
    sources
        .iter()
        .map(|(name, counts)| {
            let body = match counts {
                None => "未知".to_string(),
                Some(c) => labels.iter().zip(c).map(|(l, n)| format!("{l} {n}")).collect::<Vec<_>>().join("  "),
            };
            format!("{name}  {body}")
        })
        .collect()
}

/// 按设备的接入方式执行只读脚本，返回（输出，错误）。
pub fn read(fleet: &Fleet, name: &str, script: &str, connected: &[String], local: &str, timeout: u64) -> (String, String) {
    let host = fleet.host(name).unwrap();
    let is_node = fleet.node(name).is_some();
    let result = if name == local {
        hc::run(&["sh".into(), "-c".into(), script.into()], Duration::from_secs(timeout), None)
    } else if is_node && connected.iter().any(|c| c == host.hc()) {
        match roles::hc_exec(host.hc(), script, timeout) {
            Ok(o) => Some(o),
            Err(e) => return (String::new(), e),
        }
    } else if is_node && (host.raw.get("parent").is_some_and(config::truthy) || host.raw.get("container").is_some_and(config::truthy)) {
        return (String::new(), "容器未接入 hc".into());
    } else {
        let argv: Vec<String> = ["ssh", "-o", "BatchMode=yes", "-o", "ConnectTimeout=8"].iter().map(|s| s.to_string()).chain([format!("{name}.hf"), script.to_string()]).collect();
        hc::run(&argv, Duration::from_secs(timeout + 5), None)
    };
    let Some(output) = result else { return (String::new(), "连接超时".into()) };
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
        let lines: Vec<&str> = roles::splitlines(&stderr).into_iter().filter(|l| !l.trim().is_empty() && !l.starts_with("**")).collect();
        let code = {
            use std::os::unix::process::ExitStatusExt;
            output.status.code().unwrap_or_else(|| -output.status.signal().unwrap_or(0))
        };
        let last = lines.last().map(|l| l.to_string()).unwrap_or_else(|| format!("退出码 {code}"));
        return (String::new(), last.chars().take(120).collect());
    }
    (String::from_utf8_lossy(&output.stdout).into_owned(), String::new())
}

fn ignored_rules(fleet: &Fleet) -> Vec<Map<String, Value>> {
    fleet
        .raw
        .get("residue")
        .and_then(Value::as_object)
        .and_then(|r| r.get("ignored"))
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(|v| v.as_object().cloned()).collect())
        .unwrap_or_default()
}

/// 保留标记的一次改动。
pub enum IgnoreEdit<'a> {
    /// 增加标记；已有标记时只更新给出的字段。
    Keep { reason: Option<&'a str>, until: Option<&'a str> },
    Remove,
}

/// 资源 ID 与到期日期的格式检查，在读写配置之前进行。
pub fn check_ignore(resource: &str, until: Option<&str>) -> Result<(), String> {
    let (kind, name) = resource.split_once(':').unwrap_or((resource, ""));
    if !IGNORE_KINDS.contains(&kind) || name.is_empty() {
        return Err(format!("资源ID {resource} 无效，写法是 <类型>:<名字>，类型为 {}", IGNORE_KINDS.join("、")));
    }
    if let Some(day) = until {
        if day.len() != 10 || parse_iso(&format!("{day}T00:00:00Z")).is_none() {
            return Err(format!("到期日期 {day} 无效，写法是 YYYY-MM-DD"));
        }
        if day < today().as_str() {
            return Err(format!("到期日期 {day} 已经过去"));
        }
    }
    Ok(())
}

/// 改写 fleet.toml 里的 [[residue.ignored]]，其余内容、注释与格式不动。
pub fn edit_ignored(text: &str, device: &str, resource: &str, edit: &IgnoreEdit) -> Result<String, String> {
    use toml_edit::{DocumentMut, InlineTable, Item as Toml, Table, TableLike, value};
    let bad = || "residue.ignored 不是配置表的列表".to_string();
    let mine = |t: &dyn TableLike| {
        let is = |key: &str, want: &str| t.get(key).and_then(Toml::as_str) == Some(want);
        is("device", device) && is("resource", resource)
    };
    let fill = |t: &mut dyn TableLike| {
        let IgnoreEdit::Keep { reason, until } = edit else { return };
        t.insert("device", value(device));
        t.insert("resource", value(resource));
        for (key, given) in [("reason", reason), ("until", until)] {
            if let Some(v) = given {
                t.insert(key, value(*v));
            }
        }
    };
    let mut doc = text.parse::<DocumentMut>().map_err(|e| e.message().to_string())?;
    let none = doc.get("residue").and_then(|r| r.get("ignored")).is_none();
    if none {
        if matches!(edit, IgnoreEdit::Remove) {
            return Err(format!("{device} 的 {resource} 没有保留标记"));
        }
        if !doc.get("residue").is_some_and(|r| r.is_inline_table()) {
            // 第一条标记追加在文件末尾，交给 toml_edit 放会插到别的表中间。
            let mut t = Table::new();
            fill(&mut t);
            let head = if text.trim().is_empty() { String::new() } else { format!("{}\n\n", text.trim_end()) };
            return Ok(format!("{head}[[residue.ignored]]\n{t}"));
        }
        doc["residue"]["ignored"] = value(toml_edit::Array::new());
    }
    let residue = doc["residue"].as_table_like_mut().ok_or("residue 不是配置表")?;
    let list = residue.get_mut("ignored").unwrap();
    let (found, left) = if let Some(tables) = list.as_array_of_tables_mut() {
        let found = tables.iter().any(|t| mine(t));
        match edit {
            IgnoreEdit::Remove => tables.retain(|t| !mine(t)),
            _ if found => tables.iter_mut().filter(|t| mine(&**t)).for_each(|t| fill(t)),
            _ => {
                let mut t = Table::new();
                fill(&mut t);
                tables.push(t);
            }
        }
        (found, tables.len())
    } else if let Some(items) = list.as_array_mut() {
        if items.iter().any(|v| !v.is_inline_table()) {
            return Err(bad());
        }
        let hit = |v: &toml_edit::Value| v.as_inline_table().is_some_and(|t| mine(t));
        let found = items.iter().any(hit);
        match edit {
            IgnoreEdit::Remove => items.retain(|v| !hit(v)),
            _ if found => items.iter_mut().filter_map(|v| v.as_inline_table_mut()).filter(|t| mine(&**t)).for_each(|t| fill(t)),
            _ => {
                let mut t = InlineTable::new();
                fill(&mut t);
                items.push(t);
            }
        }
        (found, items.len())
    } else {
        return Err(bad());
    };
    if matches!(edit, IgnoreEdit::Remove) && !found {
        return Err(format!("{device} 的 {resource} 没有保留标记"));
    }
    if left == 0 {
        residue.remove("ignored");
    }
    Ok(doc.to_string())
}

/// 把人工标记保留的资源改为已忽略；到期规则自动失效。
fn apply_ignored(items: &mut [Item], rules: &[Map<String, Value>]) {
    let day = today();
    for item in items.iter_mut().filter(|i| i.category != "active") {
        for rule in rules {
            let get = |k: &str| rule.get(k).map(py_str);
            let until = rule.get("until").filter(|v| config::truthy(v)).map(py_str);
            if get("device").as_deref() == Some(item.device.as_str())
                && get("resource").as_deref() == Some(item.resource.as_str())
                && until.as_ref().is_none_or(|u| u.as_str() >= day.as_str())
            {
                item.category = "ignored".into();
                item.note = format!("已标记保留：{}", rule.get("reason").map(py_str).unwrap_or_default());
                break;
            }
        }
    }
}

/// 只读扫描设备；离线、超时或维护中都记为错误，绝不当作没有残留。
pub fn scan(fleet: &Fleet, devices: &Devices, names: Option<&[String]>, catalog: &Catalog) -> Vec<DeviceScan> {
    let limits = settings(fleet);
    let connected = roles::connected_machines();
    let local = config::load_node().name;
    let targets: Vec<String> = match names {
        Some(n) if !n.is_empty() => n.to_vec(),
        _ => devices.iter().map(|d| d.name.clone()).collect(),
    }
    .into_iter()
    .filter(|n| roles::find(devices, n).is_some())
    .collect();
    let rules = ignored_rules(fleet);
    let one = |name: &String| -> DeviceScan {
        let set = inventory_settings(fleet, name);
        let mut result = DeviceScan { device: name.clone(), ..Default::default() };
        result.container_summary = inventory_sources(fleet, name).into_iter().map(|s| (s, None)).collect();
        if fleet.host(name).unwrap().raw.get("maintenance").is_some_and(config::truthy) {
            result.error = "维护中".into();
            return result;
        }
        let quote = crate::work::shell_quote;
        let prefix = format!(
            "inventory_podman_user={}\ninventory_podman_prefix={}\ninventory_contexts={}\n",
            quote(&set.podman_user),
            quote(&set.podman_prefix),
            quote(&set.contexts.join(" "))
        );
        let (output, error) = read(fleet, name, &format!("{prefix}{SCRIPT}"), &connected, &local, SCAN_TIMEOUT);
        result.error = error;
        if !result.error.is_empty() {
            return result;
        }
        let mut raw = parse(&output);
        for (source, counts) in result.container_summary.iter_mut() {
            *counts = raw.summary.iter().find(|(s, _)| s == source).map(|(_, c)| c.clone());
        }
        let Some((disk_total, disk_used)) = raw.disk else {
            result.error = "探测输出不完整".into();
            return result;
        };
        result.docker = raw.docker.clone();
        result.disk_total = disk_total;
        result.disk_used = disk_used;
        let (mt, mu) = raw.memory.unwrap_or((0, 0));
        result.memory_total = mt;
        result.memory_used = mu;
        let is_container = roles::find(devices, name).unwrap().form == "container";
        if is_container {
            // 容器里的 /opt 来自镜像，不是这台设备额外安装的内容。
            raw.paths.retain(|(p, _)| !p.starts_with("/opt/"));
        }
        let roles = expected_roles(fleet, devices, name);
        let mut hosted = hosted_resources(fleet, name, &raw);
        let ext = crate::ext::inventory(name, &roles);
        hosted.extend(ext.protected);
        raw.extra = ext.inventory;
        result.items = classify(name, &raw, catalog, &roles, &limits, &hosted);
        if raw.docker == "denied" && !is_container {
            result.error = "没有 Docker 权限，容器未盘点".into();
        }
        apply_ignored(&mut result.items, &rules);
        result.alerts = alerts(&result, &limits);
        result.alerts.extend(ext.problems);
        result
    };
    let mut out = Vec::new();
    for batch in targets.chunks(6) {
        let rows: Vec<DeviceScan> = std::thread::scope(|scope| {
            let handles: Vec<_> = batch.iter().map(|n| scope.spawn(|| one(n))).collect();
            handles.into_iter().map(|h| h.join().unwrap_or_default()).collect()
        });
        out.extend(rows);
    }
    out
}

fn state_file() -> std::path::PathBuf {
    paths::state_dir().join("residue.json")
}

/// 以正式登记名为准，保留纯 SSH 主机，排除已退役或改名的历史行。
pub fn load_state(fleet: &Fleet) -> (f64, Vec<DeviceScan>) {
    let Ok(text) = std::fs::read_to_string(state_file()) else { return (0.0, vec![]) };
    decode_state(fleet, &text)
}

fn decode_state(fleet: &Fleet, text: &str) -> (f64, Vec<DeviceScan>) {
    let Ok(data) = serde_json::from_str::<Value>(text) else { return (0.0, vec![]) };
    let Some(obj) = data.as_object() else { return (0.0, vec![]) };
    let mut rows = Vec::new();
    let Some(cached) = obj.get("rows").and_then(Value::as_array) else { return (0.0, rows) };
    for row in cached {
        match DeviceScan::from_json(row) {
            Some(r) if fleet.host(&r.device).is_some() => rows.push(r),
            Some(_) => continue,
            None => return (0.0, vec![]),
        }
    }
    let at = if !cached.is_empty() && rows.is_empty() { 0.0 } else { obj.get("at").and_then(Value::as_f64).unwrap_or(0.0) };
    (at, rows)
}

/// 全量扫描不继承旧结果。单机扫描只替换本次目标，包括维护、离线等错误行。
fn merge_scans(fleet: &Fleet, previous: Vec<DeviceScan>, rows: &[DeviceScan], full: bool) -> Vec<DeviceScan> {
    let mut merged = if full { Vec::new() } else { previous };
    for row in rows.iter().filter(|r| fleet.host(&r.device).is_some()) {
        match merged.iter_mut().find(|r| r.device == row.device) {
            Some(slot) => *slot = row.clone(),
            None => merged.push(row.clone()),
        }
    }
    merged
}

pub fn save_state(fleet: &Fleet, rows: &[DeviceScan], full: bool) -> Result<(), String> {
    // 只锁住读、合并和原子写入，避免并行的单机扫描覆盖彼此。
    let _lock = util::lock_exclusive(&state_file().with_extension("lock"), true).map_err(|e| e.to_string())?;
    let previous = if full { Vec::new() } else { load_state(fleet).1 };
    let merged = merge_scans(fleet, previous, rows, full);
    let payload = json!({"at": now(), "rows": merged.iter().map(DeviceScan::to_json).collect::<Vec<_>>()});
    util::atomic_write(&state_file(), pyjson::dumps(&payload).as_bytes(), 0o600).map_err(|e| util::os_error(&e, None))
}

pub fn to_json(rows: &[DeviceScan]) -> Value {
    Value::Array(rows.iter().map(DeviceScan::to_json).collect())
}

pub fn render(rows: &[DeviceScan], show_active: bool) -> String {
    let mut lines: Vec<String> = Vec::new();
    for row in rows {
        let mut head = row.device.clone();
        if row.disk_total != 0 {
            head += &format!("  磁盘 {}/{}", human(row.disk_used), human(row.disk_total));
        }
        if row.memory_total != 0 {
            head += &format!("  内存 {}/{}", human(row.memory_used), human(row.memory_total));
        }
        let counts: Vec<String> = CATEGORIES.iter().map(|c| format!("{} {}", category_label(c), row.items.iter().filter(|i| i.category == *c).count())).collect();
        lines.push(format!("{head}  {}", counts.join("  ")));
        if !row.error.is_empty() {
            lines.push(format!("  [未知] {}", row.error));
        }
        lines.extend(inventory_lines(&row.container_summary).into_iter().map(|l| format!("  {l}")));
        lines.extend(row.alerts.iter().map(|a| format!("  [告警] {a}")));
        for category in CATEGORIES {
            if category == "active" && !show_active {
                continue;
            }
            let group: Vec<&Item> = row.items.iter().filter(|i| i.category == category).collect();
            for item in group.iter().take(RENDER_LIMIT) {
                let parts: Vec<String> = [
                    if item.size != 0 { human(item.size) } else { String::new() },
                    if item.memory != 0 { format!("内存 {}", human(item.memory)) } else { String::new() },
                    item.state.clone(),
                ]
                .into_iter()
                .filter(|p| !p.is_empty())
                .collect();
                let line = format!("  [{}] {}  {}  {}", category_label(category), item.resource, parts.join("  "), item.note);
                lines.push(line.trim_end().to_string());
            }
            if group.len() > RENDER_LIMIT {
                let rest = &group[RENDER_LIMIT..];
                let total: i64 = rest.iter().map(|i| i.size).sum();
                lines.push(format!("  [{}] 其余 {} 项，合计 {}（--json 查看全部）", category_label(category), rest.len(), human(total)));
            }
        }
    }
    lines.join("\n")
}

/// 返回不能清理的原因；空字符串表示可以清理。
fn clean_check(item: &Item, purge: bool) -> String {
    let kind = item.resource.split(':').next().unwrap_or("");
    if item.category != "residue" && item.category != "reclaimable" {
        return format!("分类为{}，不能清理", category_label(&item.category));
    }
    if !DOCKER_KINDS.contains(&kind) {
        return "服务单元和目录需要人工处理".into();
    }
    if kind == "container" && !matches!(item.state.as_str(), "exited" | "created" | "dead") {
        return "容器仍在运行".into();
    }
    if kind == "volume" && !purge {
        return "卷可能含数据，需要 --purge".into();
    }
    String::new()
}

/// 资源的清理脚本：每类资源都在目标机上重新核对；不使用强制删除，也不带走容器的卷。
fn clean_script(item: &Item) -> String {
    let (kind, name) = item.resource.split_once(':').unwrap_or((item.resource.as_str(), ""));
    let q = crate::work::shell_quote(name);
    match kind {
        "container" => format!(
            "s=$(docker inspect --format {} {q}) || exit 3\ncase \"$s\" in exited|created|dead) ;; *) echo \"容器状态已变为 ${{s}}，已中止\"; exit 4 ;; esac\ndocker rm {q} >/dev/null",
            crate::work::shell_quote("{{.State.Status}}")
        ),
        "image" => format!("[ -z \"$(docker ps -aq --filter ancestor={q})\" ] || {{ echo \"镜像已被容器使用，已中止\"; exit 4; }}\ndocker image rm {q} >/dev/null"),
        "volume" => format!("[ -z \"$(docker ps -aq --filter volume={q})\" ] || {{ echo \"卷已被容器使用，已中止\"; exit 4; }}\ndocker volume rm {q} >/dev/null"),
        _ => "docker builder prune -f >/dev/null".into(),
    }
}

/// 追加一行审计记录。
fn audit(entry: Value) {
    let path = paths::state_dir().join("role-audit.jsonl");
    let _ = std::fs::create_dir_all(path.parent().unwrap());
    let mut row = Map::new();
    row.insert("at".into(), serde_json::json!(crate::pyos::now()));
    if let Value::Object(m) = entry {
        row.extend(m);
    }
    use std::io::Write;
    if let Ok(mut file) = std::fs::OpenOptions::new().create(true).append(true).open(&path) {
        let _ = file.write_all((crate::pyjson::dumps(&Value::Object(row)) + "\n").as_bytes());
    }
}

/// role clean：逐项预览或清理指定资源；每次都先重新扫描，绝不批量匹配。
pub fn clean(fleet: &Fleet, devices: &Devices, name: &str, resources: &[String], apply: bool, purge: bool, confirm_device: &str, catalog: &Catalog) -> bool {
    let row = scan(fleet, devices, Some(&[name.to_string()]), catalog).into_iter().next().unwrap_or_default();
    if !row.error.is_empty() && row.items.is_empty() {
        println!("{name} 无法扫描：{}", row.error);
        return false;
    }
    let mut ok = true;
    let mut allowed: Vec<&Item> = Vec::new();
    for resource in resources {
        let item = row.items.iter().rev().find(|i| i.resource == *resource);
        let why = match item {
            None => "资源已不存在或状态已变化".to_string(),
            Some(i) => clean_check(i, purge),
        };
        if !why.is_empty() {
            ok = false;
            println!("[拒绝] {resource}：{why}");
        } else {
            let i = item.unwrap();
            allowed.push(i);
            println!("{}", format!("[{}] {resource}  {}  {}", if apply { "将清理" } else { "预览" }, human(i.size), i.note).trim_end());
        }
    }
    if !apply {
        println!("当前只是预览，没有修改设备");
        return ok;
    }
    if !ok {
        println!("有资源被拒绝，本次没有清理任何内容");
        return false;
    }
    if purge && confirm_device != name {
        println!("--purge 需要 --confirm-device {name}");
        return false;
    }
    let connected = roles::connected_machines();
    let local = config::load_node().name;
    for item in &allowed {
        let (_, error) = read(fleet, name, &clean_script(item), &connected, &local, 60);
        audit(serde_json::json!({"device": name, "clean": item.resource, "size": item.size, "error": error}));
        if !error.is_empty() {
            println!("[失败] {}：{error}", item.resource);
            return false;
        }
        println!("[已清理] {}", item.resource);
    }
    let after = scan(fleet, devices, Some(&[name.to_string()]), catalog).into_iter().next().unwrap_or_default();
    let left: Vec<&str> = allowed
        .iter()
        .filter(|i| after.items.iter().any(|a| a.resource == i.resource) && !i.resource.starts_with("cache:"))
        .map(|i| i.resource.as_str())
        .collect();
    if !left.is_empty() {
        println!("回读仍存在：{}", left.join("、"));
    }
    left.is_empty()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cache_follows_registered_names_and_keeps_errors() {
        // 旧登记名即使被用作别名也不能继承历史盘点。
        let raw = config::parse_text("[nodes.new]\n[node_aliases]\nnew = 'old'\n[ssh_hosts.remote]\nhost = 'example.org'\n").unwrap();
        let fleet = config::parse_fleet(raw, false).unwrap();
        assert_eq!(fleet.host_by_name("old").unwrap().name, "new");
        assert_eq!(decode_state(&fleet, r#"{"at":42,"rows":[]}"#).0, 42.0);
        let row = |name: &str, error: &str| DeviceScan { device: name.into(), error: error.into(), ..Default::default() };
        let data = json!({"at": 42, "rows": [row("old", "").to_json(), row("new", "").to_json(), row("remote", "离线").to_json()]});
        let (at, previous) = decode_state(&fleet, &data.to_string());
        assert_eq!(at, 42.0);
        assert_eq!(previous.len(), 2);
        let fresh = [row("new", "维护中")];
        let one = merge_scans(&fleet, previous.clone(), &fresh, false);
        assert_eq!((&*one[0].error, &*one[1].error), ("维护中", "离线"));
        let all = merge_scans(&fleet, previous, &fresh, true);
        assert_eq!(all.len(), 1);
        let stale = json!({"at": 42, "rows": [row("old", "").to_json()]});
        assert_eq!(decode_state(&fleet, &stale.to_string()).0, 0.0);
    }

    #[test]
    fn protect_only_declared_mounts_and_ssh_extension_state() {
        // 自管容器和混有其他文件的目录仍进入人工复核。
        let cfg = "[nodes.pc]\n[ssh_hosts.remote]\nhost='example.org'\n[ssh_hosts.remote.services.web]\nport=8080\ndocker_container='web'";
        let fleet = config::parse_fleet(config::parse_text(cfg).unwrap(), false).unwrap();
        let mut raw = parse("extonly\t1\ninspect\t/web\texited\t-\timg\tdata,\ninspect\t/test\trunning\t-\timg\tother,");
        let resources = hosted_resources(&fleet, "remote", &raw);
        assert!(resources.contains(&"volume:data".into()));
        assert!(!resources.contains(&"volume:other".into()));
        let state = "path:~/.local/state/hb".to_string();
        assert!(resources.contains(&state));
        assert!(!hosted_resources(&fleet, "pc", &raw).contains(&state));
        raw.ext_only = false;
        assert!(!hosted_resources(&fleet, "remote", &raw).contains(&state));
    }

    #[test]
    fn sizes_and_dates() {
        assert_eq!(parse_size("1.5GB"), 1_500_000_000);
        assert_eq!(parse_size("512MiB (virtual 1GB)"), 512 * 1024 * 1024);
        assert_eq!(parse_size("abc"), 0);
        assert_eq!(human(1536), "1.5KB");
        assert_eq!(human(10), "10B");
        assert_eq!(parse_iso("1970-01-02T00:00:00Z"), Some(86400.0));
        assert_eq!(today().len(), 10);
    }

    #[test]
    fn ignore_edits_keep_the_rest() {
        let keep = |reason, until| IgnoreEdit::Keep { reason, until };
        let text = "# 开头\n[nodes.a]\nuser = \"x\" # 行尾\n\n[residue]\nenabled = true\n\n# 说明\n[[residue.ignored]]\ndevice = \"a\"\nresource = \"unit:u\"\nreason = \"旧\"\n\n[work]\nx = 1\n";
        let added = edit_ignored(text, "a", "container:c", &keep(Some("备用"), Some("2099-01-02"))).unwrap();
        let block = "\n[[residue.ignored]]\ndevice = \"a\"\nresource = \"container:c\"\nreason = \"备用\"\nuntil = \"2099-01-02\"\n";
        assert_eq!(added, text.replace("\n[work]", &format!("{block}\n[work]")));
        // 已有标记时原地更新，没有给出的字段不变。
        let updated = edit_ignored(&added, "a", "container:c", &keep(None, Some("2099-03-04"))).unwrap();
        assert_eq!(updated, added.replace("2099-01-02", "2099-03-04"));
        assert_eq!(edit_ignored(&added, "a", "container:c", &IgnoreEdit::Remove).unwrap(), text);
        assert!(edit_ignored(text, "b", "unit:u", &IgnoreEdit::Remove).is_err());
        // 没有 residue 段时新建，删掉最后一项后不留空列表。
        let fresh = edit_ignored("[work]\nx = 1\n", "a", "path:/opt/x", &keep(None, None)).unwrap();
        assert_eq!(fresh, "[work]\nx = 1\n\n[[residue.ignored]]\ndevice = \"a\"\nresource = \"path:/opt/x\"\n");
        assert_eq!(edit_ignored(&fresh, "a", "path:/opt/x", &IgnoreEdit::Remove).unwrap(), "[work]\nx = 1\n");
        let after = edit_ignored("[residue]\nenabled = true\n\n[work]\nx = 1\n", "a", "unit:u", &keep(None, None)).unwrap();
        assert_eq!(after, "[residue]\nenabled = true\n\n[work]\nx = 1\n\n[[residue.ignored]]\ndevice = \"a\"\nresource = \"unit:u\"\n");
        assert!(after.parse::<toml_edit::DocumentMut>().is_ok());
        assert!(edit_ignored("residue = { enabled = true }\n", "a", "unit:u", &keep(None, None)).unwrap().contains("ignored = [{"));
        // 写成行内数组的也能改。
        let inline = "residue = { ignored = [{ device = \"a\", resource = \"unit:u\" }] }\n";
        let two = edit_ignored(inline, "a", "unit:v", &keep(Some("r"), None)).unwrap();
        let rows: toml_edit::DocumentMut = two.parse().unwrap();
        assert_eq!(rows["residue"]["ignored"].as_array().unwrap().len(), 2);
        assert!(edit_ignored("residue = { ignored = [1] }\n", "a", "unit:u", &keep(None, None)).is_err());
    }

    #[test]
    fn ignore_arguments() {
        for ok in ["container:x", "unit:a.service", "path:~/.local/state/hb", "image:a:b"] {
            assert_eq!(check_ignore(ok, None), Ok(()));
        }
        for bad in ["x", "container:", "contaner:x", ""] {
            assert!(check_ignore(bad, None).is_err(), "{bad}");
        }
        assert_eq!(check_ignore("unit:a", Some(&today())), Ok(()));
        for bad in ["2099-02-30", "2099-1-2", "明天", "2001-01-01"] {
            assert!(check_ignore("unit:a", Some(bad)).is_err(), "{bad}");
        }
    }
}
