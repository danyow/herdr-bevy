//! `hb config apply`：拉取配置并重新生成本机文件。

use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde_json::{Map, Value, json};

use crate::agents::Agent;
use crate::config::{self, Fleet, truthy};
use crate::{fleetgit, hc, paths, pyjson, routes, util, work};

const STALE_SECONDS: f64 = 6.0 * 3600.0;

fn now() -> f64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs_f64()).unwrap_or(0.0)
}

pub fn mode_of(path: &Path, default: u32) -> u32 {
    use std::os::unix::fs::PermissionsExt;
    fs::metadata(path).map(|m| m.permissions().mode() & 0o777).unwrap_or(default)
}

pub fn write(path: &Path, text: &str, mode: u32) -> Result<(), String> {
    util::atomic_write(path, text.as_bytes(), mode).map_err(|e| util::os_error(&e, Some(path)))
}

// ---- shell.sh ----

fn entry_ok(ep: &str) -> bool {
    ep.chars().next().is_some_and(|c| c.is_ascii_alphanumeric()) && ep.chars().all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
}

pub fn shell_render(agents: &[Agent], hf: &str, hc_bin: &str) -> String {
    let q = work::shell_quote;
    let mut lines: Vec<String> = [
        "# 由 hb 根据舰队配置生成，请勿手工修改；修改配置后运行 hb config apply。".to_string(),
        format!("__hf_bin={}", q(hf)),
        format!("__hf_hc={}", q(hc_bin)),
        String::new(),
    ]
    .to_vec();
    lines.extend(
        [
            "# 非登录 shell 未必继承 ~/.local/bin，补入 hb 所在目录以找到同装的 hc 和 agent。",
            "__hf_bin_dir=$(dirname -- \"$__hf_bin\")",
            "case \":${PATH:-}:\" in",
            "    *\":$__hf_bin_dir:\"*) ;;",
            "    *) PATH=\"$__hf_bin_dir${PATH:+:$PATH}\"; export PATH ;;",
            "esac",
            "",
            "# agent 正常退出后清除会话记录，只有被中断（例如机器重启）的会话才会自动恢复。",
            "__hf_launch() {",
            "    command \"$__hf_bin\" launch \"$@\"",
            "    __hf_rc=$?",
            "    if [ -n \"${HC_TERMINAL_ID:-}\" ]; then",
            "        command \"$__hf_hc\" label \"$HC_TERMINAL_ID\" hf.session= >/dev/null 2>&1",
            "    fi",
            "    return $__hf_rc",
            "}",
            "",
        ]
        .map(str::to_string),
    );
    let mut entries: Vec<String> = Vec::new();
    for agent in agents {
        for ep in agent.all_entrypoints() {
            if !entries.contains(&ep) {
                entries.push(ep);
            }
        }
    }
    entries.sort();
    for ep in entries.iter().filter(|e| entry_ok(e)) {
        // 必须分两行：shell 先解析整行再执行，写在一行时别名还没解除，函数定义会被展开成语法错误。
        lines.push(format!("unalias {ep} 2>/dev/null"));
        lines.push(format!("{ep}() {{ __hf_launch {ep} \"$@\"; }}"));
    }
    lines.extend(
        [
            "",
            "# hc 终端中的新 shell 第一次显示提示符时检查是否需要恢复会话。",
            "__hf_restore_once() {",
            "    if [ -n \"${ZSH_VERSION:-}\" ]; then",
            "        precmd_functions=(${precmd_functions:#__hf_restore_once})",
            "    else",
            "        PROMPT_COMMAND=\"${PROMPT_COMMAND#__hf_restore_once;}\"",
            "    fi",
            "    unset -f __hf_restore_once",
            "    __hf_cmd=\"$(command \"$__hf_bin\" restore --auto 2>/dev/null)\"",
            "    if [ -n \"$__hf_cmd\" ]; then eval \"$__hf_cmd\"; fi",
            "    unset __hf_cmd",
            "}",
            "case $- in",
            "    *i*)",
            "        if [ -n \"${HC_TERMINAL_ID:-}\" ] && [ -z \"${HB_NO_RESTORE:-}\" ]; then",
            "            if [ -n \"${ZSH_VERSION:-}\" ]; then",
            "                precmd_functions+=(__hf_restore_once)",
            "            else",
            "                PROMPT_COMMAND=\"__hf_restore_once;${PROMPT_COMMAND:-}\"",
            "            fi",
            "        fi",
            "        # 配置过期时在后台拉取，不阻塞 shell 启动。",
            "        ( command \"$__hf_bin\" config apply --if-stale >/dev/null 2>&1 & )",
            "        ;;",
            "esac",
            "",
        ]
        .map(str::to_string),
    );
    lines.join("\n")
}

fn shell_file() -> PathBuf {
    paths::config_dir().join("shell.sh")
}

/// 本机运行中的 hc core 是否缺少 SHELL（缺少时恢复终端会退回 /bin/sh）。
pub fn core_missing_shell() -> bool {
    let Ok(entries) = fs::read_dir("/proc") else { return false };
    let uid = unsafe { libc::getuid() };
    let mut found = false;
    for entry in entries.filter_map(Result::ok) {
        let name = entry.file_name();
        if !name.to_string_lossy().chars().all(|c| c.is_ascii_digit()) {
            continue;
        }
        use std::os::unix::fs::MetadataExt;
        let path = entry.path();
        let Ok(meta) = fs::metadata(&path) else { continue };
        if meta.uid() != uid {
            continue;
        }
        let Ok(cmdline) = fs::read(path.join("cmdline")) else { continue };
        if !cmdline.windows(b"herdr-core\0serve".len()).any(|w| w == b"herdr-core\0serve") {
            continue;
        }
        found = true;
        if let Ok(environ) = fs::read(path.join("environ")) {
            if environ.split(|b| *b == 0).any(|e| e.starts_with(b"SHELL=")) {
                return false;
            }
        }
    }
    found
}

