//! 只有 hc 的受管连接可以复用已授权的首跳。

use std::cell::Cell;
use std::collections::BTreeSet;
use std::fs;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt};
use std::process::{Command, Stdio};
use std::time::Duration;

use sha2::{Digest, Sha256};

use crate::{config, connect, hc, routes::Route, ssh_access, util};

thread_local! { static FOR_HC: Cell<bool> = const { Cell::new(false) }; }

pub fn for_hc<T>(build: impl FnOnce() -> T) -> T {
    FOR_HC.with(|flag| {
        flag.set(true);
        let result = build();
        flag.set(false);
        result
    })
}

fn socket_name(revision: i64, source: &str, target: &str, argv: &[String]) -> String {
    let bytes = serde_json::to_vec(&(revision, source, target, argv)).expect("SSH 参数应能序列化");
    format!("{:x}", Sha256::digest(bytes))[..32].into()
}

pub fn prepare(
    argv: &mut [String], fleet: &config::Fleet, target: &config::Node, route: &Route,
    policy: &ssh_access::Policy,
) -> Result<(), String> {
    if !FOR_HC.with(Cell::get) || !policy.active() || !matches!(route.kind.as_str(), "ssh" | "tailscale")
        || !route.jump.is_empty() || !route.proxy_argv.is_empty() || !route.proxy.is_empty() {
        return Ok(());
    }
    let source = config::load_node().name;
    let Some(local) = fleet.host(&source) else { return Ok(()) };
    if !local.raw.get("ssh_reuse").and_then(|v| v.as_array())
        .is_some_and(|targets| targets.iter().any(|n| n == &target.name))
        || !policy.decide(&source, &target.name).allowed {
        return Ok(());
    }
    let Some(index) = argv.iter().position(|arg| arg == "ControlPath=none") else { return Ok(()) };
    let Some(runtime) = std::env::var_os("XDG_RUNTIME_DIR") else { return Ok(()) };
    let directory = std::path::PathBuf::from(runtime).join("hf-ssh");
    match fs::DirBuilder::new().mode(0o700).create(&directory) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(e) => return Err(format!("无法创建 SSH 复用目录：{e}")),
    }
    let meta = fs::symlink_metadata(&directory).map_err(|e| e.to_string())?;
    if !meta.is_dir() || meta.uid() != unsafe { libc::geteuid() } || meta.permissions().mode() & 0o077 != 0 {
        return Err("SSH 复用目录权限不安全".into());
    }
    let socket = directory.join(socket_name(policy.revision(), &source, &target.name, argv));
    let lock_path = socket.with_extension("lock");
    let _lock = util::lock_exclusive(&lock_path, false).map_err(|e| e.to_string())?;
    if ssh_access::runtime()?.is_none_or(|current| current.revision() != policy.revision()) {
        return Err("SSH 策略已更新，请重新连接".into());
    }
    let option = format!("ControlPath={}", socket.display());
    argv[index] = option.clone();
    let check = |operation: &str| {
        let mut args = argv.to_vec();
        args.splice(1..1, ["-O".into(), operation.into()]);
        hc::run(&args, Duration::from_secs(3), None)
    };
    let pid = |out: Option<std::process::Output>| {
        let out = out.filter(|o| o.status.success())?;
        let message = String::from_utf8_lossy(&out.stderr);
        message.split_once("(pid=")?.1.split_once(')')?.0.parse::<u32>().ok()
    };
    let existing = pid(check("check"));
    let master = if let Some(pid) = existing { pid } else {
        let status = Command::new(&argv[0])
            .args(["-M", "-N", "-f", "-o", "ControlPersist=30"])
            .args(&argv[1..]).stdin(Stdio::null()).stdout(Stdio::null()).status()
            .map_err(|e| e.to_string())?;
        if !status.success() {
            return Err(format!("无法建立到 {} 的 SSH 主连接", target.display_name()));
        }
        pid(check("check")).ok_or("无法核对 SSH 主连接进程")?
    };
    let nodes = BTreeSet::from([source, target.name.clone()]);
    match connect::remember_master(&nodes, master, policy.revision()) {
        Ok(true) => Ok(()),
        result => {
            let _ = check("exit");
            Err(result.err().unwrap_or_else(|| "无法登记 SSH 主连接".into()))
        }
    }
}


#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn socket_scopes_authorization_and_transport() {
        let args = vec!["ssh".into(), "user@host".into()];
        let same = socket_name(1, "source", "host", &args);
        assert_ne!(same, socket_name(2, "source", "host", &args));
        assert_ne!(same, socket_name(1, "other", "host", &args));
        assert_ne!(same, socket_name(1, "source", "host", &["ssh".into(), "user@other".into()]));
    }
}
