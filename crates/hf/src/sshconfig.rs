//! `~/.ssh/hf_config` 生成与 `~/.ssh/config` 的 Include。

use std::fs;
use std::path::{Path, PathBuf};

use serde_json::Value;

use crate::config::{Fleet, Node};
use crate::routes;
use crate::ssh_access::{self, Policy};
use crate::{paths, util, work};

const INCLUDE_MARK: &str = "# herdr-fleet：为舰队节点生成的 Host <节点>.hf（hf config apply 维护）";
const LOCAL_ROUTES: [&str; 4] = ["direct", "clash", "tailscale", "parent"];

/// 一次连接的线路选择。
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Selection {
    pub via: Option<String>,
    pub local_route: Option<String>,
    pub entry: Option<String>,
    pub egress: Option<String>,
}

impl Selection {
    pub fn parse(spec: &str) -> Result<Selection, String> {
        let text = spec.trim();
        if text.is_empty() || text == "auto" {
            return Ok(Selection::default());
        }
        let selection = if let Some(rest) = text.strip_prefix("via:") {
            let parts: Vec<&str> = rest.split('/').collect();
            if parts[0].is_empty() || !matches!(parts.len(), 1 | 3) {
                return Err(format!("线路 '{spec}' 应为 via:<跳板> 或 via:<跳板>/<首跳>/<出站>"));
            }
            let (entry, egress) = if parts.len() == 3 { (Some(parts[1].to_string()), Some(parts[2].to_string())) } else { (None, None) };
            Selection { via: Some(parts[0].to_string()), entry, egress, local_route: None }
        } else {
            Selection { local_route: Some(text.to_string()), ..Default::default() }
        };
        selection.validate()?;
        Ok(selection)
    }

    pub fn validate(&self) -> Result<(), String> {
        if self.via.is_some() && self.local_route.is_some() {
            return Err("一次连接只能选择本机线路或 SSH 跳板".into());
        }
        if let Some(r) = &self.local_route {
            if !LOCAL_ROUTES.contains(&r.as_str()) && crate::routes::named_key(r).is_none() {
                return Err(format!("本机线路应为 {} 或 route:<线路名>", LOCAL_ROUTES.join(" / ")));
            }
        }
        if (self.entry.is_some() || self.egress.is_some()) && self.via.is_none() {
            return Err("首跳和出站方式需要同时指定 SSH 跳板".into());
        }
        if self.entry.as_deref().is_some_and(|e| !crate::config::JUMP_ENTRY.contains(&e)) {
            return Err(format!("首跳方式应为 {}", crate::config::JUMP_ENTRY.join(" / ")));
        }
        if self.egress.as_deref().is_some_and(|e| !crate::config::JUMP_EGRESS.contains(&e)) {
            return Err(format!("出站方式应为 {}", crate::config::JUMP_EGRESS.join(" / ")));
        }
        Ok(())
    }

    pub fn automatic(&self) -> bool {
        self.via.is_none() && self.local_route.is_none()
    }

    pub fn spec(&self) -> String {
        if let Some(via) = &self.via {
            let path = if self.entry.is_some() || self.egress.is_some() {
                format!("/{}/{}", self.entry.as_deref().unwrap_or("auto"), self.egress.as_deref().unwrap_or("system"))
            } else {
                String::new()
            };
            return format!("via:{via}{path}");
        }
        self.local_route.clone().unwrap_or_else(|| "auto".into())
    }

    /// 线路菜单里的名称（Selection.label）。
    pub fn label(&self, fleet: &Fleet) -> String {
        if let Some(via) = &self.via {
            return format!("经跳板 {}", fleet.host_by_name(via).map(|n| n.display_name().to_string()).unwrap_or_else(|| via.clone()));
        }
        crate::connections::local_route_label(self.local_route.as_deref().unwrap_or("")).unwrap_or_else(|| "自动选路".into())
    }

    pub fn token(&self) -> String {
        if self.automatic() {
            return String::new();
        }
        let raw = self.spec().replace("via:", "via-").replace('/', "-").to_lowercase();
        let mut out = String::new();
        let mut in_bad = false;
        for c in raw.chars() {
            if c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-' {
                out.push(c);
                in_bad = false;
            } else if !in_bad {
                out.push('-');
                in_bad = true;
            }
        }
        out.trim_matches('-').to_string()
    }
}

fn is_named_session(name: &str) -> bool {
    !matches!(name, "." | ".." | "default") && !name.is_empty() && name.len() <= 64 && name.chars().all(|c| c.is_ascii_alphanumeric() || "._-".contains(c))
}