fn ensure_core_shell() -> Vec<String> {
    if !cfg!(target_os = "linux") || !core_missing_shell() {
        return vec![];
    }
    let account = unsafe {
        let pw = libc::getpwuid(libc::getuid());
        if pw.is_null() {
            return vec![];
        }
        std::ffi::CStr::from_ptr((*pw).pw_shell).to_string_lossy().into_owned()
    };
    let shell_name = Path::new(&account).file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    if shell_name != "bash" && shell_name != "zsh" {
        return vec![];
    }
    let base = std::env::var("XDG_CONFIG_HOME").ok().filter(|v| !v.is_empty()).map(PathBuf::from).unwrap_or_else(|| paths::home().join(".config"));
    let path = base.join("herdr-core/config.toml");
    let text = fs::read_to_string(&path).unwrap_or_default();
    if text.lines().any(|l| l.trim_start().starts_with("shell") && l.trim_start()["shell".len()..].trim_start().starts_with('=')) {
        return vec![];
    }
    if let Some(dir) = path.parent() {
        let _ = fs::create_dir_all(dir);
    }
    // TOML 顶层键必须写在第一个表之前。
    if write(&path, &format!("shell = [\"{account}\"]\n{text}"), 0o644).is_err() {
        return vec![];
    }
    vec![format!("已设置 hc 恢复 shell：{account}（新终端和下次恢复时生效）")]
}

// ---- agent hook ----

fn hook_events(kind: &str) -> &'static [&'static str] {
    match kind {
        "codex" => &["SessionStart", "PostToolUse", "Stop"],
        "agy" => &["SessionStart"],
        _ => &["SessionStart", "SessionEnd", "PostToolUse", "Stop"],
    }
}

pub fn hook_target(kind: &str) -> PathBuf {
    let env_dir = |var: &str, default: &str| std::env::var(var).ok().filter(|v| !v.is_empty()).map(PathBuf::from).unwrap_or_else(|| paths::home().join(default));
    match kind {
        "codex" => env_dir("CODEX_HOME", ".codex").join("hooks.json"),
        "agy" => env_dir("GEMINI_DIR", ".gemini").join("config").join("hooks.json"),
        _ => env_dir("CLAUDE_CONFIG_DIR", ".claude").join("settings.json"),
    }
}

/// agy 的 hooks.json 顶层按命名块组织，SessionStart 为扁平 handler 列表。
fn merge_agy_hooks(data: &mut Map<String, Value>, hf: &str) -> bool {
    let mut changed = false;
    let command = format!("{hf} hook agy");
    let mut found = false;
    for spec in data.values_mut() {
        let Some(handlers) = spec.as_object_mut().and_then(|s| s.get_mut("SessionStart")).and_then(Value::as_array_mut) else { continue };
        for h in handlers.iter_mut() {
            let Some(obj) = h.as_object_mut() else { continue };
            let current = obj.get("command").map(|c| c.as_str().map(str::to_string).unwrap_or_else(|| c.to_string())).unwrap_or_default();
            if is_ours(&current, "agy") {
                found = true;
                if obj.get("command").and_then(Value::as_str) != Some(command.as_str()) {
                    obj.insert("command".into(), json!(command));
                    changed = true;
                }
            }
        }
    }
    if !found {
        if !data.get("hb").is_some_and(Value::is_object) {
            data.insert("hb".into(), json!({}));
        }
        let block = data.get_mut("hb").unwrap().as_object_mut().unwrap();
        if !block.get("SessionStart").is_some_and(Value::is_array) {
            block.insert("SessionStart".into(), json!([]));
        }
        block.get_mut("SessionStart").unwrap().as_array_mut().unwrap().push(json!({"type": "command", "command": command, "timeout": 10}));
        changed = true;
    }
    changed
}

fn remove_agy_hooks(data: &mut Map<String, Value>) -> bool {
    let mut changed = false;
    let names: Vec<String> = data.keys().cloned().collect();
    for name in names {
        let mut remove_block = false;
        if let Some(Value::Object(spec)) = data.get_mut(&name) {
            let events: Vec<String> = spec.keys().cloned().collect();
            for event in events {
                let Some(items) = spec.get(&event).and_then(Value::as_array).cloned() else { continue };
                let kept: Vec<Value> = items
                    .iter()
                    .filter(|h| {
                        let cmd = h.as_object().and_then(|o| o.get("command")).map(crate::role_catalog::py_str).unwrap_or_default();
                        !(h.is_object() && is_ours(&cmd, "agy"))
                    })
                    .cloned()
                    .collect();
                if kept.len() != items.len() {
                    changed = true;
                    if kept.is_empty() {
                        spec.shift_remove(&event);
                    } else {
                        spec.insert(event, Value::Array(kept));
                    }
                }
            }
            if (name == "hb" || name == "hf") && spec.is_empty() {
                remove_block = true;
            }
        }
        if remove_block {
            data.shift_remove(&name);
        }
    }
    changed
}

pub fn has_agy_hook(data: &Map<String, Value>) -> bool {
    data.values()
        .filter_map(Value::as_object)
        .flat_map(|spec| spec.values())
        .filter_map(Value::as_array)
        .flatten()
        .filter_map(Value::as_object)
        .any(|h| is_ours(&h.get("command").map(crate::role_catalog::py_str).unwrap_or_default(), "agy"))
}

pub fn ccswitch_agy_configs() -> Vec<PathBuf> {
    if std::env::var("GEMINI_DIR").is_ok_and(|v| !v.is_empty()) {
        return vec![];
    }
    let root = paths::home().join(".cc-switch").join("agy");
    let Ok(entries) = fs::read_dir(&root) else { return vec![] };
    let mut dirs: Vec<PathBuf> = entries.filter_map(Result::ok).map(|e| e.path().join("config")).filter(|p| p.is_dir()).collect();
    dirs.sort();
    dirs
}

fn sync_agy_ccswitch(primary: &Path, hf: &str) -> bool {
    let mut changed = false;
    for cfg in ccswitch_agy_configs() {
        let dest = cfg.join("hooks.json");
        match fs::symlink_metadata(&dest) {
            Err(_) => {
                if std::os::unix::fs::symlink(primary, &dest).is_ok() {
                    changed = true;
                }
            }
            Ok(meta) if !meta.file_type().is_symlink() && meta.is_file() => {
                let Ok(text) = fs::read_to_string(&dest) else { continue };
                let Ok(Value::Object(mut sub)) = serde_json::from_str::<Value>(&text) else { continue };
                if merge_agy_hooks(&mut sub, hf) {
                    let _ = write(&dest, &(pyjson::dumps_indent(&Value::Object(sub), 2) + "\n"), mode_of(&dest, 0o600));
                    changed = true;
                }
            }
            _ => {}
        }
    }
    changed
}

