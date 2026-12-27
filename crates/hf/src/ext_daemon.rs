//! 守护进程里扩展的定时任务与常驻服务。
//!
//! 只有一个监管线程，每隔几秒看一次登记和扩展文件。定时任务从不强行终止；守护进程重启时它继续运行，
//! 由任务自己持有的文件锁避免新旧两份同时写。常驻服务靠标准输入的写端维系：守护进程退出（包括被杀）时
//! 写端关闭，服务据此退出，不留孤儿进程。

use std::collections::BTreeMap;
use std::fs::File;
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::os::unix::process::CommandExt;
use std::process::{Child, Stdio};
use std::time::{Duration, Instant};

use hf_ext_sdk::{exec, vars};
use hf_ext_sdk::manifest::On;

use crate::ext::{Ext, Set};
use crate::{config, util};

/// 两次查看的间隔。
const POLL: Duration = Duration::from_secs(3);
const RETRY_MIN: Duration = Duration::from_secs(5);
const RETRY_MAX: Duration = Duration::from_secs(300);
/// 服务连续运行这么久之后，再次退出时重新从最短间隔开始。
const STEADY: Duration = Duration::from_secs(600);
/// 停止服务时等它自己退出的时间。
const STOP_WAIT: Duration = Duration::from_secs(12);
const SLOW: Duration = Duration::from_secs(3600);
const TAIL: usize = 4096;
/// 服务日志一次转写的最大长度。
const MAX_LINE: u64 = 64 << 10;

/// （扩展名, 任务或服务名）
type Key = (String, String);

pub fn start() {
    std::thread::Builder::new()
        .name("extensions".into())
        .spawn(|| {
            let mut keeper = Keeper::default();
            loop {
                keeper.round();
                std::thread::sleep(POLL);
            }
        })
        .ok();
}

/// 立即运行一项定时任务并等它结束，日志与守护进程里相同。约定测试用（`HB_DAEMON_TICK=<扩展>/<任务>`）。
pub fn run_once(ext: &str, name: &str) -> Result<(), String> {
    let found = Set::load()?.open(ext).map_err(|p| p.why)?;
    if !found.manifest.ticks.iter().any(|t| t.name == name) {
        return Err(format!("扩展 {ext} 没有定时任务 {name}"));
    }
    let mut keeper = Keeper::default();
    keeper.tick(&found, name, Duration::ZERO);
    while keeper.ticks.values().any(|t| t.running.is_some()) {
        std::thread::sleep(Duration::from_millis(20));
        keeper.reap();
    }
    Ok(())
}

#[derive(Default)]
struct Keeper {
    ticks: BTreeMap<Key, Tick>,
    services: BTreeMap<Key, Service>,
    /// 已经报告过的扩展问题，内容变化时再报。
    reported: BTreeMap<String, String>,
}

struct Tick {
    last: Instant,
    running: Option<Running>,
}

struct Running {
    child: Child,
    out: File,
    err: File,
    warned: bool,
}

struct Service {
    /// 启动时的文件哈希，变化时换新。
    sha256: String,
    child: Option<Child>,
    started: Instant,
    retry: Duration,
    next: Instant,
}

/// 不占目录项的临时文件：守护进程退出后任务仍可继续写，不会因管道断开而中止，也不留文件。
fn scratch() -> std::io::Result<File> {
    let dir = util::TempDir::new()?;
    File::options().read(true).write(true).create_new(true).open(dir.0.join("out"))
}

fn tail_of(file: &mut File) -> String {
    let size = file.metadata().map(|m| m.len()).unwrap_or(0);
    let mut data = Vec::new();
    let _ = file.seek(SeekFrom::Start(size.saturating_sub(TAIL as u64)));
    let _ = file.take(TAIL as u64).read_to_end(&mut data);
    exec::last_line(&data)
}

fn here(on: On, controller: bool) -> bool {
    on == On::All || controller
}

impl Keeper {
    fn round(&mut self) {
        self.reap();
        // 配置正在写入或暂时读不了时保持现状。
        let Ok(set) = config::quietly(Set::load) else { return };
        if set.is_empty() && self.services.is_empty() {
            return;
        }
        let (exts, bad) = config::quietly(|| set.all());
        let problems: BTreeMap<String, String> = bad.into_iter().map(|p| (p.ext, p.why)).collect();
        for (name, why) in &problems {
            if self.reported.get(name) != Some(why) {
                util::log("WARNING", why);
            }
        }
        self.reported = problems;
        let controller = config::load_node().controller;
        self.stop_stale(&exts, controller);
        for ext in &exts {
            for t in ext.manifest.ticks.iter().filter(|t| here(t.on, controller)) {
                self.tick(ext, &t.name, Duration::from_secs(t.every));
            }
            for s in ext.manifest.services.iter().filter(|s| here(s.on, controller)) {
                self.service(ext, &s.name);
            }
        }
    }

