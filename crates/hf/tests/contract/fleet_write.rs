//! 约定：hb fleet 的写操作（trust、github-keys、distribute、promote/demote <机器>、装有 Herdr 时的 demote、
//! join --repo、hostkey）以及 role、monitor 中改动远端或配置仓库的子路径。
//!
//! 沿用 fleet.rs 的记账桩（hc exec 以 remote/<机器> 为 HOME 在本机执行），另加确定性的 ssh-keygen、记账的 gh，
//! 以及认识 promote/demote/fleet sync/config receive 的远端 hb。全部操作只发生在沙盒里。
//! 用例与桩在 cases/fleet_misc_write.json，期望值在 golden/snapshots/fleet_misc_write.json。

use std::fs;
use std::sync::OnceLock;

use regex::Regex;
use serde_json::{Value, json};

use crate::fleet::{drop_slow_reads, link_hf, with_internal, ctl_node_toml, fixture_text, fleet_world, git, git_repo, have_git, konst, load, put, run, snapshot, strings};
use crate::harness::{Sandbox, Snapshots};

fn data() -> &'static Value {
    static DATA: OnceLock<Value> = OnceLock::new();
    DATA.get_or_init(|| load("fleet_misc_write"))
}

fn c(name: &str) -> String {
    konst(data(), name)
}

fn fleet_toml(b: &Sandbox) -> String {
    fs::read_to_string(b.config.join("fleet/fleet.toml")).unwrap()
}

fn set_fleet_toml(b: &Sandbox, text: &str) {
    fs::write(b.config.join("fleet/fleet.toml"), text).unwrap();
}

fn hexed(s: &str) -> String {
    s.bytes().map(|x| format!("{x:02x}")).collect()
}

fn stubs(b: &Sandbox) {
    put(b, "bin/ssh-keygen", &c("SSH_KEYGEN"), true);
    put(b, "bin/gh", &c("GH"), true);
    // 拉起桥接守护进程时用的 hb：什么都不做。
    put(b, "bin/hb", "#!/bin/sh\nexit 0\n", true);
}

fn world(b: &Sandbox) {
    fleet_world(b);
    stubs(b);
    // 远端不继承沙盒的状态与配置目录，各自写在 remote/<机器> 下。
    let hc = konst(crate::fleet::data(), "HC")
        .replace("HOME=\"$root/remote/$m\" exec", "HOME=\"$root/remote/$m\" HB_STATE_DIR= HB_CONFIG_DIR= exec");
    put(b, "bin/hc", &hc, true);
    put(b, "remote/mac-arm/.local/bin/hb", &with_internal(&c("REMOTE_HF")), true);
    link_hf(b);
}

fn mac_controller(b: &Sandbox) {
    put(b, "remote/mac-arm/.config/hb/node.toml", "name = \"mac-arm\"\ncontroller = true\n", false);
}

/// 一个仍登记公钥的非控制端、两个经宿主机写授权文件的容器（宿主为本机、mac-arm）。
fn trust_nodes(b: &Sandbox) {
    let root = b.root_str();
    let mut text = fleet_toml(b).replace("[nodes.cmd-node]\n", "[nodes.cmd-node]\nssh_key = \"ssh-ed25519 AAAAOLD old@x\"\n");
    text += &format!(
        "\n[nodes.ctr-a]\nparent = \"ctl-linux\"\nhost_authorized_keys = \"{root}/host-a/authorized\"\n\
         \n[nodes.ctr-b]\nparent = \"mac-arm\"\nhost_authorized_keys = \"{root}/host-b/authorized\"\n\
         \n[nodes.ctr-c]\nparent = \"nowhere\"\nhost_authorized_keys = \"/x\"\n"
    );
    set_fleet_toml(b, &text);
    put(b, "host-a/authorized", "ssh-rsa AAAAKEEP keep@x\n", false);
    fs::create_dir_all(b.root.join("host-b")).unwrap();
}