fn uninstall_agy_ccswitch() -> bool {
    let mut changed = false;
    for cfg in ccswitch_agy_configs() {
        let dest = cfg.join("hooks.json");
        let Ok(meta) = fs::symlink_metadata(&dest) else { continue };
        if meta.file_type().is_symlink() || !meta.is_file() {
            continue;
        }
        let Ok(text) = fs::read_to_string(&dest) else { continue };
        let Ok(Value::Object(mut sub)) = serde_json::from_str::<Value>(&text) else { continue };
        if remove_agy_hooks(&mut sub) {
            let _ = write(&dest, &(pyjson::dumps_indent(&Value::Object(sub), 2) + "\n"), mode_of(&dest, 0o600));
            changed = true;
        }
    }
    changed
}

/// hb 写的 hook。
pub fn is_ours(command: &str, agent: &str) -> bool {
    let c = command.trim();
    let tail = format!("hb hook {agent}");
    c == tail || c.ends_with(&format!("/{tail}"))
}

fn merge_hooks(data: &mut Map<String, Value>, hf: &str, agent: &str) -> bool {
    let mut changed = false;
    let command = format!("{hf} hook {agent}");
    if !data.get("hooks").is_some_and(Value::is_object) {
        data.insert("hooks".into(), json!({}));
    }
    let hooks = data.get_mut("hooks").unwrap().as_object_mut().unwrap();
    for event in hook_events(agent) {
        let groups = hooks.entry(event.to_string()).or_insert(json!([]));
        let Some(groups) = groups.as_array_mut() else { continue };
        let mut found = false;
        for group in groups.iter_mut() {
            for h in group.get_mut("hooks").and_then(Value::as_array_mut).into_iter().flatten() {
                let current = h.get("command").map(|c| c.as_str().map(str::to_string).unwrap_or_else(|| c.to_string())).unwrap_or_default();
                if is_ours(&current, agent) {
                    found = true;
                    if h.get("command").and_then(Value::as_str) != Some(command.as_str()) {
                        h["command"] = json!(command);
                        changed = true;
                    }
                }
            }
        }
        if !found {
            let mut group = Map::new();
            if agent == "claude" && *event == "PostToolUse" {
                group.insert("matcher".into(), json!("Write|Edit|MultiEdit|NotebookEdit|Bash|mcp__.*"));
            }
            group.insert("hooks".into(), json!([{"type": "command", "command": command, "timeout": 10}]));
            groups.push(Value::Object(group));
            changed = true;
        }
    }
    changed
}

/// /tmp 是小内存盘（例如 256M）时，Claude Code 的会话 scratchpad 容易把它写满；
/// 此时在 settings.json 的 env 里把临时目录放到家目录所在磁盘。已有设置时不覆盖。
pub fn small_tmp() -> bool {
    let path = std::ffi::CString::new("/tmp").unwrap();
    let mut st: libc::statvfs = unsafe { std::mem::zeroed() };
    if unsafe { libc::statvfs(path.as_ptr(), &mut st) } != 0 {
        return false;
    }
    let total = st.f_blocks as u64 * st.f_frsize as u64;
    total > 0 && total < 1 << 30
}

fn merge_tmpdir(data: &mut Map<String, Value>, small: bool) -> bool {
    let env = match data.get("env") {
        None => Map::new(),
        Some(Value::Object(m)) => m.clone(),
        Some(_) => return false,
    };
    if env.get("CLAUDE_CODE_TMPDIR").is_some_and(|v| !matches!(v, Value::Null) && v != "" && v != false) || !small {
        return false;
    }
    let mut env = env;
    env.insert("CLAUDE_CODE_TMPDIR".into(), json!(paths::home().join(".cache").join("claude-tmp").to_string_lossy()));
    data.insert("env".into(), Value::Object(env));
    true
}

pub fn install_hook(kind: &str, hf: &str) -> String {
    let path = hook_target(kind);
    if !path.parent().is_some_and(Path::is_dir) {
        return format!("{kind}: 未安装，跳过");
    }
    let mut data: Map<String, Value> = match fs::read_to_string(&path) {
        Err(_) => Map::new(),
        Ok(text) => match serde_json::from_str::<Value>(&text) {
            Ok(Value::Object(m)) => m,
            Ok(_) => Map::new(),
            Err(e) => return format!("{kind}: {} 不是合法 JSON，未修改（{}）", path.display(), pyjson::loads_error(&text, &e)),
        },
    };
    if kind == "agy" {
        let changed = merge_agy_hooks(&mut data, hf);
        if changed && write(&path, &(pyjson::dumps_indent(&Value::Object(data), 2) + "\n"), mode_of(&path, 0o600)).is_err() {
            return format!("{kind}: 写入 {} 失败", path.display());
        }
        let synced = sync_agy_ccswitch(&path, hf);
        if !changed && !synced {
            return format!("{kind}: 已是最新");
        }
        return format!("{kind}: 已写入 {}", path.display());
    }
    let mut changed = merge_hooks(&mut data, hf, kind);
    if kind == "claude" {
        changed = merge_tmpdir(&mut data, small_tmp()) || changed;
    }
    if !changed {
        return format!("{kind}: 已是最新");
    }
    if write(&path, &(pyjson::dumps_indent(&Value::Object(data), 2) + "\n"), mode_of(&path, 0o600)).is_err() {
        return format!("{kind}: 写入 {} 失败", path.display());
    }
    let note = if kind == "codex" { "；Codex 会在下次启动时请求信任新 hook" } else { "" };
    format!("{kind}: 已写入 {}{note}", path.display())
}

