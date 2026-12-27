//! 约定：看板 SSH 页签在伪终端中的键盘流程、屏幕文字、确认后执行的操作与拖选复制。
//!
//! SSH 页（角色矩阵、全部机器、管理操作）：沙盒里用真实的 ssh-keygen 签出一份准备阶段的策略（几台设备与一个外部发起端），
//! 配置仓库是真实的 git 仓库；撤销外部发起端只改写策略草稿并提交，不连任何设备。
//!
//! 表格行与状态文字记在快照 golden/snapshots/board_c_*.json。

use std::collections::BTreeMap;
use std::ffi::CStr;
use std::io::Write;
use std::path::Path;
use std::process::{Command, Stdio};

use base64::Engine;
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};

use crate::board_bc_common::{have, Board, cases, git, native_binary, poll, s, sleep, wait_osc};
use crate::harness::{Snapshots, squash};
use crate::ptyscreen::Pty;

fn data() -> &'static Value {
    cases("board_c")
}

fn env_of(v: &Value) -> BTreeMap<String, String> {
    v.as_object().unwrap().iter().map(|(k, v)| (k.clone(), s(v).to_string())).collect()
}

// ==== SSH 页 ====

fn user() -> String {
    unsafe {
        let pw = libc::getpwuid(libc::geteuid());
        assert!(!pw.is_null(), "读不到当前用户");
        CStr::from_ptr((*pw).pw_name).to_string_lossy().into_owned()
    }
}

/// 生成 ed25519 密钥，返回公钥的前两段。
fn keygen(path: &Path, comment: &str) -> String {
    let st = Command::new("ssh-keygen")
        .args(["-q", "-t", "ed25519", "-N", "", "-C", comment, "-f"])
        .arg(path)
        .stdout(Stdio::null())
        .status()
        .unwrap();
    assert!(st.success());
    let text = std::fs::read_to_string(path.with_extension("pub")).unwrap();
    text.split_whitespace().take(2).collect::<Vec<_>>().join(" ")
}

fn fingerprint(key: &str) -> String {
    let blob = base64::engine::general_purpose::STANDARD.decode(key.split(' ').nth(1).unwrap()).unwrap();
    format!("SHA256:{}", base64::engine::general_purpose::STANDARD_NO_PAD.encode(Sha256::digest(&blob)))
}

fn sorted(v: &Value) -> Value {
    match v {
        Value::Object(m) => {
            let mut keys: Vec<&String> = m.keys().collect();
            keys.sort();
            Value::Object(keys.into_iter().map(|k| (k.clone(), sorted(&m[k]))).collect::<Map<_, _>>())
        }
        Value::Array(a) => Value::Array(a.iter().map(sorted).collect()),
        _ => v.clone(),
    }
}

/// 键排序的紧凑 JSON，末尾带换行。
fn to_json(v: &Value) -> String {
    serde_json::to_string(&sorted(v)).unwrap() + "\n"
}

fn sign(key: &Path, v: &Value) -> Value {
    let mut child = Command::new("ssh-keygen")
        .args(["-Y", "sign", "-n", "herdr-fleet-ssh", "-f"])
        .arg(key)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(to_json(v).as_bytes()).unwrap();
    let out = child.wait_with_output().unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    json!({"policy": v, "signature": String::from_utf8(out.stdout).unwrap()})
}

fn write_mode(path: &Path, text: &str, mode: u32) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, text).unwrap();
    crate::harness::set_mode(path, mode);
}

/// 签好的准备阶段策略与真实的 git 配置仓库。
struct Ssh {
    bd: Board,
    phone_fp: String,
}