fn github_fleet(b: &Sandbox) {
    let text = fleet_toml(b)
        .replace("[fleet]\nsource = \"git+ssh://git@example.invalid/hf/herdr-bevy.git\"\n", c("GITHUB_FLEET").trim_start_matches('\n'));
    let text = text.replacen(
        "roles = [\"workstation\"]\n",
        "roles = [\"workstation\"]\ngithub_keys = {config = \"ssh-ed25519 AAAAREG1\", source = \"ssh-ed25519 AAAAREG2\"}\n",
        1,
    );
    set_fleet_toml(b, &text);
    let cfg = format!("ssh-ed25519 AAAAC3{}", hexed("hf-config-ctl-linux"));
    let keys = json!([
        {"id": 1, "title": "hf-config-ctl-linux", "key": format!("{cfg} c"), "read_only": true},
        {"id": 2, "title": "hf-config-gone", "key": "ssh-ed25519 AAAAGONE", "read_only": true},
        {"id": 9, "title": "hf-deploy-old", "key": "ssh-ed25519 AAAAOLD9", "read_only": false},
        {"id": 3, "title": "hf-config-box-mnt", "key": "ssh-ed25519 AAAABOX", "read_only": true},
        {"id": 4, "title": "manual", "key": "ssh-ed25519 AAAAMAN", "read_only": true},
    ]);
    put(b, "gh/repos_team_fleet-common_keys.json", &keys.to_string(), false);
    let source =
        json!([{"id": 5, "title": "hf-source-mac", "key": format!("ssh-ed25519 AAAAC3{}", hexed("hf-source-mac-arm")), "read_only": true}]);
    put(b, "gh/repos_team_herdr-bevy_keys.json", &source.to_string(), false);
}

/// 配置仓库有 origin（沙盒内的裸仓库）；mac-arm 上的配置仓库分叉，本机 ~/.config/hb/fleet 缺失。
fn drift_world(b: &Sandbox) {
    let repo = b.config.join("fleet");
    let origin = b.root.join("origin.git");
    let origin_s = origin.display().to_string();
    git(&b.root, &["init", "-q", "--bare", "-b", "main", &origin_s]);
    git(&repo, &["remote", "add", "origin", &origin_s]);
    git(&repo, &["push", "-q", "origin", "main"]);
    let remote = b.root.join("remote/mac-arm/.config/hb/fleet");
    git(&b.root, &["clone", "-q", &origin_s, &remote.display().to_string()]);
    fs::write(remote.join("local.txt"), "x").unwrap();
    git(&remote, &["add", "-A"]);
    git(&remote, &["commit", "-q", "-m", "本地"]);
}

/// 本机与 mac-arm 都是在线、守护进程在运行且窗格进入 hc 的控制端；mac-arm 未声明 controller。
fn healthy_controllers(b: &Sandbox) {
    put(b, "bin/pgrep", "#!/bin/sh\nexit 0\n", true);
    let shell = "[terminal]\ndefault_shell = \"/x/hf-pane-shell\"\n";
    put(b, "home/.config/herdr/config.toml", shell, false);
    put(b, "remote/mac-arm/.config/herdr/config.toml", shell, false);
    put(b, "home/.local/bin/hb", &c("REMOTE_HF"), true);
    put(b, "home/.config/hb/node.toml", "name = \"ctl-linux\"\ncontroller = true\n", false);
    mac_controller(b);
}

fn monitor_world(b: &Sandbox) {
    fleet_world(b);
    put(b, "bin/hc", &c("MONITOR_HC"), true);
    let machines: Vec<Value> =
        ["mac-arm", "box-mnt", "cmd-node", "ctl-linux", "dup-x"].iter().map(|n| json!({"name": n, "state": "connected"})).collect();
    put(b, "machines.json", &json!({"machines": machines}).to_string(), false);
    put(b, "samples/mac-arm", &c("MAC_SAMPLE"), false);
    put(b, "samples/box-mnt", &c("BOX_SAMPLE"), false);
    put(b, "samples/ctl-linux", &c("LINUX_SAMPLE"), false);
    put(b, "samples/cmd-node", "hello\n", false);
    let history: Vec<f64> = (0..60).map(f64::from).collect();
    let state = json!({"at": 5, "rows": [
        {"device": "gone", "at": 1, "checked": 1, "cpu": 3.0},
        {"device": "plain-off", "at": 2, "checked": 2, "cpu": 9.5, "memory_total": 100, "memory_used": 50,
         "disks": [{"mount": "/", "total": 10, "used": 5, "free": 5}], "history": [1, 2.5]},
        {"device": "mac-arm", "at": 3, "checked": 3, "cpu": 1.0, "history": history},
    ]});
    put(b, "state/monitor.json", &state.to_string(), false);
}

/// 可供 join --repo 克隆的配置仓库（../origin.git，相对于 HOME）；本机尚无配置仓库。
fn origin_repo(b: &Sandbox) {
    let src = b.root.join("origin-src");
    fs::create_dir_all(&src).unwrap();
    fs::write(src.join("fleet.toml"), fixture_text()).unwrap();
    git(&src, &["init", "-q", "-b", "main"]);
    git(&src, &["add", "-A"]);
    git(&src, &["commit", "-q", "-m", "初始"]);
    git(&b.root, &["clone", "-q", "--bare", &src.display().to_string(), &b.root.join("origin.git").display().to_string()]);
    fs::remove_dir_all(&src).unwrap();
    fs::remove_dir_all(b.config.join("fleet")).unwrap();
}