/// 移除本机某类 agent hook。
pub fn uninstall_hook(kind: &str) -> String {
    let path = hook_target(kind);
    if kind == "agy" {
        let mut changed = false;
        if let Some(Value::Object(mut data)) = fs::read_to_string(&path).ok().and_then(|t| serde_json::from_str::<Value>(&t).ok()) {
            if remove_agy_hooks(&mut data) {
                let _ = write(&path, &(pyjson::dumps_indent(&Value::Object(data), 2) + "\n"), mode_of(&path, 0o600));
                changed = true;
            }
        }
        changed = uninstall_agy_ccswitch() || changed;
        return if changed { format!("{kind}: 已移除") } else { format!("{kind}: 无需处理") };
    }
    let Ok(text) = fs::read_to_string(&path) else { return format!("{kind}: 无需处理") };
    let Ok(Value::Object(mut data)) = serde_json::from_str::<Value>(&text) else { return format!("{kind}: 无需处理") };
    let mut changed = false;
    if let Some(Value::Object(hooks)) = data.get_mut("hooks") {
        let events: Vec<String> = hooks.keys().cloned().collect();
        for event in events {
            let groups = hooks.get(&event).and_then(Value::as_array).cloned().unwrap_or_default();
            let mut kept = Vec::new();
            for group in groups {
                let inner: Vec<Value> = group.get("hooks").and_then(Value::as_array).cloned().unwrap_or_default();
                let left: Vec<Value> = inner
                    .iter()
                    .filter(|h| {
                        let command = h.get("command").map(crate::role_catalog::py_str).unwrap_or_default();
                        !is_ours(&command, kind)
                    })
                    .cloned()
                    .collect();
                if left.len() != inner.len() {
                    changed = true;
                }
                if !left.is_empty() {
                    let mut group = group.as_object().cloned().unwrap_or_default();
                    group.insert("hooks".into(), Value::Array(left));
                    kept.push(Value::Object(group));
                }
            }
            if kept.is_empty() {
                hooks.shift_remove(&event);
            } else {
                hooks.insert(event, Value::Array(kept));
            }
        }
    }
    if !changed {
        return format!("{kind}: 无需处理");
    }
    let _ = write(&path, &(pyjson::dumps_indent(&Value::Object(data), 2) + "\n"), mode_of(&path, 0o600));
    format!("{kind}: 已移除")
}

/// 先展开 profile，再合并显式角色。
pub fn declared_roles(raw: &Map<String, Value>) -> Vec<String> {
    let profile = raw.get("profile").map(|p| p.as_str().map(str::to_string).unwrap_or_else(|| p.to_string())).unwrap_or_default();
    let mut out: Vec<String> = crate::roles::all_profiles().find(|(n, _)| *n == profile).map(|(_, r)| r.iter().map(|s| s.to_string()).collect()).unwrap_or_default();
    for role in raw.get("roles").and_then(Value::as_array).into_iter().flatten() {
        let role = role.as_str().map(str::to_string).unwrap_or_else(|| role.to_string());
        if !out.contains(&role) {
            out.push(role);
        }
    }
    out
}

pub fn wants_agent_hooks(fleet: &Fleet, name: &str) -> bool {
    let Some(host) = fleet.host(name) else { return true };
    if !host.raw.contains_key("roles") && !host.raw.contains_key("profile") {
        return true;
    }
    let agents = crate::roles::agent_roles();
    declared_roles(&host.raw).iter().any(|r| agents.contains(&r.as_str()))
}

// ---- GitHub 专用 key ----

pub const CONFIG_KEY_FILE: &str = "hf-config-deploy";
const SOURCE_KEY_FILE: &str = "hf-github-deploy";
const KNOWN_HOSTS_FILE: &str = "hf_github_known_hosts";
const GITHUB_HOST_KEY: &str = "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIOMqqnkVzrm0SdG6UOoqKLsabgH5C9okWi0dh2l9GKJl";
const SSH_OPTIONS: &str = "-o IdentitiesOnly=yes -o IdentityAgent=none -o BatchMode=yes -o ConnectTimeout=15 -o HostName=ssh.github.com -o Port=443 -o StrictHostKeyChecking=yes";
pub const LEGACY_BEGIN: &str = "# BEGIN hf GitHub deploy";
const LEGACY_END: &str = "# END hf GitHub deploy";

pub fn repo_slug(url: &str) -> String {
    let url = url.trim();
    let ssh = regex::Regex::new(r"^(?:git\+)?(?:ssh://)?(?:[^@/]+@)?github\.com[:/]([\w.-]+)/([\w.-]+?)(?:\.git)?/?$").unwrap();
    let https = regex::Regex::new(r"^(?:git\+)?https://github\.com/([\w.-]+)/([\w.-]+?)(?:\.git)?/?$").unwrap();
    ssh.captures(url).or_else(|| https.captures(url)).map(|c| format!("{}/{}", &c[1], &c[2])).unwrap_or_default()
}

pub fn ssh_command_shell(file: &str) -> String {
    format!("ssh -F /dev/null -i '$HOME/.ssh/{file}' {SSH_OPTIONS} -o UserKnownHostsFile='$HOME/.ssh/{KNOWN_HOSTS_FILE}'")
}

pub fn node_script(set_config_ssh: bool, config_dir: &str) -> String {
    let command = ssh_command_shell(CONFIG_KEY_FILE);
    let switch = if set_config_ssh { "1" } else { "0" };
    format!(
        r#"set -e
d="$HOME/.ssh"; mkdir -p "$d"; chmod 700 "$d"
hfdir={config_dir}
cfg="$hfdir/node.toml"
name=$(sed -n 's/^name = "\(.*\)"$/\1/p' "$cfg" 2>/dev/null || true)
controller=$(sed -n 's/^controller = \(.*\)$/\1/p' "$cfg" 2>/dev/null || true)
created=0
for pair in config:{CONFIG_KEY_FILE} source:{SOURCE_KEY_FILE}; do
  kind=${{pair%%:*}}; k="$d/${{pair#*:}}"
  [ -f "$k" ] || created=1
  [ -f "$k" ] || ssh-keygen -q -t ed25519 -N "" -C "hf-$kind-${{name:-node}}" -f "$k" </dev/null
  [ -f "$k.pub" ] || ssh-keygen -y -f "$k" > "$k.pub"
done
printf '[ssh.github.com]:443 %s\n' "{GITHUB_HOST_KEY}" > "$d/{KNOWN_HOSTS_FILE}.tmp" && mv "$d/{KNOWN_HOSTS_FILE}.tmp" "$d/{KNOWN_HOSTS_FILE}"
state=norepo
repo="$hfdir/fleet"
if [ {switch} = 1 ] && [ -d "$repo/.git" ]; then
  want="{command}"
  if [ "$(git -C "$repo" config --get core.sshCommand || true)" = "$want" ]; then state=same
  else git -C "$repo" config core.sshCommand "$want"; state=changed; fi
fi
printf 'HF-GITHUB-KEYS %s\n' "$(printf '{{"config":"%s","source":"%s","controller":"%s","ssh":"%s","created":"%s"}}' \
  "$(cut -d' ' -f1,2 "$d/{CONFIG_KEY_FILE}.pub")" "$(cut -d' ' -f1,2 "$d/{SOURCE_KEY_FILE}.pub")" "$controller" "$state" "$created")"
"#
    )
}