/// 各会话挂载指定的线路：[(节点, [Selection…])]，按首次出现的顺序。
fn route_aliases(fleet: &Fleet) -> Vec<(String, Vec<Selection>)> {
    let mut found: Vec<(String, Vec<Selection>)> = Vec::new();
    let Some(sessions) = fleet.raw.get("sessions").and_then(Value::as_object) else { return found };
    for cfg in sessions.values() {
        let Some(cfg) = cfg.as_object() else { continue };
        let mounted: Vec<String> = cfg
            .get("machines")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .filter(|item| item.split_once('/').is_some_and(|(n, r)| !n.is_empty() && is_named_session(r)))
            .map(str::to_string)
            .collect();
        for (label, spec) in cfg.get("routes").and_then(Value::as_object).into_iter().flatten() {
            let Some(spec) = spec.as_str() else { continue };
            if !mounted.contains(label) {
                continue;
            }
            let Ok(selection) = Selection::parse(spec) else { continue };
            if selection.automatic() {
                continue;
            }
            let node = label.split('/').next().unwrap_or("").to_string();
            if fleet.host(&node).is_none() {
                continue;
            }
            let entry = match found.iter_mut().position(|(n, _)| *n == node) {
                Some(i) => &mut found[i].1,
                None => {
                    found.push((node, vec![]));
                    &mut found.last_mut().unwrap().1
                }
            };
            if entry.iter().all(|s| s.spec() != selection.spec()) {
                entry.push(selection);
            }
        }
    }
    found
}

fn block(node: &Node, hosts: &str, proxy: &str, known_hosts: &Path, policy: Option<&Policy>, me: &str, pin_alias: bool) -> Vec<String> {
    let device = policy.and_then(|p| p.device(&node.name));
    let user = match device {
        Some(d) => d["account"].as_str().unwrap_or("").to_string(),
        None => node.raw.get("user").filter(|u| crate::config::truthy(u)).and_then(Value::as_str).map(str::to_string).unwrap_or_else(|| node.user.clone()),
    };
    let mut lines = vec![format!("Host {hosts}"), format!("    HostName {}", node.name)];
    if !user.is_empty() {
        lines.push(format!("    User {user}"));
    }
    lines.extend([format!("    ProxyCommand {proxy}"), "    ServerAliveInterval 15".into(), "    ServerAliveCountMax 4".into()]);
    if let (Some(_), Some(p)) = (device, policy) {
        let identity = ssh_access::identity(p, me, "").map(|p| p.to_string_lossy().into_owned()).unwrap_or_else(|_| "/dev/null".into());
        lines.extend([
            format!("    IdentityFile \"{identity}\""), "    IdentitiesOnly yes".into(), "    IdentityAgent none".into(), "    ForwardAgent no".into(),
            "    ControlMaster no".into(), "    ControlPath none".into(), "    PreferredAuthentications publickey".into(),
            "    GlobalKnownHostsFile /dev/null".into(), "    UpdateHostKeys no".into(),
        ]);
    }
    if device.is_some_and(|d| d.get("host_keys").is_none_or(|k| !crate::config::truthy(k))) {
        lines.insert(1, format!("    # 警告：{0} 在 SSH 策略中没有已核对的主机公钥，连接会报 Host key verification failed；执行 hb ssh enroll {0} --host-keys <文件> 登记", node.name));
    }
    if device.is_some() || node.raw.get("host_keys").is_some_and(crate::config::truthy) {
        lines.extend([format!("    HostKeyAlias {}", node.name), format!("    UserKnownHostsFile {}", known_hosts.display()), "    StrictHostKeyChecking yes".into()]);
    } else {
        if pin_alias {
            lines.push(format!("    HostKeyAlias {}", node.name));
        }
        lines.push("    StrictHostKeyChecking accept-new".into());
    }
    lines.push(String::new());
    lines
}

pub fn render(fleet: &Fleet, me: &str, hf: &str, known_hosts: &Path, policy: Option<&Policy>) -> String {
    let mut lines = vec!["# 由 hb 生成，请勿手改；修改舰队配置后执行 hb config apply。".to_string(), String::new()];
    let aliases = route_aliases(fleet);
    let q = work::shell_quote;
    for node in fleet.hosts() {
        let carriers = routes::routes_for(fleet, node).iter().any(|r| matches!(r.kind.as_str(), "ssh" | "tailscale" | "jump" | "parent"));
        if node.name == me || !carriers {
            continue;
        }
        let hosts = [node.name.as_str(), node.alias.as_str()].iter().filter(|n| !n.is_empty()).map(|n| format!("{n}.hf")).collect::<Vec<_>>().join(" ");
        lines.extend(block(node, &hosts, &format!("{} connect {}", q(hf), node.name), known_hosts, policy, me, false));
        for selection in aliases.iter().find(|(n, _)| *n == node.name).map(|(_, s)| s.as_slice()).unwrap_or(&[]) {
            let token = selection.token();
            let host = if token.is_empty() { format!("{}.hf", node.name) } else { format!("{}--{token}.hf", node.name) };
            lines.extend(block(node, &host, &format!("{} connect {} {}", q(hf), node.name, q(&selection.spec())), known_hosts, policy, me, true));
        }
    }
    lines.join("\n")
}