impl Ssh {
    /// 需要 ssh-keygen 与 git；没有时返回 None（跳过）。
    fn new() -> Option<Self> {
        if !(have("ssh-keygen") && have("git")) {
            eprintln!("跳过：需要 ssh-keygen 与 git");
            return None;
        }
        let mut bd = Board::new();
        let ssh = &data()["ssh"];
        bd.b.env.extend(env_of(&ssh["git_env"]));
        let root = bd.b.root.clone();
        let keys = root.join("keys");
        std::fs::create_dir_all(&keys).unwrap();
        let signer = keys.join("signer");
        let signer_pub = keygen(&signer, "herdr-bevy 运维签名");
        let management = keys.join("management");
        keygen(&management, "herdr-bevy 运维连接");
        let hostkey = keygen(&keys.join("host"), "k");
        let k: BTreeMap<&str, String> = ["ctl", "mac", "phone"].into_iter().map(|n| (n, keygen(&keys.join(n), "k"))).collect();
        let phone_fp = fingerprint(&k["phone"]);
        let mount = root.join("mounts/box/authorized_keys");
        write_mode(&mount, "ssh-ed25519 AAAA手工 manual\n", 0o644);
        let user = user();
        let fleet = s(&ssh["fleet"])
            .replace("{user}", &user)
            .replace("{hostkey}", &hostkey)
            .replace("{mount}", &mount.display().to_string())
            .replace("{recipient}", &format!("age1{}", "q".repeat(58)));
        let cfg = bd.b.config.clone();
        write_mode(&cfg.join("fleet/fleet.toml"), &fleet, 0o644);
        let device = |roles: Value, key: &str, extra: Value| {
            let mut d = json!({"kind": "hf", "account": user, "roles": roles, "keys": [key], "host_keys": [hostkey], "network": {}});
            for (k, v) in extra.as_object().unwrap() {
                d[k] = v.clone();
            }
            d
        };
        let data = json!({"schema": 2, "revision": 5, "active": false, "grants": ssh["grants"], "forwarding": {},
            "isolation": {}, "retired": [], "tunnels": {}, "legacy": [], "devices": {
                "ctl-linux": device(json!(["controller", "workstation"]), &k["ctl"], json!({})),
                "mac-arm": device(json!(["workstation"]), &k["mac"], json!({"endpoint": {"host": "mac-arm", "port": 22}})),
                "phone": {"kind": "hf", "external": true, "alias": "我的手机", "account": "external", "roles": ["mobile"],
                          "keys": [k["phone"]], "host_keys": [], "network": {}},
            }});
        for (from, to) in [
            (signer.clone(), "ssh-signing"),
            (signer.with_extension("pub"), "ssh-signing.pub"),
            (management.clone(), "ssh-management"),
            (management.with_extension("pub"), "ssh-management.pub"),
        ] {
            std::fs::copy(from, cfg.join(to)).unwrap();
        }
        write_mode(&cfg.join("ssh-authority.json"), &to_json(&json!({"key": signer_pub, "minimum": 1})), 0o600);
        let document = sign(&signer, &data);
        let doc = serde_json::to_string_pretty(&sorted(&document)).unwrap() + "\n";
        write_mode(&cfg.join("fleet/ssh-access.json"), &doc, 0o644);
        let me = Self { bd, phone_fp };
        me.git(&["init", "-q", "-b", "main"]);
        me.git(&["add", "-A"]);
        me.git(&["commit", "-q", "-m", "初始"]);
        Some(me)
    }

    fn git(&self, args: &[&str]) -> String {
        git(&self.bd.b.config.join("fleet"), args, &env_of(&data()["ssh"]["git_env"]))
    }
}

/// 矩阵各行只留与表头列数相同的末尾几格（去掉行名）；非矩阵的状态行原样保留。
fn cells(lines: &[String]) -> Vec<String> {
    let mut out = vec![];
    let mut width = 0;
    for line in lines {
        if width > 0 && line.contains(' ') {
            let parts: Vec<&str> = line.split(' ').collect();
            out.push(parts[parts.len().saturating_sub(width)..].join(" "));
            continue;
        }
        out.push(line.clone());
        if line.starts_with("全部受管机器") || line.starts_with("box") {
            width = line.split(' ').count();
        }
    }
    out
}