pub fn short_key(text: &str) -> String {
    let parts: Vec<&str> = text.split_whitespace().collect();
    if parts.len() >= 2 { format!("{} {}", parts[0], parts[1]) } else { String::new() }
}

pub fn key_ok(key: &str) -> bool {
    regex::Regex::new(r"^(ssh-ed25519|ssh-rsa|ecdsa-sha2-nistp\d+) [A-Za-z0-9+/=]+$").unwrap().is_match(key)
}

/// 节点脚本的结果：Ok((配置公钥, ssh 状态)) 或 Err(说明)。
fn run_node_script(switch: bool) -> Result<(String, String), String> {
    let quoted = work::shell_quote(&paths::config_dir().to_string_lossy());
    let output = hc::run(&["sh".into(), "-c".into(), node_script(switch, &quoted)], Duration::from_secs(60), None).ok_or("⚠ 准备 GitHub 专用 key 超时")?;
    let text = String::from_utf8_lossy(&output.stdout).into_owned() + &String::from_utf8_lossy(&output.stderr);
    let code = output.status.code().unwrap_or(-1);
    let line = text.lines().rev().find(|l| l.starts_with("HF-GITHUB-KEYS ")).unwrap_or("");
    let fail = |e: String| format!("⚠ 准备 GitHub 专用 key 失败：{e}");
    if code != 0 || line.is_empty() {
        let tail = text.trim().lines().last().map(str::to_string).unwrap_or_else(|| format!("退出码 {code}"));
        return Err(fail(tail.chars().take(200).collect()));
    }
    let data: Value = serde_json::from_str(line.split_once(' ').unwrap().1).map_err(|_| fail(format!("无法解析：{}", line.chars().take(120).collect::<String>())))?;
    let (config_key, source_key) = (short_key(data["config"].as_str().unwrap_or("")), short_key(data["source"].as_str().unwrap_or("")));
    if !key_ok(&config_key) || !key_ok(&source_key) {
        return Err(fail("节点返回的公钥格式无效".into()));
    }
    if config_key == source_key {
        return Err(fail("配置 key 与源码 key 相同，GitHub 不允许同一把 key 跨仓库复用".into()));
    }
    Ok((config_key, data["ssh"].as_str().unwrap_or("").to_string()))
}

fn remove_legacy_ssh_block() -> Option<String> {
    let path = paths::home().join(".ssh/config");
    let text = fs::read_to_string(&path).ok()?;
    let pattern = format!(r"(?ms)^{}\n.*?^{}\n?", regex::escape(LEGACY_BEGIN), regex::escape(LEGACY_END));
    let new = regex::Regex::new(&pattern).unwrap().replace_all(&text, "").into_owned();
    if new == text {
        return None;
    }
    if let Err(e) = write(&path, &new, 0o600) {
        return Some(format!("⚠ 清理旧的 GitHub ssh 配置失败：{e}"));
    }
    Some(format!("已从 {} 移除全局 GitHub 部署段（hb 改为按仓库指定专用 key）", path.display()))
}

fn ensure_github_keys(fleet: &Fleet) -> Vec<String> {
    if !fleetgit::is_repo() || repo_slug(&fleetgit::config_source(fleet)).is_empty() {
        return vec![];
    }
    let (config_key, _) = match run_node_script(false) {
        Ok(v) => v,
        Err(e) => return vec![e],
    };
    let mut notes = Vec::new();
    let me = config::load_node().name;
    let registered = fleet.node(&me).and_then(|n| n.raw.get("github_keys")).and_then(|g| g.get("config")).map(|c| c.as_str().map(str::to_string).unwrap_or_else(|| c.to_string())).unwrap_or_default();
    if short_key(&registered) == config_key {
        match run_node_script(true) {
            Ok((_, state)) => {
                if state == "changed" {
                    notes.push(format!("配置仓库改用专用 key ~/.ssh/{CONFIG_KEY_FILE}"));
                }
            }
            Err(e) => return vec![e],
        }
    } else {
        notes.push("⚠ 本机 GitHub 公钥尚未登记，暂不切换配置仓库的 key；请在控制端执行 hb fleet github-keys --apply".into());
    }
    notes.extend(remove_legacy_ssh_block());
    notes
}

// ---- 控制端互信 ----

const TRUST_BEGIN: &str = "# >>> herdr-fleet 控制端公钥（由 hf 管理，请勿手改）>>>";
const TRUST_END: &str = "# <<< herdr-fleet <<<";

fn sync_authorized_keys(fleet: &Fleet) -> Option<String> {
    let me = config::load_node().name;
    let key_re = regex::Regex::new(r"^(ssh-(ed25519|rsa)|ecdsa-sha2-\S+) [A-Za-z0-9+/=]+").unwrap();
    let mut keys: Vec<String> = fleet
        .nodes
        .iter()
        .filter(|n| n.name != me)
        .filter_map(|n| {
            let key = n.raw.get("ssh_key").filter(|k| truthy(k)).map(|k| k.as_str().map(str::to_string).unwrap_or_else(|| k.to_string())).unwrap_or_default();
            let key = key.trim().to_string();
            key_re.is_match(&key).then(|| {
                let parts: Vec<&str> = key.split_whitespace().collect();
                format!("{} {} hf:{}", parts[0], parts[1], n.name)
            })
        })
        .collect();
    keys.sort();
    keys.dedup();
    let path = paths::home().join(".ssh/authorized_keys");
    let old = fs::read_to_string(&path).unwrap_or_default();
    if keys.is_empty() && !old.contains(TRUST_BEGIN) {
        return None;
    }
    let pattern = format!(r"(?s){}.*?{}\n?", regex::escape(TRUST_BEGIN), regex::escape(TRUST_END));
    let mut new = regex::Regex::new(&pattern).unwrap().replace_all(&old, "").into_owned();
    if !keys.is_empty() {
        if !new.is_empty() && !new.ends_with('\n') {
            new.push('\n');
        }
        new += &format!("{TRUST_BEGIN}\n{}\n{TRUST_END}\n", keys.join("\n"));
    }
    if new == old {
        return None;
    }
    let dir = path.parent().unwrap();
    let _ = fs::create_dir_all(dir);
    use std::os::unix::fs::PermissionsExt;
    let _ = fs::set_permissions(dir, fs::Permissions::from_mode(0o700));
    write(&path, &new, 0o600).ok()?;
    let names: Vec<&str> = keys.iter().map(|k| k.rsplit("hf:").next().unwrap_or("")).collect();
    Some(format!("已更新 ~/.ssh/authorized_keys：授权控制端 {}", if names.is_empty() { "无".to_string() } else { names.join(", ") }))
}