/// 另一台已连接的节点：回读到的版本不符；还有一台没装 hb。
fn bad_head(b: &Sandbox) {
    let mut machines: Value = serde_json::from_str(&fs::read_to_string(b.root.join("machines.json")).unwrap()).unwrap();
    let list = machines["machines"].as_array_mut().unwrap();
    list.push(json!({"name": "bad-head", "state": "connected", "target": "x@bad-head"}));
    list.push(json!({"name": "no-hf", "state": "connected", "target": "x@no-hf"}));
    put(b, "machines.json", &machines.to_string(), false);
    put(b, "remote/bad-head/.local/bin/hb", &c("REMOTE_HF"), true);
    set_fleet_toml(b, &(fleet_toml(b) + "\n[nodes.bad-head]\nuser = \"x\"\n\n[nodes.no-hf]\nuser = \"x\"\n"));
}

const HERDR_CONFIG: &str = "[keys]\nprefix = \"ctrl+b\"\n\n[[keys.command]]\nkey = \"prefix+f\"\ntype = \"plugin_action\"\n\
command = \"herdr.bevy.open\"\ndescription = \"舰队看板（hb）\"\n\n[[keys.command]]\nkey = \"prefix+t\"\n\
type = \"plugin_action\"\ncommand = \"herdr.bevy.work\"\ndescription = \"工作台：工作树与会话（hb）\"\n\
\n[[keys.command]]\nkey = \"prefix+x\"\ntype = \"plugin_action\"\ncommand = \"other\"\ndescription = \"x\"\n";

fn setup(b: &Sandbox, name: &str) {
    match name {
        "stubs" => stubs(b),
        "world" => world(b),
        "git_repo" => git_repo(b),
        "ctl_node_toml" => ctl_node_toml(b),
        "mac_controller" => mac_controller(b),
        "trust_nodes" => trust_nodes(b),
        "github_fleet" => github_fleet(b),
        "hostkey_ssh" => put(b, "bin/ssh", &c("SSH_HOSTKEY"), true),
        "docker_world" => {
            put(b, "bin/docker", &c("DOCKER"), true);
            put(b, "docker.db", "old-junk exited busybox\nlive-one running nginx\ngone-two created alpine\n", false);
        }
        "drift_world" => drift_world(b),
        "patrol_state" => put(
            b,
            "state/patrol.json",
            &json!({"at": 1, "keys": ["mac-arm|member|config|drift"], "alerts": [{"level": "warn", "title": "旧告警"}],
                    "maintained": ["x"]})
            .to_string(),
            false,
        ),
        "healthy_controllers" => healthy_controllers(b),
        "mac_declared" => {
            set_fleet_toml(b, &fleet_toml(b).replacen("roles = [\"workstation\"]\n", "roles = [\"controller\", \"workstation\"]\n", 1))
        }
        // 已登记公钥、暂时没有连上 hc 的控制端。
        "mac_offline" => {
            set_fleet_toml(b, &fleet_toml(b).replacen("[nodes.mac-arm]\n", "[nodes.mac-arm]\nssh_key = \"ssh-ed25519 AAAAMAC mac@x\"\n", 1));
            put(b, "machines.json", "{\"machines\": []}", false);
        }
        "monitor_world" => monitor_world(b),
        "no_gh_lists" => {
            let _ = fs::remove_dir_all(b.root.join("gh"));
        }
        "origin_repo" => origin_repo(b),
        "no_fleet_dir" => fs::remove_dir_all(b.config.join("fleet")).unwrap(),
        "herdr_config" => put(b, "home/.config/herdr/config.toml", HERDR_CONFIG, false),
        "bad_head" => bad_head(b),
        "mac_proxy" => set_fleet_toml(
            b,
            &fleet_toml(b).replace("host = \"mac-arm\"\n", "host = \"mac-arm\"\nproxy = \"http://127.0.0.1:7897\"\nuser = \"root\"\n"),
        ),
        _ => panic!("未知的准备步骤 {name}"),
    }
}

/// 一个命令行以 `hb daemon` 结尾的占位进程，让“守护进程已在运行”不取决于宿主上有没有真的守护进程。
/// 它只等标准输入关闭；测试进程意外退出时管道随之关闭，不会留下。
struct FakeDaemon(std::process::Child);

