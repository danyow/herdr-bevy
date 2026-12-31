//! 设备端内部子命令 `hb internal <名字> …`：在设备上执行的辅助操作。
//!
//! - 不在帮助与命令树（assets/cli.json）里出现，只由 hb 自己在设备上调用；协议通常是
//!   标准输入一行 JSON 任务、标准输出最后一行 JSON 回执。
//! - `hb internal --has <名字>`：本版本有这个子命令时退出 0，否则退出 1（调用方据此判断设备上的 hb 是否够新）；
//!   有扩展登记了它但本机不可用时退出 4，装 hb 解决不了。
//! - 调用方用 [`argv`] 生成在设备上执行的命令：设备上找不到 hb、或 hb 太旧没有这个子命令时，以 [`MISSING_CODE`]
//!   退出并在标准错误写 [`MISSING_MARK`]，不做任何事；调用方识别后用 [`ensure_hf`] 从发布仓库安装 hb，再试一次。
//!
//! 新增子命令：在 [`NAMES`] 登记名字，在 [`main`] 里分派到实现模块。

use hf_ext_sdk::{UNAVAILABLE_CODE, UNAVAILABLE_MARK};

use crate::provision;

/// 已实现的内部子命令。`--has` 据此回答；调用方生成命令行时也据此核对名字（拼错时在本机就报错）。
pub const NAMES: &[&str] = &[
    "ssh-keyfiles",
    "ssh-live",
    crate::internal_traffic::NAME,
    crate::internal_ssh_logins::NAME,
    crate::internal_punch::NAME,
    "clash-profile",
    "derp-admit",
    "derp-certname",
    "port-check",
    "rdp-display",
    "relay-tcp",
    "hc-addresses",
    "merge-block",
    "herdr-sessions",
    "herdr-start",
    "node-exec",
    crate::standby::DEVICE,
    crate::standby::GATE,
];

/// 设备上没有可用的 hb（或没有这个子命令）时的退出码与标准错误标记。
pub const MISSING_CODE: i32 = 97;
pub const MISSING_MARK: &str = "hf-internal-missing";

pub fn main(args: &[String]) -> i32 {
    match args.first().map(String::as_str) {
        Some("--has") => {
            let name = args.get(1).map(String::as_str).unwrap_or("");
            if NAMES.contains(&name) { 0 } else { crate::ext::internal_has(name) }
        }
        Some(name) if NAMES.contains(&name) => dispatch(name, &args[1..]),
        // 内置表里没有的，看是不是扩展登记的。
        Some(name) => crate::ext::internal(name, &args[1..]).unwrap_or_else(|| {
            eprintln!("hb internal：没有子命令 {name}");
            2
        }),
        None => {
            eprintln!("用法：hb internal <名字> …（只供 hb 在设备上调用）");
            2
        }
    }
}

fn dispatch(name: &str, args: &[String]) -> i32 {
    use crate::internal_misc as m;
    match name {
        "ssh-keyfiles" => crate::ssh_keyfiles::internal_main(args),
        "ssh-live" => crate::internal_ssh_live::main(args),
        crate::internal_traffic::NAME => crate::internal_traffic::main(args),
        crate::internal_ssh_logins::NAME => crate::internal_ssh_logins::main(args),
        crate::internal_punch::NAME => crate::internal_punch::main(args),
        "clash-profile" => crate::internal_clash_profile::main(args),
        "derp-admit" => crate::internal_derp_admit::internal_main(args),
        "derp-certname" => crate::internal_derp_admit::certname_main(args),
        "port-check" => m::port_check(args),
        "rdp-display" => crate::rdp_display::main(args),
        "relay-tcp" => m::pipe_tcp(args),
        "hc-addresses" => m::hc_addresses(args),
        "merge-block" => m::merge_block(args),
        "herdr-sessions" => m::herdr_sessions(args),
        "herdr-start" => m::herdr_start(args),
        "node-exec" => m::node_exec(args),
        crate::standby::DEVICE => crate::standby::device_main(args),
        crate::standby::GATE => crate::standby::gate_main(args),
        _ => unreachable!("{name} 已登记在 NAMES 但没有分派"),
    }
}