// ---- Herdr 配置 ----

pub fn herdr_bin() -> Option<PathBuf> {
    hc::find_tool("herdr")
}

pub fn herdr_config_path() -> PathBuf {
    let base = std::env::var("XDG_CONFIG_HOME").ok().filter(|v| !v.is_empty()).map(PathBuf::from).unwrap_or_else(|| paths::home().join(".config"));
    base.join("herdr/config.toml")
}

fn section_name(line: &str) -> Option<String> {
    let t = line.trim();
    (t.starts_with('[') && t.ends_with(']') && !t[1..t.len() - 1].contains(']') && t.len() > 2).then(|| t[1..t.len() - 1].trim().to_string())
}

/// 写成 JSON 字符串。
fn json_str(value: &str) -> String {
    pyjson::dumps(&json!(value))
}

/// 在 [terminal] 节中设置 default_shell，返回是否变化（set_terminal_default_shell，只用到设置分支）。
fn set_terminal_default_shell(value: &str) -> Result<bool, String> {
    let path = herdr_config_path();
    let text = fs::read_to_string(&path).unwrap_or_default();
    let mut lines: Vec<String> = text.lines().map(str::to_string).collect();
    let (mut section, mut start, mut end) = (None::<String>, None, None);
    for (i, line) in lines.iter().enumerate() {
        if let Some(name) = section_name(line) {
            if section.as_deref() == Some("terminal") && end.is_none() {
                end = Some(i);
            }
            if name == "terminal" {
                start = Some(i);
            }
            section = Some(name);
        }
    }
    if start.is_some() && end.is_none() {
        end = Some(lines.len());
    }
    let key_re = regex::Regex::new(r"^\s*default_shell\s*=\s*(.*?)\s*(#.*)?$").unwrap();
    let wanted = json_str(value);
    if let (Some(s), Some(e)) = (start, end) {
        let mut done = false;
        for i in s + 1..e {
            if let Some(m) = key_re.captures(&lines[i].clone()) {
                let old_raw = m.get(1).map(|x| x.as_str()).unwrap_or("").to_string();
                let comment = m.get(2).map(|x| x.as_str()).unwrap_or("");
                let prev = regex::Regex::new(r"hf-previous=(.*)$").unwrap().captures(comment).map(|c| c[1].trim().to_string());
                let old = prev.unwrap_or(old_raw);
                let keep = if !old.is_empty() && old != wanted { format!(" hf-previous={old}") } else { String::new() };
                lines[i] = format!("default_shell = {wanted}  # 由 hb 设置{keep}");
                done = true;
                break;
            }
        }
        if !done {
            lines.insert(s + 1, format!("default_shell = {wanted}  # 由 hb 设置"));
        }
    } else {
        if lines.last().is_some_and(|l| !l.trim().is_empty()) {
            lines.push(String::new());
        }
        lines.push("[terminal]".into());
        lines.push(format!("default_shell = {wanted}  # 由 hb 设置"));
    }
    let new = lines.join("\n") + if lines.is_empty() { "" } else { "\n" };
    if new == text {
        return Ok(false);
    }
    write(&path, &new, mode_of(&path, 0o644))?;
    Ok(true)
}

fn disable_agent_resume() -> Result<bool, String> {
    let path = herdr_config_path();
    let text = fs::read_to_string(&path).unwrap_or_default();
    let mut lines: Vec<String> = text.lines().map(str::to_string).collect();
    let wanted = "resume_agents_on_restore = false  # 由 hb 设置：agent 常驻 hc，Herdr 不自行恢复";
    let key_re = regex::Regex::new(r"^\s*resume_agents_on_restore\s*=\s*(.*?)\s*(#.*)?$").unwrap();
    let (mut section, mut start, mut replaced) = (None::<String>, None, false);
    for i in 0..lines.len() {
        if let Some(name) = section_name(&lines[i]) {
            if name == "session" {
                start = Some(i);
            }
            section = Some(name);
            continue;
        }
        if section.as_deref() == Some("session") && key_re.is_match(&lines[i]) {
            if lines[i].trim() == wanted {
                return Ok(false);
            }
            lines[i] = wanted.into();
            replaced = true;
            break;
        }
    }
    if !replaced {
        match start {
            Some(s) => lines.insert(s + 1, wanted.into()),
            None => {
                if lines.last().is_some_and(|l| !l.trim().is_empty()) {
                    lines.push(String::new());
                }
                lines.push("[session]".into());
                lines.push(wanted.into());
            }
        }
    }
    let new = lines.join("\n") + "\n";
    if new == text {
        return Ok(false);
    }
    write(&path, &new, mode_of(&path, 0o644))?;
    Ok(true)
}

fn herdr_env() -> Vec<(String, String)> {
    std::env::vars().filter(|(k, _)| !k.starts_with("HERDR_")).collect()
}

pub fn herdr_run(args: &[&str], socket: Option<&str>, timeout: u64) -> Option<std::process::Output> {
    let exe = herdr_bin()?;
    let mut command = std::process::Command::new(exe);
    command.args(args).env_clear().envs(herdr_env()).stdin(std::process::Stdio::null());
    if let Some(s) = socket {
        command.env("HERDR_SOCKET_PATH", s);
    }
    let child = command.stdout(std::process::Stdio::piped()).stderr(std::process::Stdio::piped()).spawn().ok()?;
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = tx.send(child.wait_with_output());
    });
    rx.recv_timeout(Duration::from_secs(timeout)).ok()?.ok()
}