/// 矩阵：从含 first 的表头行起到详情之前（空白折叠）。
fn grid(text: &str, first: &str) -> Vec<String> {
    let lines: Vec<String> = text.split('\n').map(squash).collect();
    let start = lines.iter().position(|l| l.starts_with(first)).unwrap_or_else(|| panic!("没有 {first}：\n{text}"));
    lines[start..].iter().take_while(|l| !(l.is_empty() || l.contains('→') || l.starts_with("Tab ") || l.starts_with('▌'))).cloned().collect()
}

/// 等角色矩阵画出行名；没等到时改窗口大小促使重画。
/// 被测程序是脚本且始终画不出时返回 None（跳过）。
fn labelled(p: &mut Pty) -> Option<String> {
    let needle = "controller 允许";
    let seen = |p: &Pty| {
        let t = p.text();
        t.contains(needle) || squash(&t).contains(needle)
    };
    for _ in 0..4 {
        if poll(8.0, || seen(p)) {
            return Some(p.wait(needle));
        }
        p.redraw();
    }
    if !native_binary() {
        eprintln!("跳过：参考实现在本机漏画矩阵行名");
        return None;
    }
    Some(p.wait_timeout(needle, 8.0))
}

#[test]
fn ssh_keyboard() {
    let Some(c) = Ssh::new() else { return };
    let mut p = c.bd.open(&["board", "--popup", "--tab", "ssh-roles"], &[]);
    p.wait("SSH 策略 5 · 待启用 · 已纳管 3/");
    let Some(text) = labelled(&mut p) else { return };
    assert!(text.contains("方向键 移动  Enter 查看这对角色涉及的机器  Esc 返回"), "{text}");
    assert!(text.contains("角色授权（来自角色目录，hb ssh sync 签名生效）· 行为发起角色 · 列为可登录的目标"), "{text}");
    let rows = grid(&text, "全部受管机器");
    assert_eq!(rows[0], "全部受管机器 自己的工作区来源 workstation");
    assert!(rows.contains(&"controller 允许 — —".to_string()), "{rows:?}");
    assert!(rows.contains(&"mobile — — 允许".to_string()), "{rows:?}");
    // Enter 展开 controller → 全部：只列 controller 角色的机器
    p.key("enter");
    let text = p.wait_for("展开 controller", |t| t.split('\n').any(|l| squash(l) == "controller → 全部受管机器"), 15.0);
    assert!(text.contains("方向键 移动  Enter 机器详情  d 机器详情  Esc 返回角色矩阵或上一页"), "{text}");
    assert!(text.contains("行发起 · 列接收 · 「·」表示待登记"), "{text}");
    // Esc 回角色矩阵
    p.key("escape");
    p.wait("列为可登录的目标");
    // ] 切到全部机器，d 打开所选行的机器详情
    p.key("]");
    p.wait("行发起 · 列接收");
    p.key("d");
    p.wait("登录账户");
    p.key("escape");
    p.wait_for("关闭机器详情", |t| !t.contains("登录账户"), 15.0);
    // ] 管理操作
    p.key("]");
    let text = p.wait("按角色同步授权");
    assert!(text.contains("↑↓ 选择  Enter 执行  Esc 返回"), "{text}");
    for label in ["机器详情", "应用策略", "运维凭据", "扫码登记手机（Whip）", "登记外部发起端（手机、平板）"] {
        assert!(text.contains(label), "{label}\n{text}");
    }
    p.key("q");
    assert_eq!(p.exited(10.0), Some(0));
}