/// 在设备上执行 `hb internal <名字> <参数…>` 的 shell 脚本：先找 hb 并核对它有这个子命令，
/// 找不到或太旧时以 MISSING_CODE 退出（不做任何事）。`sudo` 为真时以 root 执行（`sudo -n`）。
/// 名字属于扩展时，见 [`crate::ext::device_script`]。
pub fn script(name: &str, args: &[String], sudo: bool) -> String {
    if !NAMES.contains(&name) {
        if let Some((ext, names)) = crate::ext::internal_owner(name) {
            return crate::ext::device_script(&ext, &names, args, sudo);
        }
    }
    assert!(NAMES.contains(&name), "未登记的内部子命令：{name}");
    let quoted: Vec<String> = args.iter().map(|a| crate::work::shell_quote(a)).collect();
    let prefix = if sudo { "sudo -n " } else { "" };
    format!(
        "{find}h=$(hf_find hb); if [ -z \"$h\" ] || ! \"$h\" internal --has {name} >/dev/null 2>&1; then echo {mark} >&2; exit {code}; fi\n\
         exec {prefix}\"$h\" internal {name}{sep}{args}\n",
        find = provision::FIND,
        mark = MISSING_MARK,
        code = MISSING_CODE,
        sep = if quoted.is_empty() { "" } else { " " },
        args = quoted.join(" "),
    )
}

/// 部署脚本（deploy_bundle 解包后执行的命令）的前缀：在设备上找到 hb、核对它有这些子命令，
/// 以绝对路径导出 `HB_BIN` 给 install.sh 使用；找不到或太旧时同 [`script`] 以 MISSING_CODE 退出，不做任何事。
/// 以登录用户的环境查找（`sudo` 会重置 HOME 与 PATH，install.sh 里另有按 SUDO_USER 查找的兜底）。
pub fn locate(names: &[&str]) -> String {
    let (mut checks, mut owned) = (String::new(), String::new());
    for name in names {
        // 属于扩展的名字：设备缺的是扩展，装 hb 解决不了，另行说明。
        match crate::ext::internal_owner(name).filter(|_| !NAMES.contains(name)) {
            Some((ext, _)) => owned += &format!("\"$HB_BIN\" internal --has {name} >/dev/null 2>&1 || {{ echo '{UNAVAILABLE_MARK} {ext}' >&2; exit {UNAVAILABLE_CODE}; }}; "),
            None => checks += &format!(" || ! \"$HB_BIN\" internal --has {name} >/dev/null 2>&1"),
        }
    }
    format!(
        "{find}HB_BIN=$(hf_find hb); if [ -z \"$HB_BIN\" ]{checks}; then echo {mark} >&2; exit {code}; fi; {owned}export HB_BIN; ",
        find = provision::FIND,
        mark = MISSING_MARK,
        code = MISSING_CODE,
    )
}

/// 在设备上执行的 argv：`sh -c <script>`（经 ssh 等远程通道时由调用方再拼成一行）。
pub fn argv(name: &str, args: &[String], sudo: bool) -> Vec<String> {
    vec!["sh".into(), "-c".into(), script(name, args, sudo)]
}

/// 嵌在较长脚本中使用：找到 hb 并核对它有这些子命令，结果放在 `$hf_bin`；找不到或太旧时以 MISSING_CODE 退出。
/// `local` 为真（脚本在本机执行）时直接用当前可执行文件，不按 PATH 另找。
pub fn require(names: &[&str], local: bool) -> String {
    for n in names {
        assert!(NAMES.contains(n), "未登记的内部子命令：{n}");
    }
    let find = match crate::paths::hf_exe() {
        Ok(p) if local => format!("hf_bin={}\n", crate::work::shell_quote(&p.to_string_lossy())),
        _ => "hf_bin=$(hf_find hb)\n".to_string(),
    };
    let checks: Vec<String> = names.iter().map(|n| format!(" || ! \"$hf_bin\" internal --has {n} >/dev/null 2>&1")).collect();
    format!(
        "{FIND}{find}if [ -z \"$hf_bin\" ]{checks}; then echo {MISSING_MARK} >&2; exit {MISSING_CODE}; fi\n",
        FIND = provision::FIND,
        checks = checks.concat(),
    )
}

