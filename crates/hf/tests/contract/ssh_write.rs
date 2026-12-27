//! 约定：hb ssh 运维端的写操作。
//!
//! 沙盒里放入固定的测试密钥（fixture/ssh-keys：运维签名密钥、独立管理密钥、各设备公钥和主机公钥），用真实的 ssh-keygen
//! 签出准备阶段与启用阶段的策略；配置仓库是真实的 git 仓库（固定提交时间），可选一个本地裸仓库作为远端。
//! 外部工具换成记账的 sh 桩：
//! - ssh：按 HostKeyAlias=hf-ops-<节点> 认出独立管理连接，记下参数和临时 known_hosts，再以 remote/<节点> 为 HOME
//!   在本机执行远端命令（远端的 hb 指向被测程序）；down-node 连接被拒、perm-node 公钥被拒。
//! - hc：exec --on 以 remote/<机器> 为 HOME 执行；machine ls 读 machines.json。
//! - docker：inspect 读 docker/<容器>.json，exec 接收端只按标准输入里的版本回执，stop/start 改运行状态。
//! - ssh-keyscan：回显 hostkeys/<主机> 里的主机公钥。机外适配器记下请求并回执。age、age-keygen 用真实程序（密文随机，比较前抹平）。
//! 每个场景从同一份初始状态出发，比较 stdout、stderr、退出码，沙盒内写出的文件（策略、授权文件、回执日志、
//! ssh 配置、远端节点的文件、桩的调用记录）以及配置仓库的提交记录和远端引用；期望值在 golden/snapshots/ssh_write.json。
//! 沙盒路径与 age 收件人随运行变化，提交哈希、策略摘要与签名随之变化，比较前抹平。
//!
//! 本模块的世界（[`World`]）也供 role_rest 的策略场景使用。

use std::collections::BTreeMap;
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::OnceLock;
use std::time::Duration;

use base64::Engine;
use regex::Regex;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::harness::{Sandbox, argparse_neutral, hf_bin, run_command, testing_rust};
use crate::ptyscreen::Pty;
use crate::ssh::{
    Records, args, copy_tree, diff, exec, install_keys, pub_key, py_json, py_json_indent, remove_tree, run_scenarios, sign, to_json, user,
    user_clashes, user_neutral, walk, which, write_mode,
};

pub const GIT_ENV: &[(&str, &str)] = &[
    ("GIT_AUTHOR_DATE", "2026-01-02T03:04:05Z"),
    ("GIT_COMMITTER_DATE", "2026-01-02T03:04:05Z"),
    ("GIT_CONFIG_GLOBAL", "/dev/null"),
    ("GIT_CONFIG_NOSYSTEM", "1"),
];

const FLEET: &str = r#"[nodes.ctl-linux]
user = "{user}"
platform = "linux"
roles = ["controller", "workstation", "docker-host"]
host_keys = ["{hostkey}"]

[[nodes.ctl-linux.routes]]
name = "lan"
type = "ssh"
host = "192.0.2.10"

[nodes.mac-arm]
user = "{user}"
platform = "macos"
roles = ["workstation"]
host_keys = ["{hostkey}"]

[[nodes.mac-arm.routes]]
name = "ssh"
type = "ssh"
host = "mac-arm"

[[nodes.mac-arm.routes]]
name = "ts"
type = "tailscale"
host = "100.64.0.5"

[nodes.box-mnt]
user = "{user}"
platform = "linux"
parent = "ctl-linux"
container = "box"
host_authorized_keys = "{mount}"

[nodes.down-node]
user = "{user}"
platform = "linux"
host_keys = ["{hostkey}"]

[[nodes.down-node.routes]]
name = "ssh"
type = "ssh"
host = "down.example"

[nodes.perm-node]
user = "{user}"
platform = "linux"
host_keys = ["{hostkey}"]

[[nodes.perm-node.routes]]
name = "ssh"
type = "ssh"
host = "perm.example"

[nodes.spare]
user = "{user}"
platform = "linux"
roles = ["mobile"]

[[nodes.spare.routes]]
name = "ssh"
type = "ssh"
host = "spare.example"

[ssh_hosts.vps-a]
user = "{user}"
platform = "linux"
host_keys = ["{hostkey}"]

[[ssh_hosts.vps-a.routes]]
name = "direct"
type = "ssh"
host = "198.51.100.7"

[secrets]
recipients = ["{recipient}"]

[node_aliases]
ctl-linux = "ctl"
mac-arm = "mac"
box-mnt = "box"
vps-a = "vps"
"#;

/// 记账的 ssh：独立管理连接（HostKeyAlias=hf-ops-<节点>）取 `--` 之后的目标与命令；普通连接取最后一个（命令含空格或为 true 时取倒数第二个）
/// 非选项参数为目标。记下参数与临时 known_hosts，再以 remote/<节点> 为 HOME 在本机执行命令。
const SSH: &str = r#"#!/bin/sh
root=$(dirname "$(dirname "$0")")
mkdir -p "$root/calls"
alias=; known=; seen_alias=0; seen_known=0; proxy=0; p1=; p2=
for a; do
  case "$a" in
  HostKeyAlias=*) [ $seen_alias = 0 ] && { alias=${a#HostKeyAlias=}; seen_alias=1; };;
  UserKnownHostsFile=*) [ $seen_known = 0 ] && { known=${a#UserKnownHostsFile=}; seen_known=1; };;
  esac
  [ "$a" = -W ] && proxy=1
  case "$a" in -*|*=*) ;; *) p2=$p1; p1=$a;; esac
done
for last; do :; done
case "$*" in *ProxyCommand*) case "$last" in *.hf) proxy=1;; esac;; esac
if [ $proxy = 1 ]; then printf 'ssh %s\n' "$*" >> "$root/calls/proxy.log"; exit 0; fi
case "$alias" in
hf-ops-*)
  node=${alias#hf-ops-}; seen=0; n=0; target=; command=
  for a; do
    if [ $seen = 1 ]; then n=$((n + 1)); [ $n = 1 ] && target=$a; [ $n = 2 ] && command=$a
    elif [ "$a" = -- ]; then seen=1; fi
  done;;
*)
  case "$last" in true|*' '*) target=$p2;; *) target=$p1;; esac
  node=${target##*@}; node=${node%.hf}; command=$last;;
esac
shown=$(printf '%sX' "$*" | sed 's#hf-ssh-management-[^/ ][^/ ]*#hf-ssh-management-X#g'); shown=${shown%X}
printf 'ssh %s\n' "$shown" >> "$root/calls/$node.log"
[ -n "$known" ] && [ -f "$known" ] && awk '{print "  known " $0}' "$known" >> "$root/calls/$node.log"
case "$node" in *down*) echo 'ssh: connect to host down.example port 22: Connection refused' >&2; exit 255;; esac
case "$node" in *perm*) printf '%s: Permission denied (publickey).\n' "$target" >&2; exit 255;; esac
[ "$command" = true ] && [ -z "$alias" ] && exit 0
home="$root/remote/$node"
mkdir -p "$home"
cd "$home" || exit 1
HOME=$home HB_CONFIG_DIR=$home/config HB_STATE_DIR=$home/state HB_NODE=$node exec sh -c "$command"
"#;

/// 记账的 hc：machine ls 读 machines.json；exec --on 记下命令首行前 60 个字符，以 remote/<机器> 为 HOME 执行。
const HC: &str = r#"#!/bin/sh
root=$(dirname "$(dirname "$0")")
mkdir -p "$root/calls"
if [ "$1 $2" = "machine ls" ]; then cat "$root/machines.json"; echo; exit 0; fi
if [ "$1 $2" = "exec --on" ]; then
  m=$3; shift 5
  [ "$1" = -i ] && shift
  for last; do :; done
  test_user=$(id -un)
  first=$(printf '%s\n' "$last" | sed "s/$test_user/<USER>/g" | sed -n '1{s/^\(.\{60\}\).*/\1/;p;q;}')
  printf 'hc exec %s %s\n' "$m" "$first" >> "$root/calls/hc-$m.log"
  home="$root/remote/$m"
  mkdir -p "$home"
  cd "$home" || exit 1
  HOME=$home HB_CONFIG_DIR=$home/config HB_STATE_DIR=$home/state HB_NODE=$m exec "$@"
fi
echo "contract stub: hc $*" >&2
exit 127
"#;