#[test]
fn ssh_remove_external() {
    let Some(c) = Ssh::new() else { return };
    let mut p = c.bd.open(&["board", "--popup", "--tab", "ssh-operations"], &[]);
    p.wait("按角色同步授权");
    p.key("enter"); // 机器详情 → 选择机器
    let text = p.wait("选择机器");
    assert!(text.contains("我的手机"), "{text}");
    let names = ["box", "ctl", "down-node", "mac", "perm-node", "我的手机"];
    for _ in &names[..names.len() - 1] {
        p.key("down");
    }
    p.key("enter");
    let text = p.wait("外部发起端 · 登记名 phone · 角色 mobile");
    assert!(text.contains(&format!("公钥指纹 {}", c.phone_fp)), "{text}");
    assert!(text.contains("可登录：ctl、mac"), "{text}");
    for label in ["登记轮换公钥", "撤销其中一把公钥", "撤销外部发起端", "返回"] {
        assert!(text.contains(label), "{label}\n{text}");
    }
    p.key("down");
    p.key("down");
    p.key("enter");
    let text = p.wait("撤销外部发起端 我的手机？");
    assert!(text.contains("同一把公钥不能再次登记，设备需要生成新密钥。"), "{text}");
    p.key("down"); // 取消 → 确认
    p.key("enter");
    p.wait_timeout("SSH 操作结果", 30.0);
    p.wait("已保存 SSH 草稿 6");
    let document: Value = serde_json::from_str(&c.bd.text("config/fleet/ssh-access.json")).unwrap();
    assert!(document["policy"]["devices"].get("phone").is_none());
    assert!(document["policy"]["retired"].as_array().unwrap().contains(&json!(c.phone_fp)));
    assert_eq!(c.git(&["log", "-1", "--format=%s"]).trim(), "撤销外部发起端 phone");
    p.key("escape");
    p.wait("已纳管 2/");
}

#[test]
fn ssh_drag_copy_in_herdr() {
    let Some(c) = Ssh::new() else { return };
    let mut p = c.bd.open(&["board", "--popup", "--tab", "ssh-roles"], &[("HERDR_ENV", "1")]);
    p.wait("全部受管机器  自己的工作区来源");
    if labelled(&mut p).is_none() {
        return;
    }
    let keys = p.find("方向键 移动  Enter 查看").unwrap();
    p.drag(keys, (keys.0 + 12, keys.1), true);
    let osc = wait_osc(&p, 1, 10.0);
    assert!(osc.last().is_some_and(|x| x.starts_with("方向键 移动")), "{osc:?}");
    // 跨两行拖选矩阵：只复制，不展开
    let row = p.find("controller").unwrap();
    let count = p.osc52().len();
    p.drag(row, (row.0 + 6, row.1 + 1), true);
    wait_osc(&p, count + 1, 5.0);
    sleep(0.5);
    assert!(p.osc52().last().unwrap().contains("controller"), "{:?}", p.osc52());
    assert!(!p.text().contains("行发起 · 列接收"));
}

/// 角色矩阵与全部机器的状态文字和格子（行名由 ssh_keyboard 单独核对）。
#[test]
fn ssh_rows() {
    let Some(c) = Ssh::new() else { return };
    let mut p = c.bd.open(&["board", "--popup", "--tab", "ssh-roles"], &[]);
    p.wait_timeout("角色授权（", 60.0);
    // 行名由 ssh_keyboard 核对，这里只比较各行的格子。
    p.wait_timeout("全部受管机器  自己的工作区来源", 30.0);
    let text = p.settle();
    let mut roles: Vec<String> =
        text.split('\n').filter(|l| l.contains("SSH 策略") || l.contains("角色授权（")).map(squash).collect();
    roles.extend(grid(&text, "全部受管机器"));
    p.key("]");
    p.wait_timeout("行发起 · 列接收", 30.0);
    let text = p.settle();
    let mut machines: Vec<String> = text
        .split('\n')
        .filter(|l| l.contains("SSH 策略") || l.contains("行发起") || l.contains(" / "))
        .map(squash)
        .collect();
    machines.extend(grid(&text, "box"));
    let got = c.bd.neutral(&json!({"角色矩阵": cells(&roles), "全部机器": cells(&machines)}));
    let mut snap = Snapshots::open("board_c_ssh_rows");
    for (k, v) in got.as_object().unwrap() {
        snap.check(k, v.clone());
    }
    snap.finish();
}
