//! hb 可执行文件的入口，实现都在库部分（lib.rs）。

/// musl 自带的分配器回收不了反复在线程里做的大块临时分配，长期运行的看板与守护进程内存持续上涨。
/// 分配器只在可执行文件里指定，使用库部分的扩展自己决定。
#[cfg(target_env = "musl")]
#[global_allocator]
static GLOBAL: mimalloc::MiMalloc = mimalloc::MiMalloc;

fn main() {
    hf::run()
}
