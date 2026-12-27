//! 扩展：查登记、校验、执行 `hb-x-<名字>`。面向扩展作者的说明见 docs/extensions.md，协议类型在 hf-ext-sdk。
//!
//! 核心的内置命令、设备端命令、页签和部署包总是优先，这里只在内置表未命中时使用；`agents` 除外，
//! 扩展登记接管后内置入口不再执行。没有任何登记时，本模块的函数都不产生输出。
//!
//! 扩展点的输入、输出与标准错误可能含密钥或订阅令牌：只经管道传递，不写日志、不写状态文件，
//! 失败时只取扩展标准错误的最后一行（由扩展保证不含机密）。

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::os::unix::fs::MetadataExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use hf_ext_sdk::manifest::{self, Manifest};
use hf_ext_sdk::registry::{Entry, Registry};
use hf_ext_sdk::verify::{self, Place, Refused, Verified};
use hf_ext_sdk::{HAS_UNAVAILABLE, INTERFACE, UNAVAILABLE_CODE, UNAVAILABLE_MARK, bundle, exec, vars};
use serde_json::{Map, Value, json};

use crate::roles::Finding;
use crate::{config, paths, util};

/// 一次查询用到的全部信息：在哪里找扩展、当前登记。
pub struct Set {
    pub place: Place,
    pub registry: Registry,
    config_dir: PathBuf,
    state_dir: PathBuf,
    /// 以 root 使用登录用户的扩展：不向扩展传配置与状态目录，不读写该用户的缓存。
    borrowed: bool,
    /// 舰队配置里登记过的节点名。
    hosts: Vec<String>,
}