    fn reap(&mut self) {
        for ((ext, name), tick) in &mut self.ticks {
            let Some(run) = &mut tick.running else { continue };
            match run.child.try_wait() {
                Ok(None) => {
                    if !run.warned && tick.last.elapsed() > SLOW {
                        run.warned = true;
                        util::log("WARNING", &format!("扩展 {ext} 的定时任务 {name} 已运行超过 1 小时，未结束前不再启动"));
                    }
                    continue;
                }
                Ok(Some(status)) => {
                    let line = tail_of(&mut run.out);
                    if !line.is_empty() {
                        util::log("INFO", &format!("扩展 {ext} {name}：{line}"));
                    }
                    if status.success() {
                        // 任务自己写的日志，逐行照转。
                        let mut text = String::new();
                        let _ = run.err.seek(SeekFrom::Start(0));
                        let _ = (&run.err).take(MAX_LINE).read_to_string(&mut text);
                        copy_lines(text.as_bytes());
                    } else {
                        let why = tail_of(&mut run.err);
                        let why = if why.is_empty() { exec::describe(status) } else { why };
                        util::log("WARNING", &format!("扩展 {ext} 的定时任务 {name} 失败：{why}"));
                    }
                }
                Err(e) => util::log("WARNING", &format!("扩展 {ext} 的定时任务 {name}：{e}")),
            }
            tick.running = None;
        }
        for ((ext, name), service) in &mut self.services {
            let Some(child) = &mut service.child else { continue };
            let Ok(Some(status)) = child.try_wait() else { continue };
            service.child = None;
            if service.started.elapsed() >= STEADY {
                service.retry = RETRY_MIN;
            }
            util::log("WARNING", &format!("扩展 {ext} 的服务 {name} 已退出（{}），{} 秒后重启", exec::describe(status), service.retry.as_secs()));
            service.next = Instant::now() + service.retry;
            service.retry = (service.retry * 2).min(RETRY_MAX);
        }
    }

    /// 停掉撤销登记、校验不过、换了文件或不再适用于本机的服务。
    fn stop_stale(&mut self, exts: &[Ext], controller: bool) {
        let stale: Vec<Key> = self
            .services
            .iter()
            .filter(|((ext, name), service)| {
                !exts.iter().any(|e| e.name() == ext && e.file.sha256 == service.sha256 && e.manifest.services.iter().any(|s| s.name == *name && here(s.on, controller)))
            })
            .map(|(k, _)| k.clone())
            .collect();
        for key in stale {
            let Some(service) = self.services.remove(&key) else { continue };
            util::log("INFO", &format!("停止扩展 {} 的服务 {}", key.0, key.1));
            stop(service);
        }
    }

    fn tick(&mut self, ext: &Ext, name: &str, every: Duration) {
        let key = (ext.name().to_string(), name.to_string());
        if self.ticks.get(&key).is_some_and(|t| t.running.is_some() || t.last.elapsed() < every) {
            return;
        }
        let run = || -> Result<Running, String> {
            let io = |e: std::io::Error| util::os_error(&e, None);
            let (out, err) = (scratch().map_err(io)?, scratch().map_err(io)?);
            let mut c = ext.command()?;
            // 任务据此知道标准错误会逐行写进日志；没有这个变量的旧核心还自己做一部分后来移给扩展的任务。
            c.env(vars::TICK_LOG, "1").args(["tick", name]).stdin(Stdio::null()).stdout(out.try_clone().map_err(io)?).stderr(err.try_clone().map_err(io)?);
            // 自成进程组，终端信号和对守护进程组的信号都不影响它。
            let child = c.process_group(0).spawn().map_err(io)?;
            Ok(Running { child, out, err, warned: false })
        };
        let running = run().map_err(|e| util::log("WARNING", &format!("扩展 {} 的定时任务 {name} 无法启动：{e}", ext.name()))).ok();
        self.ticks.insert(key, Tick { last: Instant::now(), running });
    }

    fn service(&mut self, ext: &Ext, name: &str) {
        let key = (ext.name().to_string(), name.to_string());
        let service = self.services.entry(key).or_insert_with(|| Service {
            sha256: ext.file.sha256.clone(),
            child: None,
            started: Instant::now(),
            retry: RETRY_MIN,
            next: Instant::now(),
        });
        if service.child.is_some() || Instant::now() < service.next {
            return;
        }
        service.started = Instant::now();
        let spawned = ext.command().and_then(|mut c| {
            c.args(["service", name]).stdin(Stdio::piped()).stdout(Stdio::null()).stderr(Stdio::piped());
            c.process_group(0).spawn().map_err(|e| util::os_error(&e, None))
        });
        match spawned {
            Ok(mut child) => {
                util::log("INFO", &format!("启动扩展 {} 的服务 {name}", ext.name()));
                if let Some(err) = child.stderr.take() {
                    std::thread::spawn(move || copy_lines(BufReader::new(err)));
                }
                service.child = Some(child);
            }
            Err(e) => {
                util::log("WARNING", &format!("扩展 {} 的服务 {name} 无法启动：{e}", ext.name()));
                service.next = Instant::now() + service.retry;
                service.retry = (service.retry * 2).min(RETRY_MAX);
            }
        }
    }
}

/// 服务的标准错误逐行写进守护进程日志，原文不加前缀：扩展用同样的日志格式时与内置功能的日志一致。
fn copy_lines(mut from: impl BufRead) {
    let mut line = Vec::new();
    // 没有换行的长输出分段写，不无限占用内存。
    while let Ok(n @ 1..) = from.by_ref().take(MAX_LINE).read_until(b'\n', &mut line) {
        if !line.ends_with(b"\n") && n < MAX_LINE as usize {
            line.push(b'\n');
        }
        let _ = std::io::stderr().write_all(&line);
        line.clear();
    }
}

/// 关闭标准输入让服务自己收尾，超时才终止。
fn stop(service: Service) {
    let Some(mut child) = service.child else { return };
    drop(child.stdin.take());
    let deadline = Instant::now() + STOP_WAIT;
    while Instant::now() < deadline {
        if !matches!(child.try_wait(), Ok(None)) {
            return;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    let _ = child.kill();
    let _ = child.wait();
}
