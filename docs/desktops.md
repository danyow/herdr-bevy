# 桌面与网页服务

舰队里的网页服务通常只监听本机回环地址。`hb open` 经 SSH 建立转发，再打开浏览器，不需要把端口暴露到公网。远程桌面（RDP）也用同一个入口。

## 登记服务

```toml
[nodes.ctl-linux.services.chromium]
label = "Chromium 桌面"
port = 3000                     # 目标机上的端口
local_port = 13000              # 本机转发端口，不写则自动分配一个固定值
docker_container = "chromium"
lifecycle = "on_demand"         # 打开时启动；always 表示一直运行
terminal_port = 3002            # 同一桌面的网页终端

[nodes.cmd-node.services.media]
label = "媒体库"
port = 8096
```

| 字段 | 含义 |
| --- | --- |
| `label`、`port`、`local_port`、`path` | 显示名、目标端口、本机端口、打开的路径 |
| `container` | 服务属于哪个容器节点，看板把它显示在那个容器下面 |
| `docker_container` 或 `systemd_unit` | 用来启动和停止的容器或 systemd 单元，二选一 |
| `lifecycle` | `always` 或 `on_demand` |
| `tailnet` | 设为 `true` 时，`hb open` 直接使用 Tailnet 地址，不建转发 |
| `kind` | `web`（默认）或 `rdp` |
| `rdp_network` | 仅适用于 macOS 的 RDP 服务。设为 `"easytier"` 时由正式控制端经 EasyTier 直连 |
| `unlock` | 只用于 `rdp`：连接前解锁目标机的物理桌面 |
| `terminal_port` | 网页终端的端口 |
| `resolution_file`、`resolution_unit` | 画面尺寸由服务端决定的桌面：尺寸文件和要重启的单元 |

## 打开

```bash
hb open                                 # 列出全部服务
hb open ctl-linux/chromium
hb open ctl-linux/chromium --no-browser # 只建转发，打印地址
hb open ctl-linux/chromium --stop       # 关闭转发
```

默认使用自动选出的线路。也可以指定：

```bash
hb open ctl-linux/chromium --route direct
hb open ctl-linux/chromium --route tailscale
hb open ctl-linux/chromium --via vps-a --entry direct --egress system
```

看板的“会话 › 桌面”有同样的功能：`Enter` 打开，`v` 选线路，`f` 选分辨率，`s` 启动，`S` 停止，`R` 重启。停止和重启会先确认。

`hb service status` 查看桌面容器的状态，`hb service restart ctl-linux/chromium` 重启。

`hb expose ctl-linux/chromium` 用 `tailscale serve` 把服务公布到 Tailnet，只对 Tailnet 内可见。加 `--off` 取消。

## 权限

- 控制端用管理身份打开所有服务。
- 其他设备声明 `desktop-client` 角色后才能打开桌面。它持有一把专用密钥，目标机只允许这把密钥转发指定的端口，不能登录 shell。
- 默认授权 `chromium` 和 `android` 两种服务。要自己列出名单时：

```toml
[role_params.mac-arm.desktop-client]
services = ["ctl-linux/chromium"]

[role_params.mac-arm.desktop-terminal-client]
services = ["ctl-linux/chromium-terminal"]      # 网页终端单独授权
```

改名单后重新应用角色，旧的授权会被撤下：

```bash
hb role change mac-arm --add desktop-client --apply --confirm
```

## Chromium 桌面

`desktop` 角色部署一个带浏览器和 agent 命令行的桌面容器。镜像文件在 `deploy/chromium/`，需要自己构建并推送到你的镜像仓库：

```bash
docker build -t registry.example.com/chromium-desktop:latest deploy/chromium
docker push registry.example.com/chromium-desktop:latest
```

部署时必须写完整的镜像摘要，不能用 `latest` 这样的标签。参数缺少任何一项都会报错，`hb` 不猜测：

```toml
[role_params.ctl-linux.desktop]
image = "registry.example.com/chromium-desktop@sha256:0000000000000000000000000000000000000000000000000000000000000000"
hostname = "ctl-desktop"
agent_home = "/opt/desktop/home"        # agent 的家目录，要先建好
hostkeys = "/opt/desktop/hostkeys"      # SSH 主机密钥，重建容器后指纹不变
authorized = "/opt/desktop/authorized"  # 允许登录的公钥
config_volume = "chromium-config"       # 浏览器数据卷，要先建好
restart = "unless-stopped"
memory = "4g"
cpus = "2.0"
```

容器的端口只发布到宿主机的 `127.0.0.1`：桌面 3000，网页终端 3002，SSH 22224。

### 分辨率和网页终端

桌面提供方声明 `desktop-tools` 后可以调整分辨率、打开网页终端：

