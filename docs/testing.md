# 测试

```bash
cargo test --release                                    # 全部测试
cargo test --release --test contract                    # 只跑约定测试
cargo test --release --test contract docs_examples      # 只跑一个模块
```

测试不联网，不会连接真实机器，也不读写你自己的 `~/.config/hb`。

## 两类测试

- **单元测试**写在源码旁边，测试单个函数。
- **约定测试**在 `crates/hf/tests/contract/`，是黑盒测试：只运行 `hb` 可执行文件，核对命令行、输出、退出码和写出的文件。用户和其他机器依赖的行为都由它守住。

改动用户能看到的行为时，要有约定测试。

## 沙盒

每次调用都在独立的沙盒里：

- 临时的家目录、`HB_CONFIG_DIR` 和 `HB_STATE_DIR`，本机身份固定为 `ctl-linux`。
- 配置来自 `fixture/config` 里的虚构舰队，也可以用 `examples/fleet`。
- `ssh`、`tailscale`、`hc`、`herdr`、`docker`、`curl` 等会联网或改动系统的程序，都换成立即失败的桩。需要它们返回内容时，在测试里写自己的桩。
- 系统目录里的 agent 命令和 age 会被滤掉，结果不受本机安装的影响。

macOS 没有 PID 命名空间，设备脚本又会把 Homebrew 的目录排在桩前面，所以测试进程还会进入系统自带的沙盒（`confine.rs`）：不能给沙盒外的进程发信号，不能连接本机以外的地址，也看不到 Homebrew 里那些有桩的工具。

不要在测试里修改进程的环境变量或当前目录，测试是并行运行的。

## 运行环境

Linux（x86_64、arm64）和 macOS（arm64）跑同一套测试，需要 `git`、`openssl`、`ssh-keygen` 和 [age](https://github.com/FiloSottile/age)。

- 用例会核对 age 的报错原文，所以版本要与 `hb` 自动下载的一致（见 `crates/hf/src/secret.rs` 的 `AGE_VERSION`）。Ubuntu 24.04 软件源里的版本较旧，会有几项不通过。
- Linux 上还需要 `openssh-server`，并且 `/run/sshd` 目录存在。Ubuntu 24.04 开机后没有人用 SSH 登录过时，这个目录不存在，用 `sudo mkdir -p /run/sshd` 建立。`/etc/ssh/sshd_config.d` 里的文件也要让当前用户能读，云主机上 cloud-init 写的那个默认只有 root 能读。
- Linux 上装了可用的 `bwrap`（bubblewrap）时，守护进程主循环等测试才会运行；没有时跳过并说明原因。Ubuntu 24.04 起默认不允许普通用户新建命名空间，`bwrap` 会不可用。放开它要改全机的安全设置（`kernel.apparmor_restrict_unprivileged_userns=0`），只在一次性的 CI 机器或虚拟机里这样做，日常电脑上让这几项跳过即可。
- macOS 上跳过依赖 systemd、bwrap 和 `/proc` 的测试。
- 测试里的脚本要同时能在 dash 和 macOS 的 bash 3.2 上运行，不要用 GNU 专有的参数。变量后面紧跟中文时写成 `${name}`，bash 3.2 会把中文并进变量名。

## 公共设施

`crates/hf-testkit` 提供沙盒、桩、输出归一化、金样、快照和伪终端，扩展的测试也用它。一个最小的例子：

```rust
use hf_testkit::harness::Sandbox;

#[test]
fn route_ls_lists_the_vps() {
    let b = Sandbox::new();
    let out = b.hf(&["route", "ls"]);
    assert_eq!(out.code, 0, "{}", out.stderr);
    assert!(out.stdout.contains("vps-a"));
}
```

看板用伪终端测试：`ptyscreen.rs` 启动真实的看板，发送按键，再读取屏幕内容。

## 金样和快照

预期输出保存在文件里，运行时逐字比较：

| 位置 | 内容 |
| --- | --- |
| `golden/` | 单个命令的输出、生成的配置文件、远程调用的参数 |
| `golden/snapshots/` | 一组用例的记录，每个测试模块一份 |
| `golden/snapshots/macos/` | 同名快照里在 macOS 上本来就不同的用例，例如 launchd 与 systemd 的差别 |
| `cases/` | 表驱动用例的输入 |

临时路径、版本号、端口和时间在比较前会换成占位符。

有意改变输出时，重新生成，再逐项检查差异：

```bash
HB_CONTRACT_UPDATE=1 cargo test --release --test contract clash
git diff crates/hf/tests/contract/golden
```

在 macOS 上重新生成时只写 `golden/snapshots/macos/`，只包含与通用快照不同的用例。先确认差异确实来自平台，再提交。

## 文档也有测试

`docs_examples` 检查公开的文档：

- 代码块里的每条 `hb` 命令都能被当前版本解析。只解析，不执行。
- TOML 片段没有写错的字段。
- 文档之间的链接和章节锚点没有断开。

命令里的占位符写成 `<节点>` 这样的形式。配置片段使用 `examples/fleet` 里的机器名。

## 看板的手工验证

改动看板或弹窗后，除了自动测试，还要在 Herdr 里实际操作一遍：全部流程只用键盘能完成，文字能用鼠标拖选复制。

## 脚本测试

`scripts/tests/` 里是脚本的测试，直接运行。`mirror-test.sh` 需要本机装有 Herdr 和 `hc`，见 [Herdr App 双向镜像](mirror.md)。

## 清理

测试结束时如果报告遗留的 `hc` 进程，或临时目录里多出文件，说明某个测试没有清理干净，要回到那个测试里修。

用别的 `hb` 可执行文件运行同一套测试：

```bash
HB_BIN=/path/to/hb cargo test --release --test contract
```