/// 确保 Include 在首个 Host/Match 之前。
pub fn place_include(text: &str) -> String {
    let lines: Vec<&str> = text.split_inclusive('\n').collect();
    let is_section = |l: &str| {
        let t = l.trim_start();
        let word: String = t.chars().take_while(|c| !c.is_whitespace()).collect();
        (word.eq_ignore_ascii_case("host") || word.eq_ignore_ascii_case("match")) && t.len() > word.len()
    };
    let wanted = |l: &str| {
        let t = l.trim();
        let mut parts = t.split_whitespace();
        parts.next() == Some("Include") && parts.next() == Some("hf_config") && parts.next().is_none() && l.trim_start().starts_with("Include")
    };
    let first = lines.iter().position(|l| is_section(l)).unwrap_or(lines.len());
    if lines[..first].iter().any(|l| wanted(l)) {
        return text.to_string();
    }
    let kept: String = lines.iter().filter(|l| !wanted(l) && l.trim_end_matches('\n') != INCLUDE_MARK).copied().collect();
    format!("{INCLUDE_MARK}\nInclude hf_config\n\n{kept}")
}

pub fn install(fleet: &Fleet, policy: Option<&Policy>, hf: &str) -> Result<Vec<String>, String> {
    let ssh_dir = paths::home().join(".ssh");
    if !ssh_dir.exists() {
        fs::create_dir_all(&ssh_dir).map_err(|e| util::os_error(&e, Some(&ssh_dir)))?;
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(&ssh_dir, fs::Permissions::from_mode(0o700));
    }
    let known = routes::write_known_hosts(fleet, policy).map_err(|e| util::os_error(&e, None))?;
    let text = render(fleet, &crate::config::load_node().name, hf, &known, policy);
    let path = ssh_dir.join("hf_config");
    let mut notes = Vec::new();
    if fs::read_to_string(&path).ok().as_deref() != Some(text.as_str()) {
        util::atomic_write(&path, text.as_bytes(), 0o600).map_err(|e| util::os_error(&e, Some(&path)))?;
        notes.push(format!("已更新 {}", path.display()));
    }
    let cfg: PathBuf = ssh_dir.join("config");
    let current = fs::read_to_string(&cfg).unwrap_or_default();
    let fixed = place_include(&current);
    if fixed != current {
        let mode = fs::metadata(&cfg).map(|m| std::os::unix::fs::PermissionsExt::mode(&m.permissions()) & 0o777).unwrap_or(0o600);
        util::atomic_write(&cfg, fixed.as_bytes(), mode).map_err(|e| util::os_error(&e, Some(&cfg)))?;
        notes.push(format!("已在 {} 开头加入 Include hf_config", cfg.display()));
    }
    Ok(notes)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn selections() {
        assert_eq!(Selection::parse("via:vps/clash/direct").unwrap().token(), "via-vps-clash-direct");
        assert_eq!(Selection::parse("auto").unwrap().spec(), "auto");
        assert!(Selection::parse("via:").is_err());
        assert!(Selection::parse("bogus").is_err());
        assert_eq!(Selection::parse("via:Box_1").unwrap().token(), "via-box-1");
    }

    #[test]
    fn named_route_selection() {
        let named = Selection::parse("route:wireguard").unwrap();
        assert_eq!((named.spec().as_str(), named.token().as_str()), ("route:wireguard", "route-wireguard"));
        assert_eq!(named.local_route.as_deref(), Some("wireguard").map(|n| format!("route:{n}")).as_deref());
        assert!(!named.automatic());
        // 具名键不能为空，也不能带空格或斜杠（斜杠是 via 路径的分隔符）。
        assert!(Selection::parse("route:").is_err());
        assert!(Selection::parse("route:a b").is_err());
        assert!(Selection::parse("route:a/b").is_err());
        assert!(Selection::parse("route:wireguard").unwrap().validate().is_ok());
    }

    #[test]
    fn include() {
        assert_eq!(place_include("Host a\n"), format!("{INCLUDE_MARK}\nInclude hf_config\n\nHost a\n"));
        let ok = "Include hf_config\nHost a\n";
        assert_eq!(place_include(ok), ok);
    }
}