/// 记账的 docker：参数超过 80 个字符时只记前 40 个。docker/<容器>.json 是默认分隔符排版的 {"id", "running", "mounts"}。
const DOCKER: &str = r#"#!/bin/sh
root=$(dirname "$(dirname "$0")")
mkdir -p "$root/calls"
line=docker
for a; do
  if [ "$(printf '%s' "$a" | wc -m)" -ge 80 ]; then a=$(printf '%s' "$a" | awk 'BEGIN { RS = "\001" } { printf "%s", substr($0, 1, 40) }'; printf X); a=${a%X}; fi
  line="$line $a"
done
printf '%s\n' "$line" >> "$root/calls/docker.log"
a3=; a2=; a1=; nc=0
for a; do
  a3=$a2; a2=$a1; a1=$a
  [ "$a" = nc ] && nc=1
  case "$a" in *"exec nc "*) nc=1;; esac
done
case "$1" in
inspect)
  f="$root/docker/$a1.json"
  case "$a2" in *'"running"'*) cat "$f"; echo;; *) sed 's/.*"mounts": //; s/}$//' "$f"; echo;; esac
  exit 0;;
exec)
  [ $nc = 1 ] && exit 0
  if [ "$a2" = cat ]; then
    src=$(sed 's/.*"Source": "\([^"]*\)".*/\1/' "$root/docker/$a3.json")
    [ -f "$src" ] && cat "$src"
    exit 0
  fi
  rev=$(grep -o '"revision": *[0-9]*' | head -n 1 | sed 's/.*: *//')
  sessions='[]'
  [ -f "$root/docker/sessions" ] && sessions=$(cat "$root/docker/sessions")
  printf '{"revision": %s, "issues": [], "sessions": %s}\n' "$rev" "$sessions"
  exit 0;;
stop|start)
  [ "$1" = start ] && v=true || v=false
  for f in "$root"/docker/*; do
    if grep -q "\"id\": \"$2\"" "$f"; then sed "s/\"running\": [a-z]*/\"running\": $v/" "$f" > "$f.t" && mv "$f.t" "$f"; fi
  done
  exit 0;;
esac
exit 1
"#;

const KEYSCAN: &str = r#"#!/bin/sh
root=$(dirname "$(dirname "$0")")
for host; do :; done
[ -f "$root/hostkeys/$host" ] && printf '%s %s\n' "$host" "$(cat "$root/hostkeys/$host")"
exit 0
"#;

/// 机外适配器：请求（紧凑 JSON）按默认分隔符记入 calls/adapter.log，isolate/restore 改写 adapter-state.json 并回执。
const ADAPTER: &str = r#"#!/bin/sh
root=$(dirname "$0")
req=$(cat)
printf '%s\n' "$req" | awk '{
  out = ""; ins = 0; esc = 0; n = length($0)
  for (i = 1; i <= n; i++) {
    c = substr($0, i, 1); out = out c
    if (ins) { if (esc) esc = 0; else if (c == "\\") esc = 1; else if (c == "\"") ins = 0 }
    else if (c == "\"") ins = 1
    else if (c == "," || c == ":") out = out " "
  }
  print out
}' >> "$root/calls/adapter.log"
state="$root/adapter-state.json"
isolated=false
[ -f "$state" ] && grep -q '"isolated": true' "$state" && isolated=true
case "$req" in *'"action":"isolate"'*) isolated=true;; *'"action":"restore"'*) isolated=false;; esac
printf '{"isolated": %s}' "$isolated" > "$state"
resource=$(printf '%s' "$req" | sed -n 's/.*"resource":"\([^"]*\)".*/\1/p')
printf '{"resource": "%s", "isolated": %s, "sessions_closed": true, "restore_id": "cfg-1"}\n' "$resource" "$isolated"
"#;

pub fn grants() -> Value {
    json!({"controller": ["*"], "mobile": ["workstation"], "temp-controller": ["*"], "workspace-hc": ["@workspace-source"],
           "workspace-mount": ["@workspace-source"], "workstation": ["*"]})
}

/// age 与 age-keygen：PATH 里找，找不到再看 ~/.local/bin。
fn age_tools() -> Option<(PathBuf, PathBuf)> {
    let find = |name: &str| -> Option<PathBuf> {
        let on_path = std::env::var("PATH").unwrap_or_default().split(':').map(|d| Path::new(d).join(name)).find(|p| p.is_file());
        on_path.or_else(|| {
            let p = PathBuf::from(std::env::var("HOME").unwrap_or_default()).join(".local/bin").join(name);
            p.exists().then_some(p)
        })
    };
    Some((find("age")?, find("age-keygen")?))
}

/// 跳过条件：需要 ssh-keygen、git 与 age。
pub fn skip() -> bool {
    if !which("ssh-keygen") || !which("git") {
        eprintln!("跳过：需要 ssh-keygen 与 git");
        return true;
    }
    if age_tools().is_none() {
        eprintln!("跳过：需要 age");
        return true;
    }
    user_clashes()
}

pub fn fingerprint(key: &str) -> String {
    let blob = base64::engine::general_purpose::STANDARD.decode(key.split_whitespace().nth(1).unwrap()).unwrap();
    format!("SHA256:{}", base64::engine::general_purpose::STANDARD_NO_PAD.encode(Sha256::digest(&blob)))
}

