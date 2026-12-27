//! 扩展一侧看到的环境，以及回调核心的办法。

use std::ffi::OsString;
use std::path::PathBuf;
use std::process::Command;
use std::time::Duration;

use serde_json::{Map, Value};

use crate::exec::{self, Output};
use crate::vars;

/// 核心传入的环境。
#[derive(Clone, Debug, Default)]
pub struct Env {
    pub name: String,
    /// 本机的节点登记名，没有登记时为空。
    pub node: String,
    /// 以 root 运行设备端命令、使用的是登录用户的扩展时为 None。
    pub config_dir: Option<PathBuf>,
    pub state_dir: Option<PathBuf>,
    /// 核心可执行文件。
    pub hf: PathBuf,
    pub core_version: String,
    pub verbose: bool,
    result: Option<PathBuf>,
}

fn path(name: &str) -> Option<PathBuf> {
    std::env::var_os(name).filter(|v| !v.is_empty()).map(PathBuf::from)
}

impl Env {
    pub fn load() -> Env {
        let text = |name: &str| std::env::var(name).unwrap_or_default();
        Env {
            name: text(vars::NAME),
            node: text(vars::NODE),
            config_dir: path(vars::CONFIG_DIR),
            state_dir: path(vars::STATE_DIR),
            hf: path(vars::HF_BIN).unwrap_or_else(|| "hb".into()),
            core_version: text(vars::CORE_VERSION),
            verbose: text(vars::VERBOSE) == "1",
            result: path(vars::RESULT),
        }
    }

    /// 本扩展自己的状态目录：`<状态目录>/ext/<扩展名>`，不存在时建立。
    pub fn own_state(&self) -> std::io::Result<PathBuf> {
        let base = self.state_dir.as_ref().ok_or_else(|| std::io::Error::other("核心没有提供状态目录"))?;
        let dir = base.join("ext").join(&self.name);
        std::fs::create_dir_all(&dir)?;
        Ok(dir)
    }

    /// 定时任务的锁文件。
    pub fn tick_lock(&self, tick: &str) -> Option<PathBuf> {
        Some(self.state_dir.as_ref()?.join("ext").join(format!("{}-{tick}.lock", self.name)))
    }

    /// 舰队配置的原始表（合并前的 fleet.toml）；没有配置时为空表。
    pub fn fleet(&self) -> Result<Map<String, Value>, String> {
        let Some(dir) = &self.config_dir else { return Ok(Map::new()) };
        let file = dir.join("fleet/fleet.toml");
        let text = match std::fs::read_to_string(&file) {
            Ok(text) => text,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Map::new()),
            Err(e) => return Err(format!("{}：{e}", file.display())),
        };
        toml::from_str(&text).map_err(|e| format!("{}：{}", file.display(), e.message()))
    }

    /// 写结构化结果；核心没有要求时忽略。
    pub fn write_result(&self, value: &Value) -> bool {
        self.result.as_ref().is_some_and(|path| std::fs::write(path, value.to_string()).is_ok())
    }

    /// 执行核心命令。
    pub fn hf(&self, args: &[&str]) -> Command {
        let mut c = Command::new(&self.hf);
        c.args(args);
        c
    }

    /// 执行 hc 并收集输出。
    pub fn hc(&self, args: &[&str], timeout: Duration) -> Result<Output, String> {
        let mut c = Command::new("hc");
        c.args(args);
        exec::capture(c, None, timeout, 32 << 20).map_err(|e| format!("hc {e}"))
    }

    /// 在节点上以登录用户执行一段 sh 脚本；选路与授权由核心处理，输出与退出码原样返回。
    pub fn node_exec(&self, node: &str, script: &str, timeout: Duration) -> Result<Output, String> {
        let seconds = timeout.as_secs().max(1).to_string();
        let c = self.hf(&["internal", "node-exec", "--node", node, "--timeout", &seconds]);
        // 时限由核心执行，这里只多留一点余量防止核心自己卡住。
        exec::capture(c, Some(script.as_bytes()), timeout + Duration::from_secs(30), 32 << 20).map_err(|e| format!("{node}：{e}"))
    }
}

/// `/proc/self/fd` 方式执行时进程名是描述符编号，启动后改回 `hb-x-<名字>`（最多 15 个字符）。
pub fn set_process_name(name: &str) {
    #[cfg(target_os = "linux")]
    if let Ok(c) = std::ffi::CString::new(format!("{}{name}", crate::PREFIX)) {
        unsafe { libc::prctl(libc::PR_SET_NAME, c.as_ptr()) };
    }
    #[cfg(not(target_os = "linux"))]
    let _ = name;
}

/// 核心加的环境变量名：`HB_EXT_SET` 里列出的，加上它自己。
pub fn added_by_core(set: Option<OsString>) -> Vec<String> {
    let Some(set) = set else { return Vec::new() };
    let mut names: Vec<String> = set.to_string_lossy().split(',').filter(|n| n.starts_with("HB_")).map(str::to_string).collect();
    names.push(vars::SET.to_string());
    names
}