/// 完整脚本：[`require`] 后执行 `hb internal <名字> <参数…>`（`local` 见 require）。
pub fn command(name: &str, args: &[String], local: bool) -> String {
    let quoted: Vec<String> = args.iter().map(|a| format!(" {}", crate::work::shell_quote(a))).collect();
    format!("{}exec \"$hf_bin\" internal {name}{}\n", require(&[name], local), quoted.concat())
}

/// sh 函数 `hf_port_open <地址> <端口> <超时秒>`：能连上时返回 0。优先用 `hb internal port-check`，
/// 设备上没有可用的 hb 时退回 `nc -z`；两者都没有时在标准错误写 MISSING_MARK 并返回 MISSING_CODE。
/// 需要先定义 hf_find（provision::FIND）。
pub fn port_open_fn() -> String {
    format!(
        "hf_port_open() {{\n\
  _h=$(hf_find hb)\n\
  if [ -n \"$_h\" ] && \"$_h\" internal --has port-check >/dev/null 2>&1; then \"$_h\" internal port-check \"$1\" \"$2\" \"$3\"; return; fi\n\
  if command -v nc >/dev/null 2>&1; then nc -z -w \"$3\" \"$1\" \"$2\" >/dev/null 2>&1; return; fi\n\
  echo {MISSING_MARK} >&2; return {MISSING_CODE}\n\
}}\n"
    )
}

/// 执行一次设备端脚本（`run(脚本, 超时)` 返回退出码与合并输出）；结果表示设备上没有可用的 hb 时，
/// 经同一通道从发布仓库安装 hb 再重试一次。安装失败时返回 (1, 原因)。
pub fn retry_with_hf(device: &str, script: &str, timeout: u64, run: impl Fn(&str, u64) -> (i32, String)) -> (i32, String) {
    let (code, out) = run(script, timeout);
    // 缺的是扩展：装 hb 解决不了，直接说明。
    if let Some(why) = crate::ext::device_problem(device, code, &out) {
        return (1, why);
    }
    if !missing(code, &out) {
        return (code, out);
    }
    let installed = ensure_hf(device, |s| match run(s, 600) {
        (0, o) => Ok(o),
        (c, o) => Err(o.lines().rev().find(|l| !l.trim().is_empty()).map(str::to_string).unwrap_or_else(|| format!("退出码 {c}"))),
    });
    match installed {
        Ok(_) => run(script, timeout),
        Err(e) => (1, e),
    }
}

/// 一次远程执行的结果是否表示“设备上没有可用的 hb”。
pub fn missing(code: i32, stderr: &str) -> bool {
    code == MISSING_CODE && stderr.contains(MISSING_MARK)
}

/// 设备上没有可用的 hb 时，经调用方提供的 `run_script`（在设备上以登录用户执行一段 sh，返回标准输出）
/// 从发布仓库安装 hb（与延迟测量、节点安装相同的脚本：下载、校验 SHA256、hb upgrade）。
/// 返回安装后的版本号（取不到时为空）。
pub fn ensure_hf(device: &str, run_script: impl FnOnce(&str) -> Result<String, String>) -> Result<String, String> {
    let script = format!("{}{}", provision::FIND, crate::node_install::install_script());
    let stdout = run_script(&script).map_err(|e| format!("{device} 没有可用的 hb，从发布仓库安装失败：{e}"))?;
    let is_version = |v: &str| v.split('.').count() == 3 && v.split('.').all(|p| !p.is_empty() && p.chars().all(|c| c.is_ascii_digit()));
    Ok(stdout
        .lines()
        .rev()
        .find_map(|l| match l.split_whitespace().collect::<Vec<_>>().as_slice() {
            [v] if is_version(v) => Some(v.to_string()),
            _ => None,
        })
        .unwrap_or_default())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn has_and_unknown() {
        assert_eq!(main(&["--has".into(), "nope".into()]), 1);
        assert_eq!(main(&["nope".into()]), 2);
        assert!(missing(MISSING_CODE, &format!("x\n{MISSING_MARK}\n")));
        assert!(!missing(1, MISSING_MARK));
    }
}
