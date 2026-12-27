# 连接方式

一台机器往往有好几条路可达：局域网、公网、代理、Tailscale，或者经另一台机器跳转。`hb` 把每条路登记为一条**线路**，自己探测，然后选一条。hc、`ssh`、`scp` 和 Herdr 用的都是同一个选择。

## 登记线路

```toml
[ssh_hosts.vps-a]
user = "root"
platform = "linux"
form = "vps"
host_keys = ["ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIAMDAwMDAwMDAwMDAwMDAwMDAwMDAwMDAwMDAwMDAwMD"]
routes = [
  { name = "direct", type = "ssh", host = "198.51.100.7", port = 22 },
  { name = "clash", type = "ssh", host = "198.51.100.7", port = 22, proxy = "http://127.0.0.1:7897" },
  { name = "wg", type = "ssh", host = "10.0.0.7", requires_role = "wg-peer", priority = 10 },
]
```

- `[nodes.<名>]` 是装了 `hb` 的机器，`[ssh_hosts.<名>]` 是只用 SSH 管理的机器。两者的线路写法相同。
- `host_keys` 是核对过的主机公钥。每条线路都按它校验，不符就拒绝连接。
- 没有写线路的机器用登记名作地址，适合 Tailscale 的 MagicDNS。

| 线路字段 | 含义 |
| --- | --- |
| `name` | 线路名，同一台机器内不能重复 |
| `type` | `ssh`、`tailscale` 或 `command` |
| `host`、`port`、`user` | 地址、端口、登录用户 |
| `proxy` | 经本机的 HTTP 或 SOCKS5 代理 |
| `jump` | 经另一台机器跳转，写它的 SSH 名，例如 `vps-a.hf` |
| `requires_role` | 只有声明了这个角色的设备才使用这条线路 |
| `priority` | 整数，默认 0，数字大的先用 |
| `command` | `type = "command"` 时，由它执行要运行的命令行 |

## 使用

每台机器都有一个 SSH 名 `<别名或登记名>.hf`，由 `hb` 写进 `~/.ssh/hf_config`：

```bash
ssh vps-a.hf
scp report.txt vps-a.hf:/tmp/
```

查看、测量和固定线路：

```bash
hb route ls                     # 每台机器的线路和最近的探测结果
hb route probe vps-a            # 测冷启动、延迟、抖动和下行吞吐
hb route pin vps-a direct       # 固定
hb route unpin vps-a            # 恢复自动
```

在看板的机器或会话上按 `v` 可以只为这一次选择线路，不改变以后的自动选择。

## 自动选路的规则

1. 已固定的线路优先。
2. 去掉要求了角色而本机没有声明的线路。
3. 在探测健康的线路里，取 `priority` 最高的一级。这一级全部不通才看下一级。
4. 同一级按延迟比较，冷启动也折算进去。有吞吐数据时，先排除明显偏慢的线路。
5. 新线路明显更快才切换：代价低于当前的 80%，并且至少快 20 毫秒。
6. 全部不通时，取优先级最高的一级里还没有被确认不通的线路，否则取配置里的第一条。

列表的第一条还会用作机器的直连地址，所以不要靠调整顺序表达偏好，用 `priority`。

探测由谁来做：

- 控制端的守护进程每 60 秒探测一轮。
- 其他节点在连接之前按需补测。记录在 5 分钟以内时直接使用。
- 探测会发一个超过一个报文长度的 SSH 握手包。隧道 MTU 设置过大、小包能通而大包丢失的线路，因此会被判为不通。
- 排障时设置 `HB_ROUTE_PROBE=0` 可以关闭补测。

## 容器

容器写明宿主机，`hb` 先连到宿主机，再进入容器：

```toml
[nodes.box-mnt]
parent = "ctl-linux"            # 宿主机
container = "box"               # Docker 容器名
container_user = "agent"
form = "container"
ssh_port = 2222                 # 容器内 sshd 的端口，可选

[container_hosts]
box-mnt = "ctl-linux"           # 看板把它显示在宿主机下面
```

- 登记了 `ssh_port` 后，`ssh box-mnt.hf` 直接连到容器的 sshd。
- 容器的授权文件从宿主机只读挂载时，用 `host_authorized_keys` 写明宿主机上的路径。`hb` 会在宿主机上更新它。

## 经跳板连接

任何登记过的机器都可以作为一次性的跳板：

```bash
hb open ctl-linux/chromium --via vps-a
hb ssh test mac-arm --via vps-a
```

每一段分别走哪条路，见 [跳板逐段选路](jump-routing.md)。

`jump` 角色表示长期在线的保底跳板，`transit` 表示允许这台机器替别人中转。

## Tailscale

```bash
hb secret set tailscale-authkey         # 粘贴授权密钥，按 Ctrl+D 结束
hb tailscale up mac-arm
hb tailscale status
```

- 宿主机把 Tailscale 装成系统服务。容器用用户态模式，不需要特权。
- 授权密钥也可以在看板“网络 › 组网密钥”里查看和替换。那里显示的剩余天数按设置时间估算。
- 使用 Headscale 等自建服务时，写明登录地址：

```toml
[tailscale]
login_server = "https://headscale.example.com"
authkey_days = 90               # 授权密钥的有效期，用来提前提醒
```

设备之间打不通时，见 [自建 DERP 与 EasyTier 组网](tailnet-derp.md)。

## 比较线路

要知道哪台机器到哪台机器最快、最稳，用 [连接延迟矩阵](connection-latency.md)。