/// 校验通过、清单可用的扩展。
pub struct Ext {
    pub manifest: Manifest,
    pub entry: Entry,
    pub file: Verified,
    env: Vec<(&'static str, OsString)>,
    /// 不应传给扩展的变量。
    drop: Vec<&'static str>,
}

fn uid() -> u32 {
    unsafe { libc::geteuid() }
}

fn home_of(uid: u32) -> Option<PathBuf> {
    unsafe {
        let pw = libc::getpwuid(uid);
        if pw.is_null() {
            return None;
        }
        let dir = std::ffi::CStr::from_ptr((*pw).pw_dir).to_string_lossy().into_owned();
        (!dir.is_empty()).then(|| dir.into())
    }
}

/// 本程序的绝对路径；运行中被新版本替换时 Linux 会在末尾加 “ (deleted)”，仍用原路径。
fn self_path() -> PathBuf {
    let path = crate::paths::hf_exe().unwrap_or_else(|_| "hb".into());
    match path.to_str().and_then(|p| p.strip_suffix(" (deleted)")) {
        Some(p) => p.into(),
        None => path,
    }
}

/// 以 root 运行时选用的家目录与允许的属主。
struct RootHome {
    home: PathBuf,
    owners: Vec<u32>,
}

/// 依次看：自身路径 `<目录>/.local/bin/hb` 的目录、SUDO_UID 的家目录、$HOME，选第一个有舰队配置或 registry.toml 的。
/// hb 属主是 root 时只接受 root 的文件，不让“系统目录里的 hb”借 sudo 执行登录用户能改的程序。
fn root_home(exe: &Path, exe_owner: u32, sudo_uid: Option<u32>, home: &Path, home_of: impl Fn(u32) -> Option<PathBuf>, has: impl Fn(&Path) -> bool) -> RootHome {
    let mut candidates: Vec<(PathBuf, u32)> = Vec::new();
    if let Some(dir) = exe.to_str().and_then(|p| p.strip_suffix("/.local/bin/hb")) {
        candidates.push((dir.into(), exe_owner));
    }
    if let Some(user) = sudo_uid {
        if let Some(dir) = home_of(user) {
            candidates.push((dir, user));
        }
    }
    candidates.push((home.to_path_buf(), 0));
    let found = candidates.into_iter().find(|(dir, _)| has(dir)).unwrap_or((home.to_path_buf(), 0));
    // 登录用户本来就能换掉自己拥有的 hb，接受同一用户的扩展没有放宽权限；其他用户的不接受。
    let owners = if found.1 != 0 && found.1 == exe_owner { vec![0, found.1] } else { vec![0] };
    RootHome { home: found.0, owners }
}

struct Locus {
    place: Place,
    config_dir: PathBuf,
    state_dir: PathBuf,
    borrowed: bool,
}

fn ext_dir(home: &Path) -> PathBuf {
    match std::env::var_os("HB_EXT_DIR") {
        Some(dir) if !dir.is_empty() => dir.into(),
        _ => home.join(".local/share/hb/ext"),
    }
}

fn locus() -> Locus {
    let own = |owners: Vec<u32>| {
        let state_dir = paths::state_dir();
        Locus {
            place: Place { dir: ext_dir(&paths::home()), owners, cache: Some(state_dir.join("ext")) },
            config_dir: paths::config_dir(),
            state_dir,
            borrowed: false,
        }
    };
    let me = uid();
    if me != 0 {
        return own(vec![me, 0]);
    }
    let exe = self_path();
    let exe_owner = std::fs::metadata(&exe).map(|m| m.uid()).unwrap_or(0);
    let sudo_uid = std::env::var("SUDO_UID").ok().and_then(|v| v.parse().ok());
    let home = paths::home();
    let config_of = |dir: &Path| if dir == home { paths::config_dir() } else { dir.join(".config/hb") };
    let found = root_home(&exe, exe_owner, sudo_uid, &home, home_of, |dir| config_of(dir).join("fleet/fleet.toml").exists() || ext_dir(dir).join("registry.toml").exists());
    if found.home == home {
        return own(found.owners);
    }
    let config_dir = config_of(&found.home);
    Locus { place: Place { dir: ext_dir(&found.home), owners: found.owners, cache: None }, config_dir, state_dir: found.home.join(".local/state/hb"), borrowed: true }
}

impl Set {
    /// 读取当前登记。本机有舰队配置时只认它，读不了或解析失败就报错，不退回 registry.toml。
    pub fn load() -> Result<Set, String> {
        let at = locus();
        let file = at.config_dir.join("fleet/fleet.toml");
        let (registry, hosts) = match std::fs::read_to_string(&file) {
            Ok(text) => {
                // 没有 ext 字样就不可能有登记，省掉一次解析。
                if text.contains("ext") {
                    if uid() == 0 {
                        let meta = std::fs::metadata(&file).map_err(|e| util::os_error(&e, Some(&file)))?;
                        if meta.uid() != 0 || !at.place.owners.contains(&0) {
                            verify::check_owner(&meta, &at.place.owners, "舰队配置")?;
                        }
                    }
                    let raw = config::parse_text(&text).map_err(|e| format!("舰队配置无法解析：{e}"))?;
                    let hosts = ["nodes", "ssh_hosts"].iter().filter_map(|k| raw.get(*k)?.as_object()).flat_map(|t| t.keys().cloned()).collect();
                    (Registry::parse(raw.get("ext")), hosts)
                } else {
                    Default::default()
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => match verify::read_registry(&at.place)? {
                Some(text) => (Registry::parse_toml(&text).map_err(|e| format!("registry.toml 无法解析：{e}"))?, Vec::new()),
                None => Default::default(),
            },
            Err(e) => return Err(util::os_error(&e, Some(&file))),
        };
        Ok(Set { place: at.place, registry, config_dir: at.config_dir, state_dir: at.state_dir, borrowed: at.borrowed, hosts })
    }

    pub fn is_empty(&self) -> bool {
        self.registry.entries.is_empty()
    }

    fn entries(&self) -> impl Iterator<Item = &Entry> {
        self.registry.entries.values()
    }

    /// 哪个扩展登记了这一项；两个扩展都登记时谁也不算。
    fn owner(&self, what: &str, word: &str, list: impl Fn(&Entry) -> &[String]) -> Result<Option<&Entry>, String> {
        let owners: Vec<&Entry> = self.entries().filter(|e| list(e).iter().any(|w| w == word)).collect();
        match owners.as_slice() {
            [] => Ok(None),
            [one] => Ok(Some(one)),
            many => Err(format!("{what} {word} 被多个扩展登记：{}；只能保留一个", many.iter().map(|e| e.name.as_str()).collect::<Vec<_>>().join("、"))),
        }
    }

    /// 本机登记名；不在舰队配置里时为空。
    fn node(&self) -> String {
        if self.borrowed {
            let raw = std::fs::read_to_string(self.config_dir.join("node.toml")).ok().and_then(|t| config::parse_text(&t).ok()).unwrap_or_default();
            return raw.get("name").and_then(Value::as_str).unwrap_or("").to_string();
        }
        if self.hosts.is_empty() {
            return std::env::var("HB_NODE").unwrap_or_default();
        }
        let name = config::load_node().name;
        if self.hosts.contains(&name) { name } else { String::new() }
    }

    /// 校验并读取清单；错误文字以扩展名开头，可直接给用户看。
    pub fn open(&self, name: &str) -> Result<Ext, Problem> {
        let Some(entry) = self.registry.entries.get(name) else {
            return Err(Problem { ext: name.into(), missing: false, why: format!("扩展 {name} 没有登记") });
        };
        self.open_entry(entry).map_err(|refused| Problem {
            ext: name.into(),
            missing: refused == Refused::Missing,
            why: match refused {
                Refused::Missing => format!("需要扩展 {name}，本机没有安装"),
                Refused::Invalid(why) => format!("扩展 {name} 不可用：{why}"),
            },
        })
    }

    fn open_entry(&self, entry: &Entry) -> Result<Ext, Refused> {
        let file = verify::open(&self.place, entry)?;
        let manifest = self.manifest(&file).map_err(Refused::Invalid)?;
        manifest.check_interface().map_err(Refused::Invalid)?;
        let (env, drop) = self.env(&entry.name);
        Ok(Ext { manifest, entry: entry.clone(), file, env, drop })
    }

    /// 清单按文件哈希缓存；缓存读不懂时重新向扩展要。
    fn manifest(&self, file: &Verified) -> Result<Manifest, String> {
        let cache = self.place.cache.as_ref().map(|d| d.join(format!("manifest-{}.json", file.sha256)));
        if let Some(found) = cache.as_ref().and_then(|p| std::fs::read(p).ok()).and_then(|b| Manifest::parse(&b, &file.name).ok()) {
            return Ok(found);
        }
        let mut command = exec::command(file)?;
        command.arg("--hb-manifest").env_clear();
        if let Some(path) = std::env::var_os("PATH") {
            command.env("PATH", path);
        }
        let out = exec::capture(command, None, manifest::TIMEOUT, manifest::MAX_SIZE).map_err(|e| format!("读取清单{e}"))?;
        if !out.status.success() {
            return Err(format!("读取清单失败（{}）", exec::describe(out.status)));
        }
        let found = Manifest::parse(&out.stdout, &file.name)?;
        if let Some(path) = cache {
            let _ = verify::write_private(&path, &out.stdout);
        }
        Ok(found)
    }

    fn env(&self, name: &str) -> (Vec<(&'static str, OsString)>, Vec<&'static str>) {
        let mut env: Vec<(&'static str, OsString)> = vec![
            (vars::INTERFACE, INTERFACE.to_string().into()),
            (vars::NAME, name.into()),
            (vars::NODE, self.node().into()),
            (vars::HF_BIN, self_path().into()),
            (vars::CORE_VERSION, crate::VERSION.into()),
        ];
        let mut drop = vec![vars::RESULT];
        if util::verbose() {
            env.push((vars::VERBOSE, "1".into()));
        } else {
            drop.push(vars::VERBOSE);
        }
        let mut added: Vec<String> = env.iter().map(|(k, _)| k.to_string()).chain([vars::RESULT.to_string()]).collect();
        let before = hf_ext_sdk::env::added_by_core(std::env::var_os(vars::SET));
        if self.borrowed {
            drop.extend([vars::CONFIG_DIR, vars::STATE_DIR]);
        } else {
            for (key, dir) in [(vars::CONFIG_DIR, &self.config_dir), (vars::STATE_DIR, &self.state_dir)] {
                // 用户自己设置的目录不算核心加的；上一层核心加的继续记着。
                if std::env::var_os(key).is_none_or(|v| v.is_empty()) || before.iter().any(|b| b == key) {
                    added.push(key.to_string());
                }
                env.push((key, std::path::absolute(dir).unwrap_or_else(|_| dir.clone()).into()));
            }
        }
        env.push((vars::SET, added.join(",").into()));
        (env, drop)
    }

    /// 全部可用的扩展，以及登记了却不可用的（只有本机应当安装时才算）。
    pub fn all(&self) -> (Vec<Ext>, Vec<Problem>) {
        let (mut good, mut bad) = (Vec::new(), Vec::new());
        let mut wanted = None;
        for entry in self.entries() {
            match self.open(&entry.name) {
                Ok(ext) => good.push(ext),
                Err(p) if p.missing && !self.wanted_here(entry, &mut wanted) => {}
                Err(p) => bad.push(p),
            }
        }
        (good, bad)
    }

    /// 本机是否应当安装；角色只在需要时解析一次。
    fn wanted_here(&self, entry: &Entry, memo: &mut Option<(bool, Vec<String>)>) -> bool {
        let (controller, roles) = memo.get_or_insert_with(|| {
            let node = config::load_node();
            (node.controller, node_roles(&node.name))
        });
        entry.wanted(*controller, roles)
    }
}

/// 一台设备生效的角色；读不出声明时为空。
pub fn node_roles(name: &str) -> Vec<String> {
    let read = || crate::roles::load_declared(&config::load_fleet().ok()?).ok()?.0.into_iter().find(|d| d.name == name).map(|d| d.effective);
    config::quietly(read).unwrap_or_default()
}

/// 扩展不能使用的原因。
#[derive(Clone, Debug)]
pub struct Problem {
    pub ext: String,
    /// 只是没有安装（而不是装错或版本不符）。
    pub missing: bool,
    pub why: String,
}

impl Ext {
    pub fn name(&self) -> &str {
        &self.entry.name
    }

    /// 启动扩展的命令，已设好核心约定的环境变量。
    pub fn command(&self) -> Result<Command, String> {
        let mut c = exec::command(&self.file).map_err(|e| format!("扩展 {} 不可用：{e}", self.name()))?;
        for key in &self.drop {
            c.env_remove(key);
        }
        c.envs(self.env.iter().map(|(k, v)| (*k, v)));
        Ok(c)
    }

    /// 替换当前进程；只有失败时才返回。
    fn exec(&self, args: &[OsString]) -> String {
        match self.command() {
            Ok(mut c) => format!("扩展 {} 无法启动：{}", self.name(), c.args(args).exec()),
            Err(e) => e,
        }
    }

    /// 一问一答。
    pub fn ask(&self, point: &str, input: &Value, timeout: Duration) -> Result<Value, String> {
        let fail = |why: String| format!("扩展 {} 的 {point} 失败：{why}", self.name());
        let mut c = self.command()?;
        c.args(["hook", point]);
        let out = exec::capture(c, Some(input.to_string().as_bytes()), timeout, 32 << 20).map_err(|e| fail(e.to_string()))?;
        if !out.status.success() {
            let why = exec::last_line(&out.stderr);
            return Err(fail(if why.is_empty() { exec::describe(out.status) } else { why }));
        }
        match serde_json::from_slice::<Value>(&out.stdout) {
            // 扩展明确拒绝：原因原样给用户看，不加“失败”的前缀。
            Ok(v) if v["error"].as_str().is_some_and(|e| !e.is_empty()) => Err(v["error"].as_str().unwrap_or("").to_string()),
            Ok(v) if v.is_object() => Ok(v),
            // 不带出内容：输出里可能有机密。
            _ => Err(fail("输出不是 JSON 对象".into())),
        }
    }
}

/// 各扩展点的时限。
pub fn limit(point: &str) -> Duration {
    Duration::from_secs(match point {
        "launch-env" | "role-preflight" => 60,
        "role-check" | "subscription" => 120,
        "patrol" => 300,
        "inventory" => 30,
        "skill" => 5,
        _ => 10,
    })
}

/// 向实现了某个扩展点的全部扩展提问；本机应装而不可用的扩展也作为失败列出。
/// 没有登记时返回空表。结果按扩展名排序。
pub fn ask_all(point: &str, input: impl Fn(&Ext) -> Value + Sync) -> Vec<(String, Result<Value, String>)> {
    let set = match Set::load() {
        Ok(set) => set,
        // 舰队配置读不了时调用方自己会报错。
        Err(_) => return Vec::new(),
    };
    if set.is_empty() {
        return Vec::new();
    }
    let (exts, bad) = set.all();
    let mut out: Vec<(String, Result<Value, String>)> = bad.into_iter().map(|p| (p.ext, Err(p.why))).collect();
    std::thread::scope(|scope| {
        let input = &input;
        let running: Vec<_> = exts.iter().filter(|e| e.manifest.has_hook(point)).map(|e| (e.name().to_string(), scope.spawn(move || e.ask(point, &input(e), limit(point))))).collect();
        for (name, thread) in running {
            out.push((name, thread.join().unwrap_or_else(|_| Err("内部错误".into()))));
        }
    });
    out.sort_by(|a, b| a.0.cmp(&b.0));
    out
}

// ---- 顶层命令与 agent ----

/// 有没有扩展登记这个顶层命令（两个扩展都登记时也算，由 `command` 报错）。
/// 舰队配置有 ext 字样却读不了时返回原因。
pub fn claims_command(word: &str) -> Result<bool, String> {
    if !hf_ext_sdk::valid_item_name(word) {
        return Ok(false);
    }
    let set = Set::load()?;
    Ok(set.owner("命令", word, |e| &e.commands).map_or(true, |o| o.is_some()))
}

/// 清单里是否真的有登记的这一项。
fn provided(ext: &Ext, what: &str, word: &str, there: bool) -> Result<(), String> {
    if there { Ok(()) } else { Err(format!("扩展 {} 不可用：登记了{what} {word}，但安装的版本 {} 没有提供", ext.name(), ext.manifest.version)) }
}

/// 执行扩展的顶层命令。
pub fn command(word: &str, args: &[OsString]) -> i32 {
    let run = || -> Result<String, String> {
        let set = Set::load()?;
        let entry = set.owner("命令", word, |e| &e.commands)?.ok_or_else(|| format!("没有命令 {word}"))?;
        let ext = set.open(&entry.name).map_err(|p| p.why)?;
        provided(&ext, "命令", word, ext.manifest.commands.iter().any(|c| c.name == word))?;
        let mut all: Vec<OsString> = vec![word.into()];
        all.extend_from_slice(args);
        Ok(ext.exec(&all))
    };
    eprintln!("hb: {}", run().unwrap_or_else(|e| e));
    1
}

/// 有扩展登记接管这个 agent 时执行它；没有时返回 None，按 `hb launch` 启动。
/// 扩展不可用时报错，不改用原生账号。
pub fn agent(agent: &str, args: &[OsString]) -> Option<i32> {
    // 舰队配置读不了时 `hb launch` 会报出同样的错误并退出，不会启动原生账号。
    let set = Set::load().ok()?;
    let run = || -> Result<Option<String>, String> {
        let Some(entry) = set.owner("agent", agent, |e| &e.agents)? else { return Ok(None) };
        let ext = set.open(&entry.name).map_err(|p| p.why)?;
        provided(&ext, "agent", agent, ext.manifest.agents.iter().any(|a| a == agent))?;
        let mut all: Vec<OsString> = vec!["agent".into(), agent.into()];
        all.extend_from_slice(args);
        Ok(Some(ext.exec(&all)))
    };
    match run() {
        Ok(None) => None,
        Ok(Some(e)) => {
            eprintln!("hb {agent}：{e}");
            Some(1)
        }
        Err(e) => {
            eprintln!("hb {agent}：{e}。要使用原生账号，请运行 hb launch {agent}");
            Some(1)
        }
    }
}

/// `hb --help` 里追加的扩展命令：（名字, 说明）。
pub fn listed_commands() -> Vec<(String, String)> {
    let Ok(set) = Set::load() else { return Vec::new() };
    let mut out = Vec::new();
    for entry in set.entries() {
        let Ok(ext) = set.open(&entry.name) else { continue };
        for c in &ext.manifest.commands {
            let mine = set.owner("命令", &c.name, |e| &e.commands).is_ok_and(|o| o.is_some_and(|o| o.name == entry.name));
            if mine && !c.help.is_empty() && !crate::toplevel::COMMANDS.contains(&c.name.as_str()) {
                out.push((c.name.clone(), c.help.clone()));
            }
        }
    }
    out
}

/// 接管 agent 的扩展给 `hb claude` 这类入口的说明：（名字, 说明）；没有扩展接管的不在其中。
pub fn agent_help() -> Vec<(String, String)> {
    let Ok(set) = Set::load() else { return Vec::new() };
    let mut out = Vec::new();
    for entry in set.entries() {
        let Ok(ext) = set.open(&entry.name) else { continue };
        let mine = |agent: &str| set.owner("agent", agent, |e| &e.agents).is_ok_and(|o| o.is_some_and(|o| o.name == entry.name));
        out.extend(ext.manifest.agent_help.iter().filter(|(agent, _)| mine(agent)).map(|(a, h)| (a.clone(), h.replace('\n', " "))));
    }
    out
}

/// 启动 agent 前删除核心为扩展加的环境变量，不让它们留在长期会话里。
pub fn clean_env() {
    for name in hf_ext_sdk::env::added_by_core(std::env::var_os(vars::SET)) {
        // SAFETY: 只在 hb launch 的单线程启动阶段调用。
        unsafe { std::env::remove_var(name) };
    }
}

/// 扩展给出的启动内容。
#[derive(Default)]
pub struct Launch {
    pub args: Vec<String>,
    /// 值为 None 表示删除这个变量。
    pub env: Vec<(String, Option<String>)>,
    /// agent 运行期间由核心从本机端口转到固定地址：（写入哪个环境变量, 目标）。
    pub forwards: Vec<(String, std::net::SocketAddr)>,
    /// 不影响启动的说明，逐行打印到标准错误。
    pub notes: Vec<String>,
}

/// 用 `--relay-site` 启动或恢复 agent 时，由登记接管这个 agent 的扩展给出参数与环境变量。
/// 没有扩展接管、扩展不可用或拒绝时都报错，不回退到原生账号。
pub fn launch_env(agent: &str, node: &str, site: &str, args: &[String], check: bool) -> Result<Launch, String> {
    let set = Set::load()?;
    let entry = set.owner("agent", agent, |e| &e.agents)?.ok_or_else(|| format!("没有扩展接管 {agent}，不能使用 --relay-site {site}；要使用原生账号，请去掉这个参数"))?;
    let ext = set.open(&entry.name).map_err(|p| p.why)?;
    provided(&ext, "agent", agent, ext.manifest.has_hook("launch-env"))?;
    // 恢复前的核对在新 shell 出现提示符之前运行，不能久等。
    let timeout = if check { Duration::from_secs(10) } else { limit("launch-env") };
    let out = ext.ask("launch-env", &json!({"agent": agent, "node": node, "site": site, "args": args, "check": check}), timeout)?;
    if check {
        return Ok(Launch::default());
    }
    let parse = || -> Option<Launch> {
        let list = |v: &Value| v.as_array()?.iter().map(|v| v.as_str().map(str::to_string)).collect::<Option<Vec<String>>>();
        let name = |v: &str| (!v.is_empty() && !v.contains(['=', '\0'])).then(|| v.to_string());
        let mut found = Launch { args: list(&out["args"])?, notes: list(&out["notes"]).unwrap_or_default(), ..Default::default() };
        for (key, value) in out["env"].as_object().into_iter().flatten() {
            let value = match value {
                Value::Null => None,
                Value::String(v) if !v.contains('\0') => Some(v.clone()),
                _ => return None,
            };
            found.env.push((name(key)?, value));
        }
        for item in out["forwards"].as_array().into_iter().flatten() {
            found.forwards.push((name(item["env"].as_str()?)?, item["to"].as_str()?.parse().ok()?));
        }
        Some(found)
    };
    parse().ok_or_else(|| format!("扩展 {} 的 launch-env 输出格式不符", ext.name()))
}

// ---- 设备端命令 ----

/// `hb internal --has <名字>`（内置表未命中时）：0 可用，1 没有扩展登记，4 登记了但不可用。
pub fn internal_has(name: &str) -> i32 {
    let run = || -> Result<i32, String> {
        // 舰队配置读不了时不能断言“没有登记”，按不可用处理。
        let set = Set::load()?;
        let Some(entry) = set.owner("设备端命令", name, |e| &e.internal)? else { return Ok(1) };
        let ext = set.open(&entry.name).map_err(|p| p.why)?;
        provided(&ext, "设备端命令", name, ext.manifest.internal.iter().any(|n| n == name))?;
        Ok(0)
    };
    run().unwrap_or_else(|why| {
        // 部署脚本据此中止，把原因留给用户看。
        eprintln!("hb internal：{why}");
        HAS_UNAVAILABLE
    })
}

/// 执行扩展的设备端命令；没有扩展登记时返回 None。
pub fn internal(name: &str, args: &[String]) -> Option<i32> {
    let refuse = |ext: &str, why: &str| {
        eprintln!("hb internal：{why}");
        eprintln!("{UNAVAILABLE_MARK} {ext}");
        Some(UNAVAILABLE_CODE)
    };
    let set = match Set::load() {
        Ok(set) => set,
        Err(e) => return refuse("?", &e),
    };
    let entry = match set.owner("设备端命令", name, |e| &e.internal) {
        Ok(entry) => entry?,
        Err(e) => return refuse("?", &e),
    };
    let ext = match set.open(&entry.name) {
        Ok(ext) => ext,
        Err(p) => return refuse(&p.ext, &p.why),
    };
    if let Err(e) = provided(&ext, "设备端命令", name, ext.manifest.internal.iter().any(|n| n == name)) {
        return refuse(ext.name(), &e);
    }
    let mut all: Vec<OsString> = vec!["internal".into(), name.into()];
    all.extend(args.iter().map(OsString::from));
    let why = ext.exec(&all);
    refuse(ext.name(), &why)
}

/// 控制端按自己的登记判断一个设备端命令属于哪个扩展，并给出要依次尝试的名字（新名字在前，旧名字在后）。
/// 本机没装这个扩展时不知道旧名字，只试新名字。
pub fn internal_owner(name: &str) -> Option<(String, Vec<String>)> {
    let set = Set::load().ok()?;
    let entry = set.owner("设备端命令", name, |e| &e.internal).ok()??;
    let mut names = vec![name.to_string()];
    if let Ok(ext) = set.open(&entry.name) {
        names.extend(ext.manifest.internal_aliases.get(name).into_iter().flatten().cloned());
    }
    Some((entry.name.clone(), names))
}

/// 部署脚本开关端口时用的变量（见 deploy/firewall/firewall.sh），写成 shell 的变量赋值，非空时以空格结尾。
/// `role` 是正在部署的角色，这时可能还没写进配置。没有扩展登记 firewall 时为空。
pub fn firewall_vars(device: &str, role: &str) -> String {
    let Some((ext, names)) = internal_owner("firewall") else { return String::new() };
    let mut roles = node_roles(device);
    roles.push(role.to_string());
    let controller = roles.iter().any(|r| r == "controller");
    let required = Set::load().is_ok_and(|s| s.registry.entries.get(&ext).is_some_and(|e| e.wanted(controller, &roles)));
    let names = crate::work::shell_quote(&names.join(" "));
    format!("HF_FIREWALL_NAMES={names} HF_FIREWALL_EXT={ext} {}", if required { "HF_FIREWALL_REQUIRED=1 " } else { "" })
}

/// 在设备上执行扩展的设备端命令的脚本：依次试各个名字，都没有或不可用时打印标记并以 96 退出。
/// 设备回答 1（没登记）和 4（登记了但不可用）对控制端来说是同一回事：缺这个扩展，装 hb 解决不了。
pub fn device_script(ext: &str, names: &[String], args: &[String], sudo: bool) -> String {
    let quoted: String = args.iter().map(|a| format!(" {}", crate::work::shell_quote(a))).collect();
    let prefix = if sudo { "sudo -n " } else { "" };
    let mut tries = String::new();
    for name in names {
        tries += &format!("if \"$h\" internal --has {name} >/dev/null 2>&1; then exec {prefix}\"$h\" internal {name}{quoted}; fi\n");
    }
    format!(
        "{find}h=$(hf_find hb); if [ -z \"$h\" ]; then echo {missing} >&2; exit {code}; fi\n{tries}echo '{UNAVAILABLE_MARK} {ext}' >&2; exit {UNAVAILABLE_CODE}\n",
        find = crate::provision::FIND,
        missing = crate::internal::MISSING_MARK,
        code = crate::internal::MISSING_CODE,
    )
}

/// 远程执行的结果是否表示“设备缺扩展”；返回给用户看的说明。
pub fn device_problem(device: &str, code: i32, stderr: &str) -> Option<String> {
    if code != UNAVAILABLE_CODE {
        return None;
    }
    let ext = stderr.lines().find_map(|l| l.trim().strip_prefix(UNAVAILABLE_MARK))?.trim();
    Some(format!("设备 {device} 需要扩展 {ext}"))
}

// ---- 角色处理器与部署包 ----

/// 拆开 `ext:<扩展>/<处理器>`。
pub fn split_handler(text: &str) -> Option<(&str, &str)> {
    let (ext, handler) = text.strip_prefix("ext:")?.split_once('/')?;
    (hf_ext_sdk::valid_ext_name(ext) && hf_ext_sdk::valid_item_name(handler)).then_some((ext, handler))
}

/// 扩展的处理器支不支持某个动作；扩展不可用时返回原因。
pub fn handler_supports(handler: &str, install: bool) -> Result<bool, Problem> {
    let (ext, name) = split_handler(handler).ok_or_else(|| Problem { ext: String::new(), missing: false, why: format!("处理器 {handler} 的写法无效") })?;
    let set = Set::load().map_err(|why| Problem { ext: ext.into(), missing: false, why })?;
    let opened = set.open(ext)?;
    let found = opened.manifest.handlers.iter().find(|h| h.name == name);
    let found = found.ok_or_else(|| Problem { ext: ext.into(), missing: false, why: format!("扩展 {ext} 没有处理器 {name}") })?;
    Ok(if install { found.install } else { found.remove })
}

/// 执行扩展的角色处理器，终端直通。Ok(false) 表示失败，原因已由扩展打印。
pub fn run_handler(handler: &str, install: bool, device: &str, component: &str) -> Result<bool, String> {
    let action = if install { "install" } else { "remove" };
    if !handler_supports(handler, install).map_err(|p| p.why)? {
        return Err(format!("{handler} 不支持{}", if install { "安装" } else { "卸载" }));
    }
    let (ext, name) = split_handler(handler).unwrap();
    let ext = Set::load()?.open(ext).map_err(|p| p.why)?;
    let dir = util::TempDir::new().map_err(|e| util::os_error(&e, None))?;
    let result = dir.0.join("result.json");
    let mut c = ext.command()?;
    c.args(["role", action, name, "--device", device, "--component", component]).env(vars::RESULT, &result);
    let status = c.status().map_err(|e| format!("扩展 {} 无法启动：{e}", ext.name()))?;
    if status.success() {
        return Ok(true);
    }
    let why = std::fs::read(&result).ok().and_then(|b| serde_json::from_slice::<Value>(&b).ok()).and_then(|v| v["error"].as_str().map(str::to_string));
    match why {
        Some(why) if why.is_empty() => Ok(false),
        why => Err(why.unwrap_or_else(|| format!("{handler} 失败（{}）", exec::describe(status)))),
    }
}

/// 声明了某个部署包的扩展给出的内容；没有扩展声明时返回 None。
pub fn bundle(name: &str) -> Option<Result<Vec<bundle::Entry>, String>> {
    let set = Set::load().ok()?;
    if set.is_empty() {
        return None;
    }
    let (exts, bad) = set.all();
    let owners: Vec<&Ext> = exts.iter().filter(|e| e.manifest.bundles.iter().any(|b| b == name)).collect();
    match owners.as_slice() {
        // 不知道缺的扩展里有没有这个包，把原因带出来，便于判断。
        [] => (!bad.is_empty()).then(|| Err(format!("找不到部署文件 {name}；{}", bad.iter().map(|p| p.why.as_str()).collect::<Vec<_>>().join("；")))),
        [one] => Some(read_bundle(one, name)),
        many => Some(Err(format!("部署包 {name} 由多个扩展声明：{}", many.iter().map(|e| e.name()).collect::<Vec<_>>().join("、")))),
    }
}

fn read_bundle(ext: &Ext, name: &str) -> Result<Vec<bundle::Entry>, String> {
    let fail = |why: String| format!("扩展 {} 的部署包 {name} 不可用：{why}", ext.name());
    let mut c = ext.command()?;
    c.args(["bundle", name]);
    let out = exec::capture(c, None, Duration::from_secs(60), bundle::MAX_SIZE).map_err(|e| fail(e.to_string()))?;
    if !out.status.success() {
        let why = exec::last_line(&out.stderr);
        return Err(fail(if why.is_empty() { exec::describe(out.status) } else { why }));
    }
    bundle::read(name, &out.stdout).map_err(fail)
}

// ---- 配置 ----

/// 登记里声明的节点字段，核心不再报“未知字段”。
pub fn node_fields(raw: &Map<String, Value>) -> Vec<String> {
    Registry::parse(raw.get("ext")).entries.into_values().flat_map(|e| e.node_fields).collect()
}

/// 设备改名时要一并修改的配置路径。
pub fn node_refs(raw: &Map<String, Value>) -> Vec<Vec<String>> {
    let mut out: Vec<Vec<String>> = Registry::parse(raw.get("ext")).entries.into_values().flat_map(|e| e.node_refs).map(|p| p.split('.').map(str::to_string).collect()).collect();
    out.sort();
    out.dedup();
    out
}

/// 按节点存放的机密段。
pub fn node_secrets(raw: &Map<String, Value>) -> Vec<String> {
    let mut out: Vec<String> = Registry::parse(raw.get("ext")).entries.into_values().flat_map(|e| e.node_secrets).collect();
    out.sort();
    out.dedup();
    out
}

/// 写入舰队配置之前让扩展核对整份配置。返回错误；没装的扩展跳过并在标准错误提示一行。
/// 用要写入的配置里的登记，这样新登记与它要求的配置可以一次写入。
pub fn config_check(raw: &Map<String, Value>) -> Result<(), String> {
    let registry = Registry::parse(raw.get("ext"));
    if registry.entries.is_empty() {
        return Ok(());
    }
    let at = locus();
    let set = Set { place: at.place, registry, config_dir: at.config_dir, state_dir: at.state_dir, borrowed: at.borrowed, hosts: Vec::new() };
    let mut errors = Vec::new();
    for entry in set.entries() {
        let ext = match set.open(&entry.name) {
            Ok(ext) => ext,
            Err(p) if p.missing => {
                eprintln!("hb: 扩展 {} 本机没有安装，跳过它对配置的核对", p.ext);
                continue;
            }
            // 装着却不能用（例如哈希不在新登记里）：没有核对过的配置不写入。
            Err(p) => return Err(format!("{}，无法核对配置", p.why)),
        };
        if !ext.manifest.has_hook("config-check") {
            continue;
        }
        let out = ext.ask("config-check", &json!({"fleet": raw}), limit("config-check"))?;
        errors.extend(out["errors"].as_array().into_iter().flatten().filter_map(Value::as_str).map(str::to_string));
    }
    if errors.is_empty() { Ok(()) } else { Err(errors.join("；")) }
}

/// 命令树加上扩展登记的命令，供核对角色目录里的命令归属。
/// 本机没装的扩展不知道有哪些子命令，目录里写的照单接受。
pub fn extend_commands(
    mut tree: std::collections::HashMap<String, std::collections::BTreeSet<String>>,
    catalog: &crate::role_catalog::Catalog,
) -> std::collections::HashMap<String, std::collections::BTreeSet<String>> {
    let Ok(set) = Set::load() else { return tree };
    for entry in set.entries() {
        let manifest = set.open(&entry.name).ok().map(|e| e.manifest);
        for name in &entry.commands {
            if tree.contains_key(name) {
                continue;
            }
            let subs = match &manifest {
                Some(m) => m.commands.iter().filter(|c| c.name == *name).flat_map(|c| c.subcommands.iter().cloned()).collect(),
                None => {
                    let used = catalog.roles.iter().flat_map(|r| &r.commands).chain(&catalog.shared);
                    used.filter_map(|t| t.split_once(' ').filter(|(head, _)| head == name)).map(|(_, tail)| tail.to_string()).collect()
                }
            };
            tree.insert(name.clone(), subs);
        }
    }
    tree
}

// ---- 订阅节点 ----

/// 由扩展提供自建节点时执行一次订阅操作；没有扩展声明这个扩展点时返回 None，走内置实现。
pub fn subscription(input: Value) -> Option<Result<String, String>> {
    let set = Set::load().ok()?;
    if set.is_empty() {
        return None;
    }
    let (exts, _) = set.all();
    let owners: Vec<&Ext> = exts.iter().filter(|e| e.manifest.has_hook("subscription")).collect();
    match owners.as_slice() {
        [] => None,
        [one] => Some(one.ask("subscription", &input, limit("subscription")).and_then(|out| out["text"].as_str().map(str::to_string).ok_or_else(|| format!("扩展 {} 的 subscription 没有返回文字", one.name())))),
        many => Some(Err(format!("多个扩展都提供订阅节点：{}", many.iter().map(|e| e.name()).collect::<Vec<_>>().join("、")))),
    }
}

// ---- 角色核对、巡检与盘点 ----

/// 扩展给出的核对项；格式不符或不在 allowed 里的设备的项丢弃。
fn findings_of(ext: &str, value: &Value, allowed: &dyn Fn(&str) -> bool) -> Vec<Finding> {
    let mut out = Vec::new();
    for row in value["findings"].as_array().into_iter().flatten() {
        let text = |k: &str| row[k].as_str().unwrap_or("");
        let (device, state, level) = (text("device"), text("state"), text("level"));
        if !allowed(device) || !["ok", "drift", "missing", "unknown", "blocked"].contains(&state) || !["", "auto", "confirm", "manual", "audit"].contains(&level) {
            continue;
        }
        let mut item = Finding::new(device, text("role"), text("check"), state, text("detail"), level, text("step"));
        let init = &row["init"];
        if let Some(id) = init["id"].as_str().filter(|id| hf_ext_sdk::valid_item_name(id)) {
            let label = init["label"].as_str().filter(|l| !l.is_empty()).unwrap_or(id);
            item.init = Some(crate::roles::InitStep::extension(&format!("ext:{ext}/{id}"), label, init["level"].as_str().unwrap_or("")));
        }
        let excess = &row["excess"];
        if excess.is_object() {
            let text = |k: &str| excess[k].as_str().unwrap_or("").to_string();
            item.excess = Some(crate::roles::Excess { risk: text("risk"), handling: text("handling"), impact: text("impact"), action: text("action") });
        }
        out.push(item);
    }
    out
}

/// 角色核对里扩展的部分：扩展自己的核对项、本机没装而无法核对的组件、扩展失败的说明。
/// probes 是核心已经取得的探测结果，随设备一起交给扩展，扩展不必再连一次。
pub fn role_findings(devices: &[&crate::roles::Device], names: Option<&[String]>, live: bool, local: &str, probes: &Map<String, Value>) -> Vec<Finding> {
    let Ok(set) = Set::load() else { return Vec::new() };
    if set.is_empty() {
        return Vec::new();
    }
    let mut out = Vec::new();
    // 角色的组件由扩展处理、而本机没有这个扩展时，不能当作核对通过。
    if let Ok(catalog) = crate::role_catalog::load_lenient() {
        for device in devices {
            let mut seen: Vec<(&str, &str)> = Vec::new();
            for role in device.effective.iter().filter_map(|r| catalog.role(r)) {
                for component in role.components.iter().filter_map(|c| catalog.component(c)) {
                    let Some((ext, _)) = split_handler(&component.handler) else { continue };
                    if seen.contains(&(role.name.as_str(), ext)) {
                        continue;
                    }
                    seen.push((role.name.as_str(), ext));
                    if let Err(p) = set.open(ext) {
                        let why = if p.missing { format!("扩展 {ext} 本机没有安装，未核对") } else { format!("{}，未核对", p.why) };
                        out.push(Finding::new(&device.name, &role.name, &format!("ext:{ext}"), "unknown", &why, "", ""));
                    }
                }
            }
        }
    }
    let list: Vec<Value> =
        devices.iter().map(|d| json!({"name": d.name, "kind": d.kind, "form": d.form, "roles": d.effective, "probe": probes.get(&d.name)})).collect();
    let input = json!({"devices": list, "names": names, "live": live});
    let place = names.filter(|n| n.len() == 1).map(|n| n[0].as_str()).unwrap_or(local);
    for (name, answer) in ask_all("role-check", |_| input.clone()) {
        match answer {
            Ok(v) => out.extend(findings_of(&name, &v, &|d| devices.iter().any(|x| x.name == d))),
            Err(e) => out.push(failed(place, &name, &e)),
        }
    }
    out
}

/// 扩展失败时加的说明条目。
fn failed(device: &str, ext: &str, why: &str) -> Finding {
    Finding::new(device, "-", &format!("ext:{ext}"), "unknown", why, "", "")
}

/// 执行角色变更之前询问扩展，返回阻止执行的原因；问不到也算阻止。
pub fn role_preflight(stage: &str, catalog: &crate::role_catalog::Catalog, plan: &crate::roles::ChangePlan) -> Vec<String> {
    let steps: Vec<Value> = crate::role_apply::steps(catalog, plan)
        .0
        .iter()
        .map(|(action, component)| json!({"action": action, "handler": catalog.component(component).map(|c| c.handler.as_str()), "component": component}))
        .collect();
    let input = json!({"stage": stage, "device": plan.device, "before": plan.before, "after": plan.after, "steps": steps});
    let mut out = Vec::new();
    for (_, answer) in ask_all("role-preflight", |_| input.clone()) {
        match answer {
            Ok(v) => out.extend(v["blockers"].as_array().into_iter().flatten().filter_map(Value::as_str).map(str::to_string)),
            Err(e) => out.push(e),
        }
    }
    out
}

/// 有没有登记任何扩展。
pub fn registered() -> bool {
    Set::load().is_ok_and(|s| !s.is_empty())
}

/// 扩展的巡检结果。
pub struct Patrol {
    pub findings: Vec<Finding>,
    alerts: Vec<Value>,
    maintained: Vec<String>,
    /// 扩展要写进快照的其他键。
    state: Map<String, Value>,
    /// 日志里的计数：（名称, 告警数, 已维护数）。
    counts: Vec<(String, usize, usize)>,
}

impl Patrol {
    /// 日志里追加的一段，没有告警和维护时为空。
    pub fn note(&self) -> String {
        let part = |name: &str, what: &str, n: usize| if n > 0 { format!("，{name}{what} {n} 项") } else { String::new() };
        self.counts.iter().map(|(name, alerts, kept)| part(name, "告警", *alerts) + &part(name, "自动维护", *kept)).collect()
    }

    pub fn alerted(&self) -> bool {
        !self.alerts.is_empty()
    }

    /// 告警与维护记录写进巡检快照。
    pub fn store(self, result: &mut Map<String, Value>) {
        for (key, value) in self.state {
            // 不覆盖核心自己的键。
            result.entry(key).or_insert(value);
        }
        result.insert("alerts".into(), Value::Array(self.alerts));
        result.insert("maintained".into(), json!(self.maintained));
    }
}

/// 只读巡检。没有登记扩展时返回 None，快照的内容不变。
pub fn patrol(cached: bool, names: &[String]) -> Option<Patrol> {
    if !registered() {
        return None;
    }
    let local = config::load_node().name;
    let mut out = Patrol { findings: Vec::new(), alerts: Vec::new(), maintained: Vec::new(), state: Map::new(), counts: Vec::new() };
    for (name, answer) in ask_all("patrol", |ext| json!({"items": ext.manifest.patrol, "live": true, "cached": cached})) {
        let v = match answer {
            Ok(v) => v,
            Err(e) => {
                out.findings.push(failed(&local, &name, &e));
                continue;
            }
        };
        out.findings.extend(findings_of(&name, &v, &|d| d == local || names.iter().any(|n| n == d)));
        let before = (out.alerts.len(), out.maintained.len());
        for row in v["alerts"].as_array().into_iter().flatten() {
            let text = |k: &str| row[k].as_str().unwrap_or("");
            if !text("title").is_empty() {
                let level = if ["error", "warn", "info"].contains(&text("level")) { text("level") } else { "warn" };
                let source = if text("source").is_empty() { name.as_str() } else { text("source") };
                out.alerts.push(json!({"level": level, "source": source, "title": text("title"), "detail": text("detail"), "step": text("step"), "tab": text("tab")}));
            }
        }
        out.maintained.extend(v["maintained"].as_array().into_iter().flatten().filter_map(Value::as_str).map(str::to_string));
        out.state.extend(v["state"].as_object().cloned().unwrap_or_default());
        let title = v["title"].as_str().filter(|t| !t.is_empty()).map(|t| format!("{t} ")).unwrap_or_else(|| "扩展".into());
        out.counts.push((title, out.alerts.len() - before.0, out.maintained.len() - before.1));
    }
    Some(out)
}

/// 一台设备的残留盘点里扩展的部分。
#[derive(Default)]
pub struct Inventory {
    /// 在用的资源模式，不算残留。
    pub protected: Vec<String>,
    /// 扩展发现的资源，与内置扫描的结果一起分类。
    pub inventory: Vec<String>,
    /// 扩展失败的说明。
    pub problems: Vec<String>,
}

pub fn inventory(device: &str, roles: &[String]) -> Inventory {
    let mut out = Inventory::default();
    for (_, answer) in ask_all("inventory", |_| json!({"device": device, "roles": roles})) {
        match answer {
            Ok(v) => {
                let list = |k: &str| -> Vec<String> { v[k].as_array().into_iter().flatten().filter_map(Value::as_str).filter(|r| crate::role_catalog::valid_resource(r)).map(str::to_string).collect() };
                out.protected.extend(list("protected"));
                out.inventory.extend(list("inventory"));
            }
            Err(e) => out.problems.push(e),
        }
    }
    out
}

/// 技能手册里扩展的部分。
#[derive(Default)]
pub struct Skill {
    /// 手册描述里补充的领域与触发词。
    pub topics: Vec<String>,
    /// 各领域入口的表格行。
    pub rows: Vec<String>,
    /// 需先征得同意的操作。
    pub rules: Vec<String>,
    /// 命令速查的行，写法与内置命令相同。
    pub commands: Vec<String>,
}

/// 失败时在标准错误说明，手册照常生成。
pub fn skill() -> Skill {
    let mut out = Skill::default();
    for (name, answer) in ask_all("skill", |_| json!({})) {
        match answer {
            Ok(v) => {
                let list = |k: &str| -> Vec<String> { v[k].as_array().into_iter().flatten().filter_map(Value::as_str).map(|t| t.trim().replace('\n', " ")).filter(|t| !t.is_empty()).collect() };
                out.topics.extend(list("topics"));
                out.rows.extend(list("rows"));
                out.rules.extend(list("rules").into_iter().map(|r| if r.starts_with("- ") { r } else { format!("- {r}") }));
                out.commands.extend(skill_commands(&name, &v["commands"]));
            }
            Err(e) => eprintln!("hb: {e}"),
        }
    }
    out
}

/// 只列真正由这个扩展执行的命令。
fn skill_commands(ext: &str, commands: &Value) -> Vec<String> {
    let Ok(set) = Set::load() else { return Vec::new() };
    let text = |v: &Value, k: &str| v[k].as_str().unwrap_or("").replace('\n', " ");
    let mut out = Vec::new();
    for c in commands.as_array().into_iter().flatten() {
        let (name, help) = (text(c, "name"), text(c, "help"));
        let mine = set.owner("命令", &name, |e| &e.commands).is_ok_and(|o| o.is_some_and(|o| o.name == ext));
        if !mine || help.is_empty() || crate::toplevel::COMMANDS.contains(&name.as_str()) {
            continue;
        }
        out.push(format!("- `hb {name}`：{help}"));
        for sub in c["subcommands"].as_array().into_iter().flatten() {
            let (child, help) = (text(sub, "name"), text(sub, "help"));
            if !child.is_empty() && !help.is_empty() {
                out.push(format!("  - `{child}`：{help}"));
            }
        }
    }
    out
}

// ---- 自检 ----

/// `hb doctor` 的扩展部分：（是否正常, 说明）。没有登记也没有扩展文件时为空。
pub fn doctor() -> Vec<(bool, String)> {
    let set = match Set::load() {
        Ok(set) => set,
        Err(e) => return vec![(false, format!("扩展登记读不了，全部扩展停用：{e}"))],
    };
    let mut out: Vec<(bool, String)> = set.registry.problems.iter().map(|p| (false, p.clone())).collect();
    for name in verify::installed(&set.place) {
        if !set.registry.entries.contains_key(&name) {
            out.push((false, format!("扩展文件 hb-x-{name} 没有登记，不会执行")));
        }
    }
    let (exts, bad) = set.all();
    out.extend(bad.into_iter().map(|p| (false, p.why)));
    let mut seen: BTreeMap<(&str, String), Vec<String>> = BTreeMap::new();
    for ext in &exts {
        out.push((true, format!("扩展 {} {}", ext.name(), ext.manifest.version)));
        let m = &ext.manifest;
        let commands: Vec<String> = m.commands.iter().map(|c| c.name.clone()).collect();
        // 登记与清单对不上的项。
        for (what, declared, given) in [("命令", &ext.entry.commands, &commands), ("agent", &ext.entry.agents, &m.agents), ("设备端命令", &ext.entry.internal, &m.internal)] {
            for word in declared.iter().filter(|w| !given.contains(w)) {
                out.push((false, format!("扩展 {}：登记了{what} {word}，但安装的版本没有提供", ext.name())));
            }
            for word in given.iter().filter(|w| !declared.contains(w)) {
                out.push((false, format!("扩展 {}：{what} {word} 没有写进登记，不生效", ext.name())));
            }
        }
        let builtin = |what: &str, word: &str| match what {
            "命令" => crate::toplevel::COMMANDS.contains(&word),
            "设备端命令" => crate::internal::NAMES.contains(&word),
            "页签" => !crate::board::tabs::BUILTIN.resolve(word).is_empty(),
            "部署包" => crate::deploy_bundle::is_builtin(word),
            _ => false,
        };
        let tabs: Vec<String> = m.tabs.iter().map(|t| t.key.clone()).collect();
        // 只写在登记里的名字同样可能与内置的重名。
        let none = Vec::new();
        for (what, words, declared) in [
            ("命令", &commands, &ext.entry.commands),
            ("agent", &m.agents, &ext.entry.agents),
            ("设备端命令", &m.internal, &ext.entry.internal),
            ("页签", &tabs, &none),
            ("部署包", &m.bundles, &none),
        ] {
            for word in words.iter().chain(declared.iter().filter(|w| !words.contains(w))) {
                if builtin(what, word) {
                    out.push((false, format!("扩展 {}：{what} {word} 与内置的重名，用内置的", ext.name())));
                } else {
                    seen.entry((what, word.clone())).or_default().push(ext.name().to_string());
                }
            }
        }
    }
    for ((what, word), names) in seen {
        if names.len() > 1 {
            out.push((false, format!("{what} {word} 由多个扩展声明，都不生效：{}", names.join("、"))));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn root_picks_home_and_owners() {
        let user = |uid| Some(PathBuf::from(format!("/home/u{uid}")));
        let pick = |exe: &str, owner, sudo, has: &[&str]| {
            let r = root_home(Path::new(exe), owner, sudo, Path::new("/root"), user, |d| has.contains(&d.to_str().unwrap()));
            (r.home.to_str().unwrap().to_string(), r.owners)
        };
        // 登录用户自己的 hb：用它所在的家目录，接受该用户的文件。
        assert_eq!(pick("/home/u7/.local/bin/hb", 7, None, &["/home/u7", "/root"]), ("/home/u7".into(), vec![0, 7]));
        // 系统目录里 root 的 hb：即使经 sudo 也不接受登录用户的文件。
        assert_eq!(pick("/usr/local/bin/hb", 0, Some(7), &["/home/u7"]), ("/home/u7".into(), vec![0]));
        // hb 属于另一个用户时，同样不接受 sudo 发起者的文件。
        assert_eq!(pick("/opt/hf", 8, Some(7), &["/home/u7"]), ("/home/u7".into(), vec![0]));
        assert_eq!(pick("/opt/hf", 7, Some(7), &["/home/u7"]), ("/home/u7".into(), vec![0, 7]));
        // 都没有配置时回到 $HOME。
        assert_eq!(pick("/home/u7/.local/bin/hb", 7, Some(7), &[]), ("/root".into(), vec![0]));
    }

    #[test]
    fn handler_names() {
        assert_eq!(split_handler("ext:hello/greeter"), Some(("hello", "greeter")));
        for bad in ["greeter", "ext:hello", "ext:../greeter", "ext:hello/../x", "ext:/x"] {
            assert_eq!(split_handler(bad), None, "{bad}");
        }
    }

    #[test]
    fn device_script_marks_missing_extension() {
        let text = device_script("hello", &["new".into(), "old".into()], &["a b".into()], true);
        assert!(text.contains("--has new") && text.contains("sudo -n \"$h\" internal old 'a b'") && text.contains("echo 'hf-ext-unavailable hello' >&2; exit 96"));
        assert!(text.find("--has new") < text.find("--has old"));
        assert_eq!(device_problem("vps-east", 96, "x\nhf-ext-unavailable hello\n").as_deref(), Some("设备 vps-east 需要扩展 hello"));
        assert_eq!(device_problem("vps-east", 97, "hf-internal-missing"), None);
    }
}
