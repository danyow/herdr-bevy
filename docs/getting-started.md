# 安装与接入

本文从一台机器开始，搭出一支由几台机器组成的舰队。示例里的机器都是虚构的，完整配置见 [`examples/fleet/fleet.toml`](../examples/fleet/fleet.toml)：

| 登记名 | 是什么 |
| --- | --- |
| `ctl-linux` | Linux 台式机，控制端 |
| `mac-arm` | Mac 笔记本，工作站 |
| `box-mnt` | `ctl-linux` 上的工作区容器 |
| `cmd-node` | 用自定义命令连接的机器 |
| `vps-a` | VPS，只用 SSH 管理，不装 `hb` |

## 准备

- 每台机器要有 `git`、`curl` 和 OpenSSH 8.1 以上。Debian、Ubuntu 上执行 `apt install git curl openssh-client`；macOS 上执行 `xcode-select --install`。
- 建议各台机器登录同一个 Tailscale 网络。这样不用登记地址，机器名就能互相访问。不用 Tailscale 时，在配置里写明每台机器的地址，见 [连接方式](connections.md)。
- 准备一个**私有**的 Git 仓库存放舰队配置。只有一台机器时可以以后再建。

## 第一台机器

```bash
git clone https://github.com/danyow/herdr-bevy.git
cd herdr-bevy
./install.sh
```

`install.sh` 的参数原样传给最后一步 `hb join`：

| 参数 | 作用 |
| --- | --- |
| `--repo <Git 地址>` | 接入已有的舰队。不写就新建舰队配置 |
| `--name <节点名>` | 本机的登记名，默认取 Tailscale 机器名 |
| `--tag <备注>` | 给节点加备注 |
| `--no-control` | 标记这台机器不能设为控制端，例如容器 |

完成后重新打开终端，让 PATH 生效。接着设为控制端：

```bash
hb promote
hb doctor
hb config remote git@github.com:alice/fleet-config.git
```

`hb promote` 做四件事：

- 安装守护进程。
- 注册 Herdr 插件和快捷键：`prefix+f` 打开看板，`prefix+t` 打开工作台。已经被别的动作占用的键不会覆盖。
- 让 Herdr 的新窗格默认进入 hc 持久终端。
- 把其他节点登记为 hc 机器。

配置里还要声明它是控制端，否则它的 Deploy Key 只读，别的机器也不会授权它登录：

```bash
hb role change ctl-linux --add controller --apply --confirm
```

取消时先去掉这个角色，再执行 `hb demote`，最后用 `hb fleet github-keys` 核对仓库权限已经收紧。

## 接入更多机器

有三种做法，选一种即可。

**在新机器上安装。** 新机器要能读写配置仓库，因为它要把自己登记进去。只有读取权限时，改用下面两种做法，由控制端登记。

```bash
./install.sh --repo git@github.com:alice/fleet-config.git
```

**在控制端登记一台只有 SSH 的机器。** 先把控制端的登录公钥放进目标机的 `authorized_keys`。命令会显示目标机的主机指纹，与服务商控制台核对一致后输入 `yes`。随后它建立连接、安装 `hb`、登记节点。

```bash
hb fleet add vps-b --host 203.0.113.20 --user root --port 22
```

登录不上时，命令会列出控制端的公钥。补好公钥后执行 `hb fleet reinstall vps-b` 重试。

直连不通、要经本机代理时，加 `--proxy http://127.0.0.1:7897`。

**在看板里操作。** 运行 `hb`，切到“机器”页。按 `A` 添加机器，按 `a` 接入或更新选中的机器。

已经登记的机器用下面的命令安装或更新 `hb`，再下发配置：

```bash
hb fleet provision mac-arm
hb fleet provision mac-arm --herdr      # 同时安装 Herdr
hb fleet upgrade mac-arm                # 升级 hc、Herdr 和 hb
```

节点自己从 Releases 下载 `hb` 并校验，不经过控制端转发。

不想装 `hb` 的机器登记到 `[ssh_hosts]`。它可以作为连接目标、跳板，也可以打开上面的网页服务：

```toml
[ssh_hosts.vps-a]
user = "root"
platform = "linux"
form = "vps"
routes = [{ name = "direct", type = "ssh", host = "198.51.100.7", port = 22 }]
```

## 声明角色

角色说明一台设备负责什么。声明之后，`hb` 才能核对和安装对应的组件。

```bash
hb role ls                                  # 全部角色
hb role change mac-arm --add workstation agent-sub    # 预览
hb role change mac-arm --add workstation agent-sub --apply --confirm
hb role check                               # 核对全舰队
```

见 [角色](roles.md)。

## 重装一台机器

1. 在看板的机器设置里勾选“维护中”，巡检和探测会跳过它。
2. 备份数据，重装系统，把控制端公钥放回去。
3. 执行 `hb fleet reinstall <节点>`。核对新的主机指纹后，`hb` 重新登记主机密钥并接入。

`hb` 只恢复接入。应用数据要自己备份和恢复。

## 常见问题

**终端里找不到 `hb`。** `hb` 装在 `~/.local/bin`。执行下面的命令写入 PATH，再重新打开终端：

```bash
~/.local/bin/hb shell-path
```

**`hb` 打开的是别的程序。** 用 `type -a hb` 按 PATH 次序列出全部同名程序；本项目装在 `~/.local/bin/hb`，让这个目录排在前面。

**节点显示“未加入”。** 它还没有登记为 hc 机器。在控制端执行 `hb fleet sync`。守护进程也会每 10 分钟补登记一次。

**下载 Release 需要走镜像。** 设置环境变量 `HB_RELEASE_BASE`，`install.sh` 和 `hb upgrade` 都会使用它。镜像里要有 `SHA256SUMS.sig`，从镜像下载的程序同样要通过签名核对。

**想撤掉 `hb` 对 shell 的改动。** 执行 `hb shell uninstall`。之后应用配置也不会再写回去，`hb shell install` 恢复。
