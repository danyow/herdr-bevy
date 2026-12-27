# herdr-bevy

**herdr-bevy** is a fleet management plugin for [Herdr](https://herdr.dev), a terminal multiplexer for coding agents. Its command is `hb`. It starts agents such as Claude Code and Codex inside persistent terminals, resumes their sessions after a reboot, and lets you manage several Linux and macOS machines from one board: connections, SSH access, roles, desktops and resource usage. This project has nothing to do with the Bevy game engine. The documentation is in Chinese.

herdr-bevy 是 [Herdr](https://herdr.dev) 的舰队管理插件，命令名是 `hb`，用 Rust 写成。它与 Rust 游戏引擎 Bevy 无关。

先认识四个词：

- **Herdr**：面向编程 agent 的终端复用器，提供会话、工作区、标签和窗格。
- **hc**（herdr-core）：Herdr 的持久终端。界面退出后，终端里的程序继续运行。
- **舰队**：你用 `hb` 一起管理的几台机器。每台机器或容器是一个**节点**。
- **控制端**：负责管理其他节点的机器，可以有多台。

## 能做什么

| 功能 | 说明 |
| --- | --- |
| 启动 agent | 二十多种 agent 共用一张表，自动带上免审批参数，会话在机器重启后自动恢复。见 [agent 与会话](docs/agents.md) |
| 看板 | 一个终端界面查看全部机器、会话、线路和告警，全键盘操作。见 [看板](docs/board.md) |
| 远程会话 | 把其他机器的 Herdr 会话挂到本机侧栏。见 [远程会话](docs/sessions.md) |
| 选路 | 一台机器可以有直连、代理、Tailscale、跳板等多条线路，按测量结果自动选择。见 [连接方式](docs/connections.md) |
| 角色 | 声明每台设备负责什么，由 `hb` 核对、安装和清理。见 [角色](docs/roles.md) |
| SSH 授权 | 按角色签发登录授权，可以轮换密钥，也可以隔离出问题的机器。见 [SSH 授权](docs/ssh-access.md) |
| 桌面与网页服务 | 经 SSH 打开远端的网页、浏览器桌面和远程桌面，不向公网开放端口。见 [桌面与网页服务](docs/desktops.md) |
| 组网 | 部署自建 DERP 和 EasyTier，并让 Clash 与 Tailscale 不互相干扰。见 [自建 DERP 与 EasyTier](docs/tailnet-derp.md)、[Clash](docs/clash-network.md) |
| 工作树 | 汇总各仓库的 Git 工作树，核对是否已合并，回收不再需要的。见 [工作台](docs/worktrees.md) |
| 监视 | CPU、内存、磁盘、SSH 登录次数和 VPS 流量。见 [监视](docs/monitoring.md) |
| 扩展 | 用独立的可执行文件增加命令、角色和看板页签。见 [扩展](docs/extensions.md) |

## 安装

支持 Linux 和 macOS，x86_64 与 arm64 都可以。需要先装好 `git`、`curl` 和 OpenSSH 8.1 以上（用其中的 `ssh-keygen` 核对签名）。

```bash
git clone https://github.com/danyow/herdr-bevy.git
cd herdr-bevy
./install.sh
```

`install.sh` 依次做这几件事：

1. 没有 `hc` 时，用官方脚本安装它。
2. 从本仓库的 [Releases](https://github.com/danyow/herdr-bevy/releases) 下载对应平台的 `hb`，核对发布者的签名和 `SHA256SUMS`，装到 `~/.local/bin/hb`。已经装过 `hb` 时改为升级。
3. 把 `~/.local/bin` 写进 shell 的 PATH。
4. 运行 `hb join`，把本机登记为节点，并应用配置：在 `~/.bashrc`、`~/.zshrc` 里加入一行，让 `claude`、`codex` 等命令经 `hb` 启动。

经 `hb` 启动的 agent **默认免审批**，执行命令前不会征求同意。关闭用 `hb set all yolo off`；不想让 `hb` 接管这些命令，用 `hb shell uninstall`。

Herdr 本身和 Tailscale 不会自动安装。没有 Herdr 也能使用命令行和看板，只是没有侧栏、快捷键等集成。没有 Tailscale 时，要自己给节点登记能连通的地址。

以后升级用 `hb upgrade`，装回上一个版本用 `hb upgrade --rollback`。

## 接入第一台机器

第一次运行 `./install.sh` 时不带 `--repo`，它会在 `~/.config/hb/fleet/` 新建一个 Git 仓库存放舰队配置。再执行：

```bash
hb promote          # 把本机设为控制端：安装守护进程和 Herdr 插件
hb doctor           # 逐项检查本机环境
hb                  # 打开看板；在 Herdr 里按 prefix+f 也可以
```

准备接入更多机器时，给配置仓库绑定一个远端。**这个仓库必须是私有的**，里面有机器地址和授权信息，保护办法见 [SECURITY.md](SECURITY.md)。

```bash
hb config remote git@github.com:alice/fleet-config.git
```

第二台机器带上仓库地址安装。它要能写这个仓库，才能登记自己；只有读取权限时，先在控制端登记它，见 [安装与接入](docs/getting-started.md#接入更多机器)：

```bash
./install.sh --repo git@github.com:alice/fleet-config.git
```

也可以在控制端远程接入。下面登记一台 VPS，核对主机指纹后安装 `hb` 并加入舰队：

```bash
hb fleet add vps-b --host 203.0.113.20
hb fleet status
```

逐步的说明和常见问题见 [安装与接入](docs/getting-started.md)。

## 文档

**开始使用**

- [安装与接入](docs/getting-started.md)
- [看板](docs/board.md)
- [配置、机密与备份](docs/configuration.md)
- [示例舰队配置](examples/fleet/fleet.toml)：文档里的例子都来自这支虚构的舰队

**日常工作**

- [agent 与会话](docs/agents.md)
- [远程会话](docs/sessions.md)
- [工作台：工作树与会话](docs/worktrees.md)
- [桌面与网页服务](docs/desktops.md)
- [Herdr App 双向镜像](docs/mirror.md)

**机器与网络**

- [角色](docs/roles.md)
- [连接方式](docs/connections.md)、[跳板逐段选路](docs/jump-routing.md)、[连接延迟矩阵](docs/connection-latency.md)
- [SSH 授权](docs/ssh-access.md)
- [自建 DERP 与 EasyTier 组网](docs/tailnet-derp.md)
- [Clash 网络配置](docs/clash-network.md)
- [监视：资源、登录与流量](docs/monitoring.md)
- [工作区容器](deploy/workspace/README.md)

**参与开发**

- [贡献指南](CONTRIBUTING.md)
- [测试](docs/testing.md)
- [扩展](docs/extensions.md)
- [安全](SECURITY.md)

## 许可证

本项目以 [MIT](LICENSE) 许可证发布。

移植的代码、依赖和补丁各有自己的许可证，见 [第三方声明](THIRD-PARTY-NOTICES.md)。hc 与 Herdr 之间的状态映射来自 [awu5425/herdr-bridge](https://github.com/awu5425/herdr-bridge)，它的许可证见 [LICENSE.herdr-bridge](LICENSE.herdr-bridge)。