/// Herdr 会话列表：[(名称, socket, 运行中)]。
pub fn herdr_sessions() -> Vec<(String, String, bool)> {
    let Some(out) = herdr_run(&["session", "list", "--json"], None, 10).filter(|o| o.status.success()) else { return vec![] };
    let data: Value = serde_json::from_slice(&out.stdout).unwrap_or(Value::Null);
    let mut list: Vec<(String, String, bool)> = data["sessions"].as_array().into_iter().flatten().map(|s| {
        (s["name"].as_str().unwrap_or("").to_string(), s["socket_path"].as_str().unwrap_or("").to_string(), config::truthy(&s["running"]))
    }).collect();
    mark_aliases(&mut list, |s| &s.1, |s| &mut s.2);
    list
}

/// socket 是指向另一个会话 socket 的链接（Whip 扫码配对时把默认 socket 指向所选会话）。
pub fn socket_alias(path: &str, others: &[String]) -> bool {
    let p = std::path::Path::new(path);
    if path.is_empty() || !p.is_symlink() {
        return false;
    }
    let real = |x: &str| std::fs::canonicalize(x).map(|r| r.to_string_lossy().into_owned()).unwrap_or_else(|_| x.to_string());
    let mine = real(path);
    others.iter().any(|o| o != path && real(o) == mine)
}

/// 链接出来的会话与它指向的是同一个服务端：按未运行处理，避免窗格和订阅算两遍。
pub fn mark_aliases<T>(items: &mut [T], socket: impl Fn(&T) -> &String, running: impl Fn(&mut T) -> &mut bool) {
    let paths: Vec<String> = items.iter().map(|i| socket(i).clone()).collect();
    for item in items.iter_mut() {
        let alias = socket_alias(socket(item), &paths);
        let flag = running(item);
        if *flag && alias {
            *flag = false;
        }
    }
}

pub fn reload_config() {
    if herdr_bin().is_none() {
        return;
    }
    for (name, socket, running) in herdr_sessions() {
        if running && herdr_run(&["server", "reload-config"], Some(&socket), 10).is_none_or(|o| !o.status.success()) {
            crate::util::log("WARNING", &format!("Herdr 会话 {name} 重新加载配置失败"));
        }
    }
}

const HF_KEYS: [(&str, &str, &str); 4] = [
    ("prefix+f", "herdr.bevy.open", "舰队看板（hb）"),
    ("prefix+shift+f", "herdr.bevy.machines", "本会话的远程机器（hb）"),
    ("prefix+t", "herdr.bevy.work", "工作台：工作树与会话（hb）"),
    ("prefix+shift+c", "herdr.bevy.reclaim", "一键回收工作树（hb）"),
];

fn ensure_keybindings() -> Vec<String> {
    let path = herdr_config_path();
    let text = fs::read_to_string(&path).unwrap_or_default();
    let data = if text.is_empty() {
        Map::new()
    } else {
        match config::parse_text(&text) {
            Ok(d) => d,
            Err(e) => return vec![format!("Herdr 配置无法解析，未修改快捷键：{e}")],
        }
    };
    let entries = data.get("keys").and_then(|k| k.get("command")).and_then(Value::as_array).cloned().unwrap_or_default();
    let used: Vec<(String, String)> = entries.iter().map(|e| (e["key"].as_str().unwrap_or("").to_string(), e["command"].as_str().unwrap_or("").to_string())).collect();
    let mut notes = Vec::new();
    let mut new = text.clone();
    for (key, command, desc) in HF_KEYS {
        let block = format!("[[keys.command]]\nkey = \"{key}\"\ntype = \"plugin_action\"\ncommand = \"{command}\"\ndescription = \"{desc}\"\n");
        if let Some((_, existing)) = used.iter().find(|(k, _)| k == key) {
            if existing != command {
                notes.push(format!("快捷键 {key} 已被 {existing} 占用，未修改"));
            }
            continue;
        }
        let gap = if new.ends_with('\n') || new.is_empty() { "" } else { "\n" };
        new = format!("{new}{gap}\n{block}");
        notes.push(format!("已添加快捷键 {key} → {desc}"));
    }
    if new != text && write(&path, &new, mode_of(&path, 0o644)).is_ok() {
        reload_config();
    }
    notes
}

pub fn pane_shell_script() -> PathBuf {
    paths::config_dir().join("bin/hf-pane-shell")
}

pub fn ensure_pane_shell(hf: &str) -> Vec<String> {
    let mut notes = Vec::new();
    let script = pane_shell_script();
    let q = work::shell_quote(hf);
    let text = format!("#!/bin/sh\n# Herdr 窗格默认 shell：交给 hb 放进 hc；hb 无法运行时退回普通 shell。\nif {q} --version >/dev/null 2>&1; then exec {q} pane-shell; fi\nexec \"${{SHELL:-/bin/sh}}\"\n");
    if fs::read_to_string(&script).ok().as_deref() != Some(text.as_str()) && write(&script, &text, 0o755).is_ok() {
        notes.push(format!("已更新 {}", script.display()));
    }
    if herdr_bin().is_some() {
        if set_terminal_default_shell(&script.to_string_lossy()).unwrap_or(false) {
            reload_config();
            notes.push("已设置 Herdr [terminal] default_shell，新窗格将运行在 hc 中".into());
        }
        if disable_agent_resume().unwrap_or(false) {
            reload_config();
            notes.push("已设置 Herdr [session] resume_agents_on_restore = false，重启后由 hc 接回 agent".into());
        }
    }
    notes
}

pub fn ensure_controller_files(hf: &str) -> Vec<String> {
    let mut notes = ensure_pane_shell(hf);
    if herdr_bin().is_some() {
        notes.extend(ensure_keybindings());
    }
    notes
}

// ---- apply ----

fn stamp() -> PathBuf {
    paths::state_dir().join("applied.json")
}