impl FakeDaemon {
    fn start(b: &Sandbox) -> Self {
        let hf = b.root.join("bin/hb");
        let child = std::process::Command::new("/bin/sh")
            .args(["-c", "read -r _; exit 0"])
            .arg(hf)
            .arg("daemon")
            // 只有家目录相同的才算本机的守护进程。
            .env("HOME", &b.home)
            .stdin(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        FakeDaemon(child)
    }
}

impl Drop for FakeDaemon {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// 运行一次，返回 (退出码, stdout, stderr, 文件表)；文件表抹平备份名，并固定 hc.log 的顺序。
fn run_case(argv: &[String], env: &Value, steps: &[String], stdin: Option<&str>) -> (i32, String, String, Value) {
    static BAK: OnceLock<Regex> = OnceLock::new();
    let bak = BAK.get_or_init(|| Regex::new(r"\.hf-[0-9]+\.bak$").unwrap());
    let b = Sandbox::new();
    b.gnu_sed();
    let mut daemon = None;
    for name in steps {
        if name == "bridge_daemon" {
            daemon = Some(FakeDaemon::start(&b));
        } else {
            setup(&b, name);
        }
    }
    let (code, stdout, stderr) = run(&b, argv, env, stdin);
    drop(daemon);
    let first = argv[0].as_str();
    // 采样到输出之间可能跨过几秒。
    static AGO: OnceLock<Regex> = OnceLock::new();
    let ago = AGO.get_or_init(|| Regex::new(r"采样于 [0-9] 秒前").unwrap());
    let stdout = if first == "monitor" { ago.replace_all(&stdout, "采样于 0 秒前").into_owned() } else { stdout };
    let mut files = serde_json::Map::new();
    for (rel, mut text) in snapshot(&b) {
        if rel == "hc.log" {
            // 并行核对时读取 hc 机器列表的次数取决于线程时序。
            if first == "role" {
                text = text.split_inclusive('\n').filter(|l| *l != "hc machine ls --json\n").collect();
            }
            // 并行分发、采样或核对，调用顺序不固定。
            if argv.iter().any(|a| a == "distribute") || first == "monitor" || first == "role" {
                let mut lines: Vec<&str> = text.split_inclusive('\n').collect();
                lines.sort();
                text = lines.concat();
            }
        }
        files.insert(bak.replace(&rel, ".hf-<TS>.bak").into_owned(), Value::String(text));
    }
    (code, stdout, stderr, Value::Object(files))
}

#[test]
fn fleet_write() {
    assert!(have_git(), "需要 git");
    let mut snap = Snapshots::open("fleet_misc_write");
    for case in data()["cases"].as_array().unwrap() {
        let title = case["title"].as_str().unwrap();
        let begun = std::time::Instant::now();
        let (code, stdout, stderr, mut files) =
            run_case(&strings(&case["argv"]), &case["env"], &strings(&case["setup"]), case["stdin"].as_str());
        drop_slow_reads(&snap, title, begun, &mut files);
        snap.check(title, json!([code, stdout, stderr, files]));
    }
    snap.finish();
}

/// 增加标记后写入舰队配置并发布，设备别名换成登记名；参数有误时在写入之前报错。
#[test]
fn role_ignore() {
    let case = |args: &[&str]| {
        let argv: Vec<String> = ["role", "ignore"].iter().chain(args).map(|s| s.to_string()).collect();
        run_case(&argv, &json!({}), &["world".to_string()], None)
    };
    let mut snap = Snapshots::open("fleet_misc_write_role_ignore");
    let (code, stdout, stderr, files) = case(&["mac", "container:x", "--reason", "保留", "--until", "2099-01-02"]);
    snap.check("role ignore", json!([code, stdout, stderr, files]));
    snap.finish();
    for (args, message) in [
        (vec!["mac", "x"], "资源ID x 无效"),
        (vec!["mac", "unit:u", "--until", "2001-01-01"], "到期日期 2001-01-01 已经过去"),
        (vec!["mac", "unit:u", "--off"], "mac-arm 的 unit:u 没有保留标记"),
        (vec!["mac", "unit:u", "--off", "--reason", "r"], "--off 不能与"),
        (vec!["nobody", "unit:u"], "舰队中没有设备 nobody"),
    ] {
        let (code, stdout, stderr, after) = case(&args);
        assert_eq!((code, stdout.as_str()), (1, ""), "{args:?} {stderr}");
        assert!(stderr.starts_with(&format!("hb: {message}")), "{args:?} {stderr}");
        assert!(!after["config/fleet/fleet.toml"].as_str().unwrap().contains("residue"), "{args:?}");
    }
}