```bash
hb open ctl-linux/chromium --resolution 1920x1080
hb open ctl-linux/chromium --resolution auto    # 跟随窗口
hb open ctl-linux/chromium --terminal
```

- 尺寸的范围是宽 640 到 3840、高 360 到 2160，都要是偶数。
- 登记了 `resolution_file` 和 `resolution_unit` 的桌面，尺寸由服务端决定。`hb` 改写尺寸文件并重启画面单元，页面会断开几秒。这类桌面不支持 `auto`。
- 关闭网页会结束终端里的 shell。长任务放进 `hc`。

## 远程桌面

```toml
[nodes.ctl-linux.services.share]
label = "远程桌面"
kind = "rdp"
port = 3389
unlock = true
```

Linux 目标机使用 GNOME 自带的远程桌面。macOS 目标机见[下文](#macos-目标机)。`hb open ctl-linux/share` 依次做这几件事：

1. `unlock = true` 时，经 SSH 解锁物理桌面，并在两分钟内不让它锁屏。
2. 经 SSH 读取目标机的证书指纹，与转发端口上的证书核对。不一致就停止。
3. 经 SSH 读取 RDP 凭据，交给本机客户端，不用手动输入密码。
4. 打开客户端。

| 本机系统 | 需要安装 |
| --- | --- |
| Linux | Remmina，以及 `libsecret-tools`、`remmina-plugin-secret`（用来保存密码） |
| macOS | FreeRDP 3：`brew install freerdp`，或 MacPorts 的 `FreeRDP` |

密码只经标准输入交给客户端，不进命令行和日志。

### 无屏时共享原桌面

看板和 `hb open` 共用这一步。仅在启用了 `unlock`、目标用户已有活动的 GNOME Wayland 桌面、Mutter 明确报告没有显示器和逻辑屏时，才启动临时虚拟屏（2560×1440，30 Hz）。已接屏、探测结果不明确或目标机尚不支持 `hb internal --has rdp-display` 时沿用原解锁流程。没有登录桌面时不能用它创建登录会话。

虚拟屏由目标机的用户级 `hb-rdp-display.service` 持有。重复打开复用同一块屏，RDP 连接期间保持，断开约十分钟或接回并启用物理屏后释放。临时屏使用 PipeWire 协商尺寸，内部管道直接丢弃帧。不会保存画面或修改锁屏设置。

锁屏时，先请求系统解锁，再准备显示输出，最后确认解锁回执。无屏时提前等待回执可能超时，提前申请显示输出也可能被 GNOME 拒绝。若补屏失败或等待回执超时，仅对本次请求解锁的桌面发出回锁请求。

目标机需要 systemd 用户会话、`busctl` 和 `ss`。无屏时还需要支持 `RecordVirtual` 的 Mutter、系统 Python 3 与 PyGObject、PipeWire 和 GStreamer 的 `pipewiresrc`。在 Ubuntu 上可检查 `python3-gi`、`gstreamer1.0-tools`、`gstreamer1.0-pipewire`。启动失败时在目标机查看 `journalctl --user -u hb-rdp-display`。

### macOS 目标机

目标机上用 [Remotr](https://remotr.app) 提供远程桌面，免费版即可，需要 1.1.11 以后的版本。在 Mac 上授权屏幕录制和辅助功能，并在 Remotr 的“网络与安全 › 监听地址”中保留局域网地址。

免费版没有账号认证，能连上这个端口的设备就能操作桌面。先在 Mac 的防火墙里限制端口只接受本机连接，再启动 Remotr。`hb` 经 SSH 转发进入，不受这条限制影响。

```toml
# platform 须为 "darwin"，端口与 Remotr 一致。不支持 unlock。
[nodes.mac-arm.services.remotr]
label = "Mac 桌面"
kind = "rdp"
port = 3389
```

在控制端运行 `hb open mac-arm/remotr`。`hb` 先经 SSH 查出 Remotr 的认证方式和监听地址，再决定转发终点：

| Remotr 认证 | 转发终点 | 账号 |
| --- | --- | --- |
| 未开启（免费版） | Mac 自己的局域网地址，Remotr 不接受未认证的回环连接 | 自动填入占位值，服务端不校验 |
| 已开启 | 本机回环，没有监听回环时用局域网地址 | 在客户端里输入为 Remotr 配置的账号和密码 |

Mac 换了网络后，再次打开会按新地址重建转发。证书取自经过主机密钥核对的 SSH 转发，交给本机客户端核对。用 `--no-browser` 可以只检查转发和证书。

## 安卓桌面

`android` 角色用于 Waydroid 桌面。桌面本身由你安装和维护，`hb` 只核对状态。登记为 `lifecycle = "on_demand"` 并写明 `systemd_unit` 时，`hb role init` 会补上按需启停所需的 systemd 设置。