fn apply_files(fleet: &Fleet, version: &str, strict: bool) -> Result<Vec<String>, String> {
    let mut notes = Vec::new();
    let hf = routes::hf_bin();
    let hc_bin = hc::find_tool("hc").map(|p| p.to_string_lossy().into_owned()).unwrap_or_else(|| "hc".into());
    let text = shell_render(&fleet.agents, &hf, &hc_bin);
    let path = shell_file();
    if fs::read_to_string(&path).ok().as_deref() != Some(text.as_str()) {
        write(&path, &text, 0o644)?;
        notes.push(format!("已更新 {}", path.display()));
    }
    if !crate::shell::disabled() {
        notes.extend(crate::shell::install_rc()?.into_iter().map(|rc| format!("已在 {rc} 中加入 source 行")));
        let dir = Path::new(&hf).parent().map(Path::to_path_buf).unwrap_or_default();
        notes.extend(crate::shell::install_path(&dir)?.into_iter().map(|f| format!("已在 {f} 中加入 hb 路径")));
    }
    notes.extend(ensure_core_shell());
    if wants_agent_hooks(fleet, &config::load_node().name) {
        let mut kinds: Vec<&str> = fleet.agents.iter().map(|a| a.hook.as_str()).filter(|h| !h.is_empty()).collect();
        kinds.sort();
        kinds.dedup();
        for kind in kinds {
            notes.push(install_hook(kind, &hf));
        }
    }
    let (managed_ssh, ssh_notes) = crate::ssh_manage::apply_from_repo(fleet);
    notes.extend(ssh_notes);
    let policy = crate::ssh_access::runtime().ok().flatten();
    match crate::sshconfig::install(fleet, policy.as_ref(), &hf) {
        Ok(n) => notes.extend(n),
        Err(e) if strict => return Err(e),
        Err(e) => notes.push(format!("⚠ 生成 ssh 配置失败：{e}")),
    }
    notes.extend(crate::standby::refresh(fleet));
    notes.extend(ensure_github_keys(fleet));
    if !managed_ssh {
        notes.extend(sync_authorized_keys(fleet));
    }
    let node = config::load_node();
    if node.controller {
        notes.extend(ensure_controller_files(&hf));
    } else if herdr_bin().is_some() {
        notes.extend(ensure_pane_shell(&hf));
    }
    write(&stamp(), &pyjson::dumps(&json!({"pulled": now(), "head": version})), 0o600)?;
    Ok(notes)
}

/// 拉取配置（可选）并重新生成本机文件。
pub fn apply(if_stale: bool, expected: &str) -> Result<Vec<String>, String> {
    apply_with(if_stale, "", expected)
}

/// 跟踪分支已确认包含刚推送的提交时跳过拉取。
pub fn apply_pushed(pushed: &str) -> Result<Vec<String>, String> {
    apply_with(false, pushed, "")
}

fn apply_with(if_stale: bool, pushed: &str, expected: &str) -> Result<Vec<String>, String> {
    let mut notes = Vec::new();
    if if_stale {
        let last = fs::read_to_string(stamp()).ok().and_then(|t| serde_json::from_str::<Value>(&t).ok()).and_then(|v| v["pulled"].as_f64()).unwrap_or(0.0);
        if now() - last < STALE_SECONDS {
            return Ok(notes);
        }
    }
    if fleetgit::is_repo() && expected.is_empty() {
        let confirmed = !pushed.is_empty() && {
            let _lock = fleetgit::config_lock()?;
            fleetgit::head() == pushed
                && fleetgit::git(&["rev-parse", "--verify", "@{upstream}"], false, 60)?.stdout.trim() == pushed
        };
        notes.push(if confirmed { "跟踪分支已确认提交，跳过拉取".into() } else { fleetgit::pull() });
    }
    let _apply_lock = util::lock_exclusive(&paths::state_dir().join("apply.lock"), false).map_err(|e| util::os_error(&e, None))?;
    let (fleet, version, dirty) = {
        let _lock = fleetgit::config_lock()?;
        let version = if fleetgit::is_repo() { fleetgit::head() } else { String::new() };
        let dirty = !version.is_empty() && fleetgit::git(&["diff", "--quiet", &version, "--", "fleet.toml"], false, 60)?.code != 0;
        if !expected.is_empty() && (version != expected || dirty) {
            return Err(format!("本机配置冲突，无法应用 {}（本机 {}）", &expected[..8.min(expected.len())], &version[..8.min(version.len())]));
        }
        (config::load_fleet()?, version, dirty)
    };
    notes.extend(apply_files(&fleet, if dirty { "" } else { &version }, !expected.is_empty())?);
    Ok(notes)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn claude_tmpdir_only_when_tmp_is_small() {
        let mut data = Map::new();
        assert!(!merge_tmpdir(&mut data, false));
        assert!(data.is_empty());
        let mut data = json!({"env": {"A": "1"}}).as_object().unwrap().clone();
        assert!(merge_tmpdir(&mut data, true));
        assert_eq!(data["env"]["A"], "1");
        assert!(data["env"]["CLAUDE_CODE_TMPDIR"].as_str().unwrap().ends_with("/.cache/claude-tmp"));
        assert!(!merge_tmpdir(&mut data, true));
        let mut kept = json!({"env": {"CLAUDE_CODE_TMPDIR": "/custom"}}).as_object().unwrap().clone();
        assert!(!merge_tmpdir(&mut kept, true));
        assert_eq!(kept["env"]["CLAUDE_CODE_TMPDIR"], "/custom");
    }

    /// 用户已有同名别名时也要能加载，并且命令经过 hb。
    #[test]
    fn shell_sh_overrides_existing_aliases() {
        let path = std::env::temp_dir().join(format!("hf-alias-{}.sh", std::process::id()));
        fs::write(&path, shell_render(&crate::agents::defaults(), "/bin/echo", "/bin/echo")).unwrap();
        let script = format!("alias claude='claude --flag'\nalias codex='codex --flag'\n. {}\nclaude hi\ncodex hi\n", path.display());
        for (shell, args) in [("bash", ["-O", "expand_aliases"].as_slice()), ("zsh", ["-f", "-o", "aliases"].as_slice())] {
            // 开发机不一定装了 zsh。
            let Ok(out) = std::process::Command::new(shell).args(args).args(["-c", &script]).env_remove("HC_TERMINAL_ID").output() else { continue };
            assert_eq!(String::from_utf8_lossy(&out.stderr), "", "{shell}");
            assert_eq!(String::from_utf8_lossy(&out.stdout), "launch claude hi\nlaunch codex hi\n", "{shell}");
        }
        let _ = fs::remove_file(&path);
    }
}
