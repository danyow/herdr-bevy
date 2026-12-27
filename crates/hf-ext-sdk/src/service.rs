//! 常驻服务的退出监视：守护进程持有标准输入的写端，写端关闭就必须退出，这样不会留下孤儿进程。

use std::io::Read;
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

/// 标准输入关闭的通知，可以克隆给多个线程。
#[derive(Clone)]
pub struct Stop(Arc<(Mutex<bool>, Condvar)>);

impl Stop {
    /// 开始监视标准输入。exit_after 之后仍未结束时强制退出进程，防止服务卡在别的等待里。
    pub fn watch(exit_after: Duration) -> Stop {
        let stop = Stop(Arc::default());
        let mine = stop.clone();
        std::thread::spawn(move || {
            let mut buf = [0u8; 256];
            let mut input = std::io::stdin();
            while !matches!(input.read(&mut buf), Ok(0) | Err(_)) {}
            *mine.0.0.lock().unwrap_or_else(|e| e.into_inner()) = true;
            mine.0.1.notify_all();
            std::thread::sleep(exit_after);
            std::process::exit(0);
        });
        stop
    }

    pub fn stopped(&self) -> bool {
        *self.0.0.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// 等待最多 timeout；返回是否该退出。服务的主循环用它代替 sleep。
    pub fn wait(&self, timeout: Duration) -> bool {
        let guard = self.0.0.lock().unwrap_or_else(|e| e.into_inner());
        *self.0.1.wait_timeout_while(guard, timeout, |stopped| !*stopped).unwrap_or_else(|e| e.into_inner()).0
    }
}