/// 抹平随运行变化的内容：age 密文、时间戳、备份后缀、临时目录名、age 私钥与收件人、进程号。
fn scrub(text: &str) -> String {
    static RES: OnceLock<Vec<(Regex, &'static str)>> = OnceLock::new();
    let res = RES.get_or_init(|| {
        [
            (r"(?s)-----BEGIN AGE ENCRYPTED FILE-----.*?-----END AGE ENCRYPTED FILE-----", "<AGE>"),
            (r#""at": \d{9,}"#, "\"at\": <TS>"),
            (r"\.bak-hf-ops-\d{14}", ".bak-hf-ops-<TS>"),
            (r#"hf-ssh-management-[^/ '"]+"#, "hf-ssh-management-X"),
            (r"AGE-SECRET-KEY-(?:PQ-)?1[0-9A-Z]+", "<AGE-SECRET>"),
            (r"# (created|public key): .*", "# $1: <X>"),
            (r"ssh-sessions/\d+\.json", "ssh-sessions/<PID>.json"),
            (r#""pid":\d+,"stamp":"[^"]*""#, "\"pid\":<PID>,\"stamp\":<STAMP>"),
            (r"age1[0-9a-z]{58,}", "<AGE-RECIPIENT>"),
            // 提交内容含沙盒路径与随机的 age 收件人，提交哈希每次不同。
            (r"\b[0-9a-f]{40}\b", "<SHA>"),
        ]
        .into_iter()
        .map(|(p, r)| (Regex::new(p).unwrap(), r))
        .collect()
    });
    let mut text = text.to_string();
    for (re, rep) in res {
        text = re.replace_all(&text, *rep).into_owned();
    }
    text
}

fn real_host_key() -> Option<String> {
    let text = fs::read_to_string("/etc/ssh/ssh_host_ed25519_key.pub").ok()?;
    Some(text.split_whitespace().take(2).collect::<Vec<_>>().join(" "))
}

pub struct World {
    pub b: Sandbox,
    pub fleet: String,
    pub signer: PathBuf,
    pub signer_pub: String,
    pub management: PathBuf,
    pub hostkey: String,
    pub k: BTreeMap<&'static str, String>,
    pub age_identity: String,
    pub mount: PathBuf,
    snaps: Vec<PathBuf>,
    inputs: PathBuf,
    pub records: Records,
    /// 额外不比较的文件（相对 root 的路径）与文件内容的额外归一化，供 role_rest 的策略场景使用。
    pub skip_file: fn(&str) -> bool,
    pub file_scrub: fn(&str) -> String,
}

impl Drop for World {
    fn drop(&mut self) {
        for p in self.snaps.iter().chain([&self.inputs]) {
            remove_tree(p);
        }
        remove_tree(&self.b.root);
    }
}

impl World {
    pub fn new(scenario: &str) -> Self {
        let mut b = Sandbox::new();
        let root = b.root.clone();
        for (k, v) in GIT_ENV {
            b.env.insert(k.to_string(), v.to_string());
        }
        fs::create_dir_all(root.join("tmp")).unwrap();
        b.env.insert("TMPDIR".into(), root.join("tmp").display().to_string());
        for (name, text) in [("ssh", SSH), ("hc", HC), ("docker", DOCKER), ("ssh-keyscan", KEYSCAN)] {
            write_mode(&b.bin.join(name), text, 0o755);
        }
        let (age, keygen) = age_tools().unwrap();
        for tool in [&age, &keygen] {
            symlink(fs::canonicalize(tool).unwrap(), b.bin.join(tool.file_name().unwrap())).unwrap();
        }
        write_mode(&root.join("adapter"), ADAPTER, 0o755);
        fs::create_dir_all(root.join("calls")).unwrap();
        let keys = root.join("keys");
        install_keys(&keys);
        let signer = keys.join("signer");
        let signer_pub = pub_key(&signer);
        let management = keys.join("management");
        let hostkey = pub_key(&keys.join("host"));
        let k: BTreeMap<&str, String> = ["ctl", "mac", "phone", "new", "rot"].into_iter().map(|n| (n, pub_key(&keys.join(n)))).collect();
        let out = run_command(&mut Command::new(&keygen), None, Duration::from_secs(30));
        assert_eq!(out.code, 0, "age-keygen 失败：{}", out.stderr);
        let age_identity = out.stdout;
        let recipient = Regex::new(r"age1[0-9a-z]+").unwrap().find(&age_identity).unwrap().as_str().to_string();
        let mount = root.join("mounts/box/authorized_keys");
        write_mode(&mount, "ssh-ed25519 AAAA手工 manual\n", 0o644);
        let fleet = FLEET
            .replace("{user}", &user())
            .replace("{hostkey}", &hostkey)
            .replace("{mount}", &mount.display().to_string())
            .replace("{recipient}", &recipient);
        write_mode(&b.config.join("fleet/fleet.toml"), &fleet, 0o644);
        write_mode(&root.join("hostkeys/192.0.2.10"), &hostkey, 0o644);
        write_mode(&root.join("hostkeys/spare.example"), &hostkey, 0o644);
        let mut machines: Vec<Value> = ["mac-arm", "spare", "perm-node"].iter().map(|n| json!({"name": n, "state": "connected"})).collect();
        machines.push(json!({"name": "down-node", "state": "disconnected"}));
        write_mode(&root.join("machines.json"), &py_json(&json!({"machines": machines}), false, true, false), 0o644);
        let docker = json!({"id": "c0ffee", "running": true, "mounts": [
            {"Type": "bind", "Source": mount.display().to_string(), "Destination": "/run/keys/authorized_keys", "RW": false}]});
        write_mode(&root.join("docker/box.json"), &py_json(&docker, false, true, false), 0o644);
        let adapters = json!({"fw": root.join("adapter").display().to_string()});
        write_mode(&b.config.join("ssh-adapters.json"), &py_json(&adapters, false, true, false), 0o644);
        // 远端节点：hb 指向被测程序，已固定运维签名公钥。
        let real = fs::canonicalize(hf_bin()).unwrap();
        for node in ["mac-arm", "spare", "vps-a", "perm-node"] {
            let home = root.join("remote").join(node);
            write_mode(&home.join("config/fleet/fleet.toml"), &fleet, 0o644);
            fs::create_dir_all(home.join(".local/bin")).unwrap();
            symlink(&real, home.join(".local/bin/hb")).unwrap();
            if node != "spare" {
                write_mode(&home.join("config/ssh-authority.json"), &to_json(&json!({"key": signer_pub, "minimum": 1})), 0o644);
            }
        }
        let inputs = PathBuf::from(format!("{}-inputs", root.display()));
        let w = Self {
            b,
            fleet,
            signer,
            signer_pub,
            management,
            hostkey,
            k,
            age_identity,
            mount,
            snaps: vec![],
            inputs,
            records: Records::new(scenario),
            skip_file: |_| false,
            file_scrub: |t| t.to_string(),
        };
        w.git(&["init", "-q", "-b", "main"]);
        w.git(&["add", "-A"]);
        w.git(&["commit", "-q", "-m", "初始"]);
        w
    }

    pub fn git(&self, argv: &[&str]) -> String {
        self.git_in(&self.b.config.join("fleet"), argv)
    }

    pub fn git_in(&self, dir: &Path, argv: &[&str]) -> String {
        let mut c = Command::new("git");
        c.arg("-C").arg(dir).args(argv);
        for (k, v) in GIT_ENV {
            c.env(k, v);
        }
        for (k, v) in [("GIT_AUTHOR_NAME", "t"), ("GIT_AUTHOR_EMAIL", "t@x"), ("GIT_COMMITTER_NAME", "t"), ("GIT_COMMITTER_EMAIL", "t@x")] {
            c.env(k, v);
        }
        let out = run_command(&mut c, None, Duration::from_secs(60));
        assert_eq!(out.code, 0, "git {argv:?} 失败：{}", out.stderr);
        out.stdout
    }

    // ---- 场景素材 ----

    pub fn device(&self, account: &str, roles: &[&str], keys: &[&str], extra: Value) -> Value {
        let mut d = json!({"kind": "hf", "account": account, "roles": roles, "keys": keys, "host_keys": [self.hostkey], "network": {}});
        for (k, v) in extra.as_object().unwrap() {
            d[k] = v.clone();
        }
        d
    }

    pub fn policy(&self, active: bool, revision: i64) -> Value {
        let k = &self.k;
        let u = user();
        let ep = |host: &str| json!({"host": host, "port": 22});
        let devices = json!({
            "ctl-linux": self.device(&u, &["controller", "workstation"], &[&k["ctl"]], json!({})),
            "mac-arm": self.device(&u, &["workstation"], &[&k["mac"]], json!({"endpoint": ep("mac-arm")})),
            "box-mnt": {"kind": "mount", "account": u, "roles": [], "keys": [], "host_keys": [], "network": {},
                        "mount": {"parent": "ctl-linux", "container": "box", "path": self.mount.display().to_string(),
                                  "inside": "/run/keys/authorized_keys"}},
            "vps-a": {"kind": "ssh", "account": u, "roles": [], "keys": [], "host_keys": [self.hostkey],
                      "endpoint": ep("198.51.100.7"), "network": {}},
            "down-node": self.device(&u, &[], &[], json!({"endpoint": ep("down.example")})),
            "perm-node": self.device(&u, &[], &[], json!({"endpoint": ep("perm.example")})),
            "phone": {"kind": "hf", "external": true, "alias": "我的手机", "account": "external", "roles": ["mobile"],
                      "keys": [k["phone"]], "host_keys": [], "network": {}},
        });
        json!({"schema": 2, "revision": revision, "active": active, "devices": devices, "grants": grants(),
               "forwarding": {}, "isolation": {}, "retired": [], "tunnels": {}, "legacy": []})
    }

    /// 本机成为运维端：签名私钥、独立管理密钥、固定的签名公钥；data 不为 null 时签名写入策略（启用时本机与远端也已接受）。
    pub fn operator(&self, data: &Value, commit: bool, management: bool) {
        let cfg = &self.b.config;
        fs::copy(&self.signer, cfg.join("ssh-signing")).unwrap();
        fs::copy(format!("{}.pub", self.signer.display()), cfg.join("ssh-signing.pub")).unwrap();
        if management {
            fs::copy(&self.management, cfg.join("ssh-management")).unwrap();
            fs::copy(format!("{}.pub", self.management.display()), cfg.join("ssh-management.pub")).unwrap();
        }
        write_mode(&cfg.join("ssh-authority.json"), &to_json(&json!({"key": self.signer_pub, "minimum": 1})), 0o600);
        if data.is_null() {
            return;
        }
        let document = sign(&self.signer, data);
        write_mode(&cfg.join("fleet/ssh-access.json"), &(py_json_indent(&document) + "\n"), 0o644);
        if commit {
            self.git(&["add", "-A"]);
            self.git(&["commit", "-q", "-m", "策略"]);
        }
        if data["active"] == json!(true) {
            write_mode(&self.b.state.join("ssh-access.json"), &to_json(&document), 0o600);
            for node in ["mac-arm", "vps-a", "perm-node"] {
                write_mode(&self.b.root.join("remote").join(node).join("state/ssh-access.json"), &to_json(&document), 0o600);
            }
        }
    }

    pub fn age_key(&self) {
        write_mode(&self.b.config.join("age.key"), &self.age_identity, 0o600);
    }

    pub fn device_key(&self) {
        let folder = self.b.home.join(".ssh/hf-keys");
        fs::create_dir_all(&folder).unwrap();
        let name = fingerprint(&self.k["ctl"]).trim_start_matches("SHA256:").replace('/', "_").replace('+', "-");
        fs::copy(self.b.root.join("keys/ctl"), folder.join(name)).unwrap();
        write_mode(&folder.join("latest.pub"), &format!("{}\n", self.k["ctl"]), 0o644);
    }

    /// 命令行读取的输入文件放在沙盒外，不随快照还原。
    pub fn file(&self, name: &str, text: &str) -> String {
        let path = self.inputs.join(name);
        write_mode(&path, text, 0o644);
        path.display().to_string()
    }

    // ---- 比较 ----

    pub fn snapshot(&mut self) -> PathBuf {
        let saved = PathBuf::from(format!("{}-snap{}", self.b.root.display(), self.snaps.len()));
        copy_tree(&self.b.root, &saved);
        self.snaps.push(saved.clone());
        saved
    }

    pub fn restore(&self, saved: &Path) {
        remove_tree(&self.b.root);
        copy_tree(saved, &self.b.root);
    }

    pub fn norm(&self, text: &str) -> String {
        let text = scrub(&self.real_key_neutral(&self.b.normalize(text)));
        // 桩节点的 hb 是指向被测程序的符号链接：Linux 报告链接的目标，macOS 报告链接本身。
        static LINK: OnceLock<Regex> = OnceLock::new();
        let link = LINK.get_or_init(|| Regex::new(r"(ProxyCommand )<SANDBOX>/remote/[^/ ]+/\.local/bin/hb ").unwrap());
        user_neutral(&link.replace_all(&text, "$1<HB_BIN> "))
    }

    /// 本机真实的 sshd 主机公钥（接入未纳管节点时读取）随机器变化。
    fn real_key_neutral(&self, text: &str) -> String {
        match real_host_key() {
            Some(key) => {
                let body = key.split_whitespace().nth(1).unwrap().to_string();
                text.replace(&body, "<REAL-HOSTKEY>").replace(&fingerprint(&key), "SHA256:<REAL-HOSTKEY>")
            }
            None => text.to_string(),
        }
    }

    /// root（沙盒或它的快照）下写出的文件；calls/ 下的记录按行排序。另附配置仓库的提交记录与裸仓库的引用。
    pub fn files(&self, root: &Path) -> BTreeMap<String, String> {
        let skip = |rel: &Path| {
            let parts: Vec<String> = rel.components().map(|c| c.as_os_str().to_string_lossy().into_owned()).collect();
            let name = parts.last().unwrap().as_str();
            ["bin", "keys", "tmp", "bare.git"].contains(&parts[0].as_str())
                || parts.iter().any(|p| p == ".git")
                || name.ends_with(".lock")
                || name == ".authorized_keys.hf-lock"
                || name == "forward.jsonl"
                || fs::symlink_metadata(root.join(rel)).is_ok_and(|m| m.file_type().is_symlink())
                || (self.skip_file)(&rel.display().to_string())
        };
        let mut out = BTreeMap::new();
        for (rel, data) in walk(root, &["."], &skip) {
            let mut text = String::from_utf8(data).unwrap_or_else(|_| "<binary>".into());
            if rel.starts_with("calls/") {
                let mut lines: Vec<&str> = text.lines().collect();
                // 历史快照以 alice 排序，再隐藏用户名；其他账号也采用同一顺序。
                lines.sort_by_key(|line| line.replace("<USER>", "alice"));
                text = lines.join("\n");
            }
            out.insert(scrub(&rel), (self.file_scrub)(&self.norm(&text)));
        }
        if root.join("config/fleet/.git").exists() {
            // 测试提交使用固定时间。严格 ISO 格式将日期和时刻连在一起，避免被当成相对日期。
            let log = self.git_in(&root.join("config/fleet"), &["log", "--format=%an <%ae> %ad %s", "--date=iso-strict", "--name-status"]);
            out.insert("<git log>".into(), self.norm(&log));
        }
        if root.join("bare.git").exists() {
            out.insert("<bare refs>".into(), self.norm(&self.git_in(&root.join("bare.git"), &["show-ref"])));
        }
        out
    }

    /// 从 saved 出发依次运行 steps，记录每步的 [退出码, stdout, stderr] 与相对起点变化的文件。
    /// traceback：最后一步以内部错误结束，只记退出码与标准输出。
    pub fn compare_full(
        &mut self,
        title: &str,
        steps: &[Vec<String>],
        saved: &Path,
        stdin: Option<&[u8]>,
        env: &[(&str, &str)],
        traceback: bool,
    ) {
        self.restore(saved);
        let mut outs = vec![];
        for (i, argv) in steps.iter().enumerate() {
            let argv: Vec<&str> = argv.iter().map(String::as_str).collect();
            let r = exec(&self.b, &hf_bin(), &argv, stdin, env, Duration::from_secs(120));
            let (out, err) = (self.norm(&r.stdout), argparse_neutral(&self.norm(&r.stderr)));
            if traceback && i == steps.len() - 1 {
                assert!(err.starts_with("hb: ") || err.contains("Traceback"), "{title}：{err}");
                if !testing_rust() {
                    assert!(err.contains("Traceback"), "{title}：参考实现应打印 traceback：{err}");
                }
                outs.push(json!([r.code, out]));
            } else {
                outs.push(json!([r.code, out, err]));
            }
        }
        let record = json!({"steps": outs, "files": diff(&self.files(saved), &self.files(&self.b.root))});
        self.records.push(title, record);
    }

    pub fn compare(&mut self, title: &str, steps: &[&[&str]], saved: &Path) {
        let steps: Vec<Vec<String>> = steps.iter().map(|a| args(a)).collect();
        self.compare_full(title, &steps, saved, None, &[], false);
    }

    pub fn compare_in(&mut self, title: &str, steps: &[&[&str]], saved: &Path, stdin: &str) {
        let steps: Vec<Vec<String>> = steps.iter().map(|a| args(a)).collect();
        self.compare_full(title, &steps, saved, Some(stdin.as_bytes()), &[], false);
    }

    pub fn compare_tb(&mut self, title: &str, steps: &[&[&str]], saved: &Path) {
        let steps: Vec<Vec<String>> = steps.iter().map(|a| args(a)).collect();
        self.compare_full(title, &steps, saved, None, &[], true);
    }

    /// 每条命令一个用例，标题为前缀加命令行（沙盒路径换成占位符）。
    pub fn cases(&mut self, saved: &Path, cases: &[Vec<String>], prefix: &str) {
        for argv in cases {
            let title = format!("{prefix}{}", self.b.normalize(&argv.join(" ")));
            self.compare_full(&title, std::slice::from_ref(argv), saved, None, &[], false);
        }
    }

    /// 在沙盒环境里运行被测程序做准备步骤，要求成功。
    pub fn prepare(&self, argv: &[&str], stdin: Option<&str>) {
        let r = exec(&self.b, &hf_bin(), argv, stdin.map(str::as_bytes), &[], Duration::from_secs(120));
        assert_eq!(r.code, 0, "准备步骤 {argv:?} 失败：{}{}", r.stdout, r.stderr);
    }
}

fn v(argv: &[&str]) -> Vec<String> {
    args(argv)
}

// ---- 场景 ----

fn usage() -> Vec<(String, Value)> {
    let mut w = World::new("usage");
    w.operator(&w.policy(true, 5), true, true);
    let saved = w.snapshot();
    let cases: Vec<Vec<String>> = [
        &["ssh", "init", "-h"][..],
        &["ssh", "init", "x"],
        &["ssh", "adopt"],
        &["ssh", "adopt", "-h"],
        &["ssh", "adopt", "mac", "--apply=1"],
        &["ssh", "enroll"],
        &["ssh", "enroll", "-h"],
        &["ssh", "enroll", "mac", "--port", "x"],
        &["ssh", "enroll", "mac", "--port"],
        &["ssh", "enroll", "mac", "--acc", "x"],
        &["ssh", "external", "add", "p"],
        &["ssh", "external", "add", "-h"],
        &["ssh", "external", "add", "p", "--role", "mobile"],
        &["ssh", "external", "remove"],
        &["ssh", "external", "remove", "-h"],
        &["ssh", "external", "pair", "-h"],
        &["ssh", "rotate", "mac"],
        &["ssh", "rotate", "-h"],
        &["ssh", "revoke", "mac"],
        &["ssh", "apply", "x"],
        &["ssh", "apply", "-h"],
        &["ssh", "retry", "a", "b"],
        &["ssh", "retry", "-h"],
        &["ssh", "recover"],
        &["ssh", "recover", "-h"],
        &["ssh", "acknowledge", "mac", "tn"],
        &["ssh", "acknowledge", "-h"],
        &["ssh", "bind", "mac", "x", "bogus", "r"],
        &["ssh", "bind", "mac", "x", "manual", "r", "--level", "keys"],
        &["ssh", "bind", "-h"],
        &["ssh", "tunnel", "l", "o", "u"],
        &["ssh", "tunnel", "-h"],
        &["ssh", "test"],
        &["ssh", "test", "-h"],
        &["ssh", "inventory", "x"],
        &["ssh", "inventory", "-h"],
        &["ssh", "credentials-init", "-h"],
        &["ssh", "credential-set"],
        &["ssh", "credential-set", "-h"],
        &["ssh", "whip-host", "-h"],
        &["ssh", "isolate", "mac", "--reason", "r", "--apply", "--level", "x"],
        &["ssh", "sync", "--apply", "--", "mac"],
    ]
    .iter()
    .map(|a| v(a))
    .collect();
    w.cases(&saved, &cases, "");
    std::mem::replace(&mut w.records, Records::new("")).0
}

fn init() -> Vec<(String, Value)> {
    let mut w = World::new("init");
    let cfg = w.b.config.clone();
    remove_tree(&cfg.join("fleet/.git"));
    let s = w.snapshot();
    w.compare("没有配置仓库", &[&["ssh", "init"]], &s);
    w.git(&["init", "-q", "-b", "main"]);
    w.git(&["add", "-A"]);
    w.git(&["commit", "-q", "-m", "初始"]);
    // 预置私钥（沿用已有私钥，签名可重复）。
    fs::copy(&w.signer, cfg.join("ssh-signing")).unwrap();
    fs::copy(&w.management, cfg.join("ssh-management")).unwrap();
    let saved = w.snapshot();
    w.compare("初始化（没有舰队 age 私钥）", &[&["ssh", "init"], &["ssh", "init"], &["ssh", "status"]], &saved);
    w.age_key();
    let saved = w.snapshot();
    w.compare("初始化并托管私钥", &[&["ssh", "init"], &["ssh", "init"], &["ssh", "plan"]], &saved);
    // 托管文件与本机不一致、托管文件损坏
    w.restore(&saved);
    w.prepare(&["ssh", "init"], None);
    let stored = w.snapshot();
    fs::copy(w.b.root.join("keys/ctl"), cfg.join("ssh-signing")).unwrap();
    let s = w.snapshot();
    w.compare("托管私钥与本机不一致", &[&["ssh", "init"]], &s);
    // secrets 设备自动解出：没有本机私钥，仓库里有托管文件
    w.restore(&stored);
    for name in ["ssh-signing", "ssh-signing.pub", "ssh-management", "ssh-management.pub", "ssh-authority.json"] {
        fs::remove_file(cfg.join(name)).unwrap();
    }
    let restore = w.snapshot();
    w.compare("从仓库解出运维私钥", &[&["ssh", "init"], &["ssh", "status"]], &restore);
    w.compare("sync 自动解出运维私钥", &[&["ssh", "sync"]], &restore);
    fs::remove_file(cfg.join("age.key")).unwrap();
    let s = w.snapshot();
    w.compare("没有 age 私钥无法解出", &[&["ssh", "init"], &["ssh", "sync"]], &s);
    w.restore(&restore);
    fs::copy(format!("{}.pub", w.signer.display()), cfg.join("ssh-signing.pub")).unwrap();
    let s = w.snapshot();
    w.compare("残留部分运维密钥", &[&["ssh", "init"]], &s);
    w.restore(&restore);
    fs::write(cfg.join("fleet/ssh-keys.age"), "garbage").unwrap();
    let s = w.snapshot();
    w.compare("托管文件损坏", &[&["ssh", "init"], &["ssh", "apply"]], &s);
    // 已有策略但没有托管私钥
    w.restore(&stored);
    fs::remove_file(cfg.join("fleet/ssh-keys.age")).unwrap();
    fs::remove_file(cfg.join("ssh-signing")).unwrap();
    let s = w.snapshot();
    w.compare("已有策略但没有托管私钥", &[&["ssh", "init"]], &s);
    std::mem::replace(&mut w.records, Records::new("")).0
}

fn credentials() -> Vec<(String, Value)> {
    let mut w = World::new("credentials");
    w.operator(&w.policy(false, 5), true, true);
    let saved = w.snapshot();
    w.compare_in("没有运维 age 身份", &[&["ssh", "credential-set", "tailscale"]], &saved, "tskey\n");
    w.compare("初始化运维 age 身份", &[&["ssh", "credentials-init"], &["ssh", "credentials-init"]], &saved);
    w.restore(&saved);
    w.prepare(&["ssh", "credentials-init"], None);
    let ready = w.snapshot();
    for (i, (name, token)) in [("tailscale", " tskey-api-x \n"), ("bad name", "x"), ("fw", ""), ("fw", "tok")].into_iter().enumerate() {
        // fw 运行两次；快照标题要唯一，第二次加编号。
        let title = if i == 3 { format!("写入凭据 {name} 2") } else { format!("写入凭据 {name}") };
        w.compare_in(&title, &[&["ssh", "credential-set", name]], &ready, token);
    }
    // 凭据非 UTF-8：直接报错，文字不比较。
    w.compare_in("连续写入", &[&["ssh", "credential-set", "a"], &["ssh", "credential-set", "b"]], &ready, "tok");
    fs::write(w.b.config.join("ssh-ops.age.key"), "junk\n").unwrap();
    let s = w.snapshot();
    w.compare_in("运维 age 身份无效", &[&["ssh", "credential-set", "fw"], &["ssh", "credentials-init"]], &s, "tok");
    // 不是运维端
    w.restore(&ready);
    fs::remove_file(w.b.config.join("ssh-signing")).unwrap();
    let s = w.snapshot();
    w.compare_in("非运维端写入凭据", &[&["ssh", "credential-set", "fw"]], &s, "tok");
    std::mem::replace(&mut w.records, Records::new("")).0
}

fn draft() -> Vec<(String, Value)> {
    let mut w = World::new("draft");
    let mut data = w.policy(false, 5);
    data["devices"].as_object_mut().unwrap().shift_remove("mac-arm");
    w.operator(&data, true, true);
    w.device_key();
    let saved = w.snapshot();
    let k = w.k.clone();
    let pub_ = w.file("new.pub", &format!("{} 新机器\r\n", k["new"]));
    let hostkeys = w.file("hosts", &format!("{}\n{}\n", w.hostkey, w.hostkey));
    let rsa = w.file("rsa.pub", "ssh-rsa AAAAB3NzaC1yc2E= x");
    let missing = w.b.root.join("missing.pub").display().to_string();
    let phone = w.file("phone.pub", &k["phone"]);
    let same = w.file("same.pub", &k["ctl"]);
    let fp_ctl = fingerprint(&k["ctl"]);
    let (p, h) = (pub_.as_str(), hostkeys.as_str());
    let cases: Vec<Vec<String>> = [
        &["ssh", "enroll", "mac", "--public-key", p, "--host-keys", h][..],
        &["ssh", "enroll", "mac-arm", "--account", "other", "--host", "h.example", "--port", "2222"],
        &["ssh", "enroll", "spare"],
        &["ssh", "enroll", "spare", "--host-keys", h],
        &["ssh", "enroll", "ctl", "--local-key"],
        &["ssh", "enroll", "mac", "--local-key"],
        &["ssh", "enroll", "ctl", "--local-key", "--public-key", p],
        &["ssh", "enroll", "ctl", "--public-key", p],
        &["ssh", "enroll", "box"],
        &["ssh", "enroll", "box", "--inside", "/keys"],
        &["ssh", "enroll", "vps"],
        &["ssh", "enroll", "nope"],
        &["ssh", "enroll", "mac", "--public-key", &rsa],
        &["ssh", "enroll", "mac", "--public-key", &missing],
        &["ssh", "external", "add", "tab", "--role", "mobile", "--public-key", p, "--alias", "平板"],
        &["ssh", "external", "add", " tab ", "--role", " mobile ", "--role", "mobile", "--role", "", "--public-key", p],
        &["ssh", "external", "add", "tab", "--role", "workspace-hc", "--public-key", p],
        &["ssh", "external", "add", "tab", "--role", "temp-controller", "--public-key", p],
        &["ssh", "external", "add", "tab", "--role", "nosuch", "--public-key", p],
        &["ssh", "external", "add", "tab", "--role", "", "--public-key", p],
        &["ssh", "external", "add", "bad/name", "--role", "mobile", "--public-key", p],
        &["ssh", "external", "add", "mac", "--role", "mobile", "--public-key", p],
        &["ssh", "external", "add", "tab", "--alias", "CTL", "--role", "mobile", "--public-key", p],
        &["ssh", "external", "add", "tab", "--alias", "我的手机", "--role", "mobile", "--public-key", p],
        &["ssh", "external", "add", "phone", "--role", "mobile", "--public-key", p],
        &["ssh", "external", "add", "phone", "--role", "workstation", "--public-key", &phone],
        &["ssh", "external", "add", "ctl-linux", "--role", "mobile", "--public-key", p],
        &["ssh", "external", "remove", "我的手机"],
        &["ssh", "external", "remove", "phone"],
        &["ssh", "external", "remove", "ctl"],
        &["ssh", "external", "remove", "nobody"],
        &["ssh", "rotate", "ctl", p],
        &["ssh", "rotate", "ctl", &same],
        &["ssh", "rotate", "mac", p],
        &["ssh", "rotate", "我的手机", p],
        &["ssh", "revoke", "ctl", &fp_ctl],
        &["ssh", "revoke", "ctl", "SHA256:nope"],
        &["ssh", "revoke", "ctl", ""],
        &["ssh", "rotate", "ctl", ""],
        &["ssh", "bind", "ctl", "tn", "tailscale", "dev1", "--approval-checked", "--complete", "--note", "说明"],
        &["ssh", "bind", "ctl", "fw", "external", "fw1", "--level", "sessions", "--adapter", "fw"],
        &["ssh", "bind", "ctl", "container", "manual", "x"],
        &["ssh", "bind", "ctl", "bad label", "manual", "x"],
        &["ssh", "bind", "mac", "x", "manual", "x"],
        &["ssh", "tunnel", "rev", "ctl", "rev.service", "mac", "box", "mac-arm"],
        &["ssh", "tunnel", "rev", "ctl", "rev.service", "nope"],
        &["ssh", "isolate", "ctl", "--reason", "x", "--apply"],
        &["ssh", "apply"],
        &["ssh", "retry", "vps"],
        &["ssh", "retry", "nope"],
        &["ssh", "retry", "mac"],
        &["ssh", "apply", "--activate"],
        &["ssh", "acknowledge", "ctl", "x", "--evidence", "e"],
        &["ssh", "recover", "ctl", "--verified"],
        &["ssh", "sync", "--apply"],
        &["ssh", "sync", "spare", "--apply"],
    ]
    .iter()
    .map(|a| v(a))
    .collect();
    w.cases(&saved, &cases, "准备阶段 ");
    let new_line = format!("{}\n", k["new"]);
    w.compare_in("标准输入公钥", &[&["ssh", "enroll", "mac", "--public-key", "-", "--host-keys", h]], &saved, &new_line);
    w.compare_full(
        "标准输入非 UTF-8",
        &[v(&["ssh", "external", "add", "tab", "--role", "mobile", "--public-key", "-"])],
        &saved,
        Some(b"\xff"),
        &[],
        false,
    );
    let rot = w.file("rot.pub", &k["rot"]);
    let fp_new = fingerprint(&k["new"]);
    w.compare(
        "登记、轮换、启用",
        &[
            &["ssh", "enroll", "mac", "--public-key", p, "--host-keys", h],
            &["ssh", "rotate", "mac", &rot],
            &["ssh", "revoke", "mac", &fp_new],
            &["ssh", "enroll", "spare", "--host-keys", h, "--host", "spare.example"],
            &["ssh", "status"],
            &["ssh", "apply", "--activate"],
        ],
        &saved,
    );
    std::mem::replace(&mut w.records, Records::new("")).0
}

/// 从实际扫码命令批准或拒绝新公钥，并核对两台接收端的授权文件（只断言，不进快照）。
fn whip_adds_workstation_to_registered_phone() -> Vec<(String, Value)> {
    let Some(real) = real_host_key() else {
        eprintln!("跳过 whip：需要本机 sshd Ed25519 主机公钥");
        return vec![];
    };
    let mut w = World::new("whip");
    let mut data = w.policy(true, 5);
    data["devices"]["ctl-linux"]["host_keys"] = json!([real]);
    data["retired"] = json!([fingerprint(&w.k["rot"])]);
    w.operator(&data, true, true);
    write_mode(
        &w.b.bin.join("sshd"),
        "#!/bin/sh\nprintf \"authorizedkeysfile .ssh/authorized_keys\\npubkeyauthentication yes\\n\"\n",
        0o755,
    );
    let policy_file = w.b.config.join("fleet/ssh-access.json");
    let auth = w.b.home.join(".ssh/authorized_keys");
    let saved = w.snapshot();
    w.restore(&saved);
    let mut env = w.b.env.clone();
    env.insert("TERM".into(), "xterm-256color".into());
    env.insert("PYTHONUNBUFFERED".into(), "1".into());
    let bin = hf_bin();
    let policy_of = || serde_json::from_str::<Value>(&fs::read_to_string(&policy_file).unwrap()).unwrap()["policy"].clone();
    {
        let mut p = Pty::spawn(&[&bin, "ssh", "external", "pair", "我的手机", "--target", "ctl", "--host", "100.64.0.9"], &env, &w.b.home);
        p.wait("Ctrl+C 取消");
        let text = fs::read_to_string(&auth).unwrap();
        let entry = text.lines().find(|l| l.contains("hf-whip-pair:")).expect("授权文件里没有配对入口").to_string();
        let sock = entry.split('"').nth(1).unwrap().rsplit(' ').next().unwrap().to_string();
        // 用与 Whip 相同的请求走目标机的配对 socket。
        let mut scan = |key: &str, decision: &str| -> Value {
            let mut conn = std::os::unix::net::UnixStream::connect(&sock).unwrap();
            conn.set_read_timeout(Some(Duration::from_secs(30))).unwrap();
            conn.write_all(to_json(&json!({"public_key": key, "device_name": "Whip"})).as_bytes()).unwrap();
            if !decision.is_empty() {
                p.wait("这把公钥只授权登录 ctl");
                p.wait("输入 y 批准");
                assert_eq!(policy_of(), data);
                p.send(format!("{decision}\r"), 0.15);
            }
            let mut line = String::new();
            BufReader::new(conn).read_line(&mut line).unwrap();
            serde_json::from_str(&line).unwrap_or_else(|e| panic!("配对回复不是 JSON（{e}）：{line}"))
        };
        assert_eq!(scan(&w.k["rot"], "")["code"], json!("invalid_key"));
        assert_eq!(scan(&w.k["mac"], "")["code"], json!("rejected"));
        assert_eq!(scan(&w.k["new"], "n")["code"], json!("rejected"));
        assert_eq!(policy_of(), data);
        let approval = scan(&w.k["new"], "y");
        let code = p.exited(10.0);
        assert_eq!(code, Some(0), "{}", p.text());
        assert_eq!(approval, json!({"approved": true, "fingerprint": fingerprint(&w.k["new"]), "already_present": false}));
    }
    let document: Value = serde_json::from_str(&fs::read_to_string(&policy_file).unwrap()).unwrap();
    let phone = &document["policy"]["devices"]["phone"];
    assert_eq!(phone["keys"], json!([w.k["phone"]]));
    assert_eq!(phone["whip_keys"]["targets"], json!({"ctl-linux": [w.k["new"]]}));
    let text = fs::read_to_string(&auth).unwrap();
    assert!(text.contains(&w.k["phone"]) && text.contains(&w.k["new"]) && !text.contains("hf-whip-pair:"), "{text}");
    // 另一台工作站收到同一份签名策略后，只保留原授权。
    let mac = w.b.root.join("remote/mac-arm");
    let (home, cfg, state) = (mac.display().to_string(), mac.join("config").display().to_string(), mac.join("state").display().to_string());
    let menv = [
        ("HOME", home.as_str()),
        ("HB_CONFIG_DIR", cfg.as_str()),
        ("HB_STATE_DIR", state.as_str()),
        ("HB_NODE", "mac-arm"),
        ("TERM", "xterm-256color"),
    ];
    let doc = to_json(&document);
    let r = exec(&w.b, &bin, &["ssh", "receive", "apply", "--node", "mac-arm"], Some(doc.as_bytes()), &menv, Duration::from_secs(30));
    assert_eq!(r.code, 0, "{}", r.stderr);
    assert_eq!(serde_json::from_str::<Value>(&r.stdout).unwrap()["issues"], json!([]));
    let remote_auth = fs::read_to_string(mac.join(".ssh/authorized_keys")).unwrap();
    assert!(remote_auth.contains(&w.k["phone"]) && !remote_auth.contains(&w.k["new"]), "{remote_auth}");
    vec![]
}

fn activate() -> Vec<(String, Value)> {
    let mut w = World::new("activate");
    let mut data = w.policy(false, 5);
    for name in ["down-node", "perm-node"] {
        data["devices"].as_object_mut().unwrap().shift_remove(name);
    }
    data["devices"]["spare"] = w.device(&user(), &["mobile"], &[&w.k["new"]], json!({"endpoint": {"host": "spare.example", "port": 22}}));
    w.operator(&data, true, true);
    // 舰队里仍有旧格式的 ssh_key，启用时撤下并记入 legacy。
    let fleet = w.fleet.replace("[nodes.down-node]", &format!("[nodes.down-node]\nssh_key = \"{} old\"", w.k["rot"]));
    let fleet = fleet.replace("[nodes.perm-node]\n", "[nodes.perm-node]\nssh_key = \"garbage\"\n");
    write_mode(&w.b.config.join("fleet/fleet.toml"), &fleet, 0o644);
    w.git(&["commit", "-q", "-am", "旧授权"]);
    let saved = w.snapshot();
    w.compare("缺节点不能启用", &[&["ssh", "apply", "--activate"]], &saved);
    let fleet = w.fleet.split("\n\n").filter(|b| !b.contains("down-node") && !b.contains("perm-node")).collect::<Vec<_>>().join("\n\n");
    write_mode(
        &w.b.config.join("fleet/fleet.toml"),
        &fleet.replace("[nodes.spare]", &format!("[nodes.spare]\nssh_key = \"{} old\"", w.k["rot"])),
        0o644,
    );
    w.git(&["commit", "-q", "-am", "去掉离线节点"]);
    write_mode(&w.b.root.join("remote/spare/config/ssh-authority.json"), &to_json(&json!({"key": w.signer_pub, "minimum": 1})), 0o644);
    let ready = w.snapshot();
    w.compare("暂存后启用", &[&["ssh", "apply"], &["ssh", "apply", "--activate"], &["ssh", "status"], &["ssh", "apply"]], &ready);
    w.compare("未暂存直接启用", &[&["ssh", "apply", "--activate"]], &ready);
    write_mode(&w.b.config.join("fleet/fleet.toml"), &format!("{fleet}\n# 未提交\n"), 0o644);
    let s = w.snapshot();
    w.compare("fleet.toml 有未提交变更", &[&["ssh", "apply"], &["ssh", "apply", "--activate"]], &s);
    w.restore(&ready);
    write_mode(&w.b.root.join("docker/sessions"), &py_json(&json!(["容器会话待核对"]), false, true, false), 0o644);
    let s = w.snapshot();
    w.compare("容器会话未核对", &[&["ssh", "apply"], &["ssh", "apply", "--activate"]], &s);
    std::mem::replace(&mut w.records, Records::new("")).0
}

fn active() -> Vec<(String, Value)> {
    let mut w = World::new("active");
    let mut data = w.policy(true, 5);
    data["devices"]["mac-arm"]["network"] = json!({
        "fw": {"kind": "external", "resource": "fw1", "level": 2, "adapter": "fw", "approval_checked": false, "complete": true, "note": ""},
        "tn": {"kind": "tailscale", "resource": "dev1", "level": 3, "adapter": "", "approval_checked": true, "complete": false, "note": ""},
        "desk": {"kind": "manual", "resource": "desk", "level": 3, "adapter": "", "approval_checked": false, "complete": false, "note": "拔网线"},
    });
    data["tunnels"] = json!({"rev": {"owner": "ctl-linux", "unit": "rev.service", "nodes": ["mac-arm"]}});
    w.operator(&data, true, true);
    w.device_key();
    let saved = w.snapshot();
    let pub_ = w.file("tab.pub", &w.k["new"].clone());
    let p = pub_.as_str();
    let cases: Vec<Vec<String>> = [
        &["ssh", "apply"][..],
        &["ssh", "retry"],
        &["ssh", "retry", "mac"],
        &["ssh", "retry", "down-node"],
        &["ssh", "external", "add", "tab", "--role", "mobile", "--public-key", p],
        &["ssh", "external", "remove", "phone"],
        &["ssh", "isolate", "ctl", "--reason", "x", "--apply"],
        &["ssh", "isolate", "phone", "--reason", "x", "--apply", "--level", "sessions"],
        &["ssh", "isolate", "phone", "--reason", "丢失", "--apply"],
        &["ssh", "isolate", "mac", "--reason", "  ", "--apply"],
        &["ssh", "isolate", "mac", "--reason", "丢失", "--apply"],
        &["ssh", "isolate", "mac", "--reason", "丢失", "--apply", "--level", "sessions"],
        &["ssh", "isolate", "box", "--reason", "容器异常", "--apply", "--level", "network"],
        &["ssh", "isolate", "vps", "--reason", "x", "--apply", "--level", "network"],
        &["ssh", "sync", "--apply"],
        &["ssh", "sync", "mac", "--apply"],
        &["ssh", "sync", "spare", "--apply"],
        &["ssh", "acknowledge", "mac", "tn", "--evidence", "x"],
    ]
    .iter()
    .map(|a| v(a))
    .collect();
    w.cases(&saved, &cases, "启用 ");
    // 整机断网后核对、人工回读、恢复
    let h = w.file("h", &format!("{}\n", w.hostkey));
    w.compare(
        "断网、回读、恢复",
        &[
            &["ssh", "isolate", "mac", "--reason", "设备丢失", "--apply", "--level", "network"],
            &["ssh", "status"],
            &["ssh", "acknowledge", "mac", "nope", "--evidence", "x"],
            &["ssh", "acknowledge", "mac", "desk", "--evidence", " "],
            &["ssh", "acknowledge", "mac", "desk", "--evidence", " 已拔线 "],
            &["ssh", "retry", "mac"],
            &["ssh", "recover", "mac"],
            &["ssh", "recover", "mac", "--verified"],
            &["ssh", "recover", "mac", "--verified", "--tailscale-device", "dev1"],
            &["ssh", "recover", "mac", "--verified", "--public-key", p, "--host-keys", &h],
            &["ssh", "status"],
            &["ssh", "acknowledge", "mac", "desk", "--evidence", "已恢复", "--restored"],
        ],
        &saved,
    );
    w.compare(
        "外部发起端撤销与恢复",
        &[
            &["ssh", "isolate", "我的手机", "--reason", "丢失", "--apply"],
            &["ssh", "recover", "phone", "--verified"],
            &["ssh", "recover", "phone", "--verified", "--public-key", p],
            &["ssh", "external", "list"],
        ],
        &saved,
    );
    w.compare(
        "容器断网后恢复",
        &[
            &["ssh", "isolate", "box", "--reason", "x", "--apply", "--level", "network"],
            &["ssh", "retry"],
            &["ssh", "recover", "box", "--verified"],
        ],
        &saved,
    );
    // 有机外适配器的运维令牌。
    w.restore(&saved);
    w.prepare(&["ssh", "credentials-init"], None);
    w.prepare(&["ssh", "credential-set", "fw"], Some("fw-token"));
    let tokens = w.snapshot();
    w.compare("适配器令牌", &[&["ssh", "isolate", "mac", "--reason", "x", "--apply", "--level", "network"]], &tokens);
    // 回执日志损坏或结构异常
    w.restore(&saved);
    fs::write(w.b.state.join("ssh-operations.json"), "[1").unwrap();
    let s = w.snapshot();
    w.compare("回执日志损坏", &[&["ssh", "apply"], &["ssh", "external", "remove", "phone"]], &s);
    fs::write(w.b.state.join("ssh-operations.json"), "{\"receipts\": []}").unwrap();
    let s = w.snapshot();
    w.compare_tb("回执日志结构异常", &[&["ssh", "apply"]], &s);
    // 签名私钥与固定的公钥不符
    w.restore(&saved);
    fs::copy(w.b.root.join("keys/ctl"), w.b.config.join("ssh-signing")).unwrap();
    let s = w.snapshot();
    w.compare("签名私钥不符", &[&["ssh", "external", "remove", "phone"]], &s);
    std::mem::replace(&mut w.records, Records::new("")).0
}

fn remote_push() -> Vec<(String, Value)> {
    let mut w = World::new("remote_push");
    let bare = w.b.root.join("bare.git");
    let mut c = Command::new("git");
    c.args(["init", "-q", "--bare"]).arg(&bare);
    assert_eq!(run_command(&mut c, None, Duration::from_secs(60)).code, 0);
    w.git(&["remote", "add", "origin", &bare.display().to_string()]);
    w.operator(&w.policy(false, 5), true, true);
    w.git(&["push", "-q", "-u", "origin", "main"]);
    let saved = w.snapshot();
    let pub_ = w.file("tab.pub", &w.k["new"].clone());
    w.compare("推送到远端", &[&["ssh", "external", "add", "tab", "--role", "mobile", "--public-key", &pub_]], &saved);
    w.git(&["branch", "--unset-upstream"]);
    let s = w.snapshot();
    w.compare("没有上游", &[&["ssh", "external", "remove", "phone"]], &s);
    std::mem::replace(&mut w.records, Records::new("")).0
}

fn legacy() -> Vec<(String, Value)> {
    let mut w = World::new("legacy");
    let legacy = json!({"schema": 1, "revision": 4, "active": false, "isolation": {}, "retired": [], "tunnels": {}, "legacy": [],
                        "devices": {"ctl-linux": {"kind": "hf", "role": "controller", "account": user(), "keys": [w.k["ctl"]],
                                                  "host_keys": [w.hostkey], "network": {}}}});
    w.operator(&legacy, true, true);
    let saved = w.snapshot();
    let cases: Vec<Vec<String>> =
        [&["ssh", "sync"][..], &["ssh", "sync", "ctl"], &["ssh", "sync", "--apply"], &["ssh", "sync", "ctl", "--apply"]]
            .iter()
            .map(|a| v(a))
            .collect();
    w.cases(&saved, &cases, "旧格式 ");
    let mut broken = legacy.clone();
    broken.as_object_mut().unwrap().shift_remove("tunnels");
    w.operator(&broken, true, true);
    let s = w.snapshot();
    w.compare_tb("旧格式缺字段", &[&["ssh", "sync"]], &s);
    std::mem::replace(&mut w.records, Records::new("")).0
}

fn adopt() -> Vec<(String, Value)> {
    let mut w = World::new("adopt");
    w.operator(&w.policy(true, 5), true, true);
    let saved = w.snapshot();
    let cases: Vec<Vec<String>> = [
        &["ssh", "adopt", "spare"][..],
        &["ssh", "adopt", "mac"],
        &["ssh", "adopt", "ctl"],
        &["ssh", "adopt", "down-node"],
        &["ssh", "adopt", "vps"],
        &["ssh", "adopt", "box"],
        &["ssh", "adopt", "nope"],
        &["ssh", "adopt", "mac", "--apply"],
        &["ssh", "adopt", "perm-node", "--apply"],
    ]
    .iter()
    .map(|a| v(a))
    .collect();
    w.cases(&saved, &cases, "接入 ");
    // HOST_KEY 脚本读本机真实的 sshd 主机公钥（只读），扫描桩回显同一把；没有时这条用例跳过。
    if let Some(real) = real_host_key() {
        fs::write(w.b.root.join("hostkeys/spare.example"), real).unwrap();
        let s = w.snapshot();
        w.compare("接入未纳管节点", &[&["ssh", "adopt", "spare", "--apply"], &["ssh", "adopt", "spare"]], &s);
    } else {
        eprintln!("跳过“接入未纳管节点”：需要本机 sshd Ed25519 主机公钥");
        w.records.skip("接入未纳管节点");
    }
    w.restore(&saved);
    fs::write(w.b.root.join("hostkeys/spare.example"), &w.k["rot"]).unwrap();
    let s = w.snapshot();
    w.compare("主机公钥不符", &[&["ssh", "adopt", "spare", "--apply"]], &s);
    w.restore(&saved);
    write_mode(&w.b.root.join("remote/mac-arm/config/ssh-authority.json"), &to_json(&json!({"key": w.k["rot"], "minimum": 1})), 0o644);
    let s = w.snapshot();
    w.compare("目标固定了另一把签名公钥", &[&["ssh", "adopt", "mac"], &["ssh", "adopt", "mac", "--apply"]], &s);
    w.restore(&saved);
    fs::remove_file(w.b.config.join("ssh-signing")).unwrap();
    let s = w.snapshot();
    w.compare("非运维端", &[&["ssh", "adopt", "mac"]], &s);
    std::mem::replace(&mut w.records, Records::new("")).0
}

fn probe() -> Vec<(String, Value)> {
    let mut w = World::new("probe");
    w.operator(&w.policy(true, 5), true, true);
    w.device_key();
    let k = w.k.clone();
    write_mode(
        &w.b.root.join("remote/vps-a/.ssh/authorized_keys"),
        &format!(
            "restrict,command=\"x\" {} hf:mac-arm\n# 注释\n{} 旧 ctl-linux 机器\nfrom=\"a b\" {} \"带 空格\"\nssh-rsa !!! bad\n{}\n",
            k["mac"], k["ctl"], k["phone"], k["new"]
        ),
        0o644,
    );
    write_mode(&w.b.home.join(".ssh/authorized_keys"), &format!("{} 来自 mac-arm\n", k["mac"]), 0o644);
    let saved = w.snapshot();
    let fp = fingerprint(&k["ctl"]);
    let cases: Vec<Vec<String>> = [
        &["ssh", "test", "mac"][..],
        &["ssh", "test", "mac", "--via", "ctl"],
        &["ssh", "test", "vps"],
        &["ssh", "test", "down-node"],
        &["ssh", "test", "perm-node", "--fingerprint", &fp],
        &["ssh", "test", "box"],
        &["ssh", "test", "spare"],
        &["ssh", "test", "nope"],
        &["ssh", "test", "mac", "--fingerprint", "SHA256:x"],
        &["ssh", "inventory"],
        &["ssh", "inventory", "--json"],
    ]
    .iter()
    .map(|a| v(a))
    .collect();
    w.cases(&saved, &cases, "只读 ");
    std::mem::replace(&mut w.records, Records::new("")).0
}

fn connect() -> Vec<(String, Value)> {
    // 显式指定线路的 hb connect（ssh ProxyCommand）：经跳板、宿主机第二跳和各类线路错误。
    let mut w = World::new("connect");
    let mut data = w.policy(true, 5);
    data["forwarding"] = json!({"vps-a": {"mac-arm": [["mac-arm", 22]], "ctl-linux": [["192.0.2.10", 22]]}});
    w.operator(&data, true, true);
    w.device_key();
    let saved = w.snapshot();
    let cases: Vec<(&[&str], Vec<(&str, &str)>)> = vec![
        (&["connect", "mac-arm.hf", "via:vps"], vec![]),
        (&["connect", "mac", "via:vps-a/direct/system"], vec![]),
        (&["connect", "box-mnt.hf", "via:vps"], vec![]),
        (&["connect", "mac", "via:nope"], vec![]),
        (&["connect", "mac", "via:ctl"], vec![]),
        (&["connect", "mac", "via:"], vec![]),
        (&["connect", "mac", "via:vps/x"], vec![]),
        (&["connect", "mac", "via:vps/bogus/system"], vec![]),
        (&["connect", "mac", "bogus"], vec![]),
        (&["connect", "spare", "clash"], vec![]),
        (&["connect", "box", "tailscale"], vec![]),
        (&["connect", "box", "parent"], vec![]),
        (&["connect", "nope.hf", "via:vps"], vec![]),
        (&["connect", "mac"], vec![("HB_CONNECT_VIA", "vps")]),
        (&["connect", "mac"], vec![("HB_CONNECT_ENTRY", "direct")]),
        (&["connect", "mac"], vec![("HB_CONNECT_VIA", "vps"), ("HB_CONNECT_ROUTE", "direct")]),
        (&["connect", "mac", "via:vps"], vec![("HB_CONNECT_ROUTE", "bogus")]),
        (&["connect", "box"], vec![("HB_CONNECT_ROUTE", "parent")]),
    ];
    for (argv, env) in &cases {
        let shown: Vec<String> = env.iter().map(|(k, v)| format!("'{k}': '{v}'")).collect();
        let title = format!("{} {{{}}}", argv.join(" "), shown.join(", "));
        w.compare_full(&title, &[v(argv)], &saved, None, env, false);
    }
    // 没有启用的策略：沿用已生成的跳板别名
    w.restore(&saved);
    for path in [w.b.state.join("ssh-access.json"), w.b.config.join("fleet/ssh-access.json")] {
        fs::remove_file(path).unwrap();
    }
    let unmanaged = w.snapshot();
    for argv in [&["connect", "mac", "via:vps"][..], &["connect", "box", "via:vps"], &["connect", "box", "parent"]] {
        w.compare(&format!("未启用 {}", argv.join(" ")), &[argv], &unmanaged);
    }
    std::mem::replace(&mut w.records, Records::new("")).0
}

/// 全部场景并行运行，记录合成一份快照 golden/snapshots/ssh_write.json。
#[test]
fn ssh_write() {
    if skip() {
        return;
    }
    run_scenarios(
        "ssh_write",
        &[
            ("usage", usage),
            ("init", init),
            ("credentials", credentials),
            ("draft", draft),
            ("whip", whip_adds_workstation_to_registered_phone),
            ("activate", activate),
            ("active", active),
            ("remote_push", remote_push),
            ("legacy", legacy),
            ("adopt", adopt),
            ("probe", probe),
            ("connect", connect),
        ],
    );
}
