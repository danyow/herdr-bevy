# 自建 DERP 与 EasyTier 组网

Tailscale 会先尝试让两台设备直连，不成功时经 DERP 中转服务器转发。官方中转太远，或者直连总是失败时，可以用这里的几种办法。

| 办法 | 作用 | 需要 |
| --- | --- | --- |
| 自建 DERP（`tailnet-derp`） | 就近的中转，并帮助设备发现自己的公网地址 | 一台有公网地址的机器 |
| EasyTier（`easytier`） | 另一条点对点通道，与 Tailscale 互为备用 | 一台有公网地址的机器作发现节点 |
| 端口守护（`punch-guard`） | 直连端口失效时自动换一个 | 已有自建 DERP，Linux |

先看现状：`tailscale netcheck` 显示能否使用 UDP 和各中转的延迟，`tailscale ping <设备>` 显示走的是直连还是中转。

## 自建 DERP

声明了 `tailnet-derp` 的机器运行 Tailscale 官方的 `derper` 程序，同时提供中转和 STUN（帮设备发现公网地址的服务）。它只为你自己的 Tailnet 服务。

```toml
[role_params.vps-a.tailnet-derp]
public_ip = "198.51.100.7"      # 设备连接它用的地址
derp_port = 24380               # TCP，中转
stun_port = 3478                # UDP，STUN
admit_port = 24381              # 只监听 127.0.0.1，核对设备是否属于本 Tailnet
region_id = 900                 # 900 到 999，每台 DERP 用不同的编号
```

步骤：

1. 预览，然后部署。控制端需要能运行 Go，用来编译 `derper`；目标机不需要。

   ```bash
   hb role change vps-a --add tailnet-derp
   hb role change vps-a --add tailnet-derp --apply --confirm
   ```

2. 放行输出里列出的端口。防火墙由[扩展](extensions.md#防火墙)管理的机器会自动处理。

3. 把下面命令的输出合并到 Tailscale 管理后台的 ACL 顶层，保存：

   ```bash
   hb derp snippet
   ```

4. 再执行一次第 1 步的第二条命令。`hb` 确认 Tailnet 已经收到新的中转后，才写入角色声明。

5. 核对：

   ```bash
   hb derp status
   ```

说明：

- 证书是按 IP 地址自签的，由 ACL 里的 `CertName` 固定，不需要域名。
- 只有本 Tailnet 的设备公钥能用。控制端每 5 分钟同步一次名单，新设备入网后最多等 5 分钟；`hb derp sync --force` 立即同步。核对服务不可用时一律拒绝。
- 换机器时，新机器用新的 `region_id` 部署。确认设备已改用新中转后，再移除旧机器的角色，并从 ACL 删掉旧的一段。

常见误区：

- 不要在 ACL 里加只有 STUN 的区域。它可能被选成主中转，但它不能转发，设备会失联。
- 普通 STUN 工具测 `derper` 没有回应是正常的，它只回应 Tailscale 客户端的请求。

## EasyTier

[EasyTier](https://github.com/EasyTier/EasyTier) 是另一个组网程序，打洞方式与 Tailscale 不同。Tailscale 直连失败时，它可能成功。在 Linux 上，Tailscale 会发现 EasyTier 的地址，并在它更快时自动使用。

```toml
[role_params.vps-a.easytier]        # 发现节点：只监听公网端口，不建虚拟网卡
hub = true
public_ip = "198.51.100.7"

[role_params.ctl-linux.easytier]    # 成员
ip = "10.144.0.1/24"

[role_params.mac-arm.easytier]
ip = "10.144.0.2/24"
tcp_punch = false                   # 不尝试 TCP 打洞

[role_params.vps-b.easytier]        # 成员兼任发现节点：有虚拟网卡，其他设备也会主动连它
ip = "10.144.0.3/24"
hub = true
public_ip = "203.0.113.20"
```

```bash
hb role change vps-a --add easytier --apply --confirm           # 先部署发现节点
hb role change ctl-linux --add easytier --apply --confirm       # 再逐台部署成员
hb easytier status
```

- 发现节点默认使用 TCP 和 UDP 的 11010 端口，需要放行。
- 普通成员也在全部 IPv4 接口上监听这个端口，用来打洞和直连。没有网络密钥的设备无法加入；机器直接暴露在公网、又不需要别人直连时，在防火墙里挡住它。
- 建议至少有两个发现节点。只有一个时，它下线后已有的直连还在，但成员重启或断线后无法重新会合。
- 增减发现节点后，对每个成员执行 `hb easytier apply <设备>`。逐台进行，确认上一台恢复后再继续。
- 网络密钥首次部署时自动生成，存在舰队机密里。
- 成员默认绑定物理网卡，不受 Clash TUN 影响。
- 默认使用三个第三方的公共 STUN 服务，它们可能失效，对方也能看到设备的公网地址。建议用 `stun = ["198.51.100.7:3478"]` 换成你信任的。

| 参数 | 含义 |
| --- | --- |
| `ip` | 成员的虚拟地址，不能重复 |
| `hub`、`public_ip` | 发现节点及其公网地址。同时写 `ip` 时，这台设备既是成员又是发现节点 |
| `port` | 监听端口，默认 11010 |
| `p2p` | `false` 表示不打洞与别人直连，经发现节点中转。适合直连比中转还慢的机器。它兼任发现节点时，成员仍会按公网地址连它 |
| `tcp_punch` | `false` 关闭 TCP 打洞。开着全局代理的机器会把代理出口当成自己的公网地址，应当关闭 |
| `stun` | 自定义 STUN 地址 |
| `version`、`sha256` | 改用其他版本。`sha256` 是该设备平台发布包（zip）的 SHA-256，必须一起写 |

要让 `hb` 的连接也走它，给机器加一条线路，地址写它的虚拟地址，要求 `easytier` 角色：

```toml
[nodes.mac-arm]
routes = [
  { name = "ssh", type = "ssh", host = "mac-arm" },
  { name = "easytier", type = "ssh", host = "10.144.0.2", requires_role = "easytier" },
]
```

### macOS 成员

安装系统服务需要一次管理员密码。先在控制端执行：

```bash
hb easytier bootstrap mac-arm
```

它会打印一行 `sudo sh …`，到那台 Mac 的终端里运行。之后 `hb role change` 不再需要密码。这个脚本只为当前用户免密放行一个由 root 拥有的程序，它只接受登记过哈希的 EasyTier 文件和固定的参数。EasyTier 升级后要重新执行一次。

macOS 上的 Tailscale 不会经 EasyTier 的虚拟网卡收发数据，所以那里只有直接访问虚拟地址的连接（例如上面的 `easytier` 线路）才受益。

## 端口守护

有些 NAT 会让一个 UDP 端口在用一段时间后收不到回包，直连退回中转，换一个端口就能恢复。`punch-guard` 定时检查指定的设备能否直连，不能时换一个端口并重启 `tailscaled`。60 秒内仍不能直连，就恢复原来的端口。

```toml
[role_params.ctl-linux.punch-guard]
peers = ["mac-arm"]             # 应当能直连的 Tailscale 设备
cooldown = 1800                 # 两次更换至少间隔的秒数，连续失败时逐次翻倍
relay_ms = 100                  # EasyTier 中转的延迟超过这个毫秒数才算故障
switch_port = true              # false：只诊断和修复 EasyTier 的 STUN，不换 tailscaled 端口
```

```bash
hb punch-guard probe ctl-linux          # 只查看候选端口，不改动
hb punch-guard install ctl-linux
hb punch-guard status
hb punch-guard uninstall ctl-linux
```

Tailscale 走 EasyTier 时，`tailscale ping` 总显示虚拟地址，看不出 EasyTier 是否在中转。守护会再查 EasyTier 的对端状态：

- 本机测不出 NAT 类型，且登记的 STUN 只剩不到两台有回包：换用有回包的公共 STUN 并重启 EasyTier，60 秒内仍测不出就恢复。修复只改设备上的服务，之后要把新地址登记到 `[role_params.<设备>.easytier].stun`。
- 对端测不出 NAT 类型：只给出诊断，不动本机。需要在那一侧也安装守护。
- 其他情况按端口失效处理。

`hb punch-guard status` 显示诊断结论和每次修复的结果。守护只支持 Linux，macOS 成员的 STUN 失效时要手动更换。

换端口只应在端口会失效的那一侧启用。对面的端口没有问题时，在那里安装要设 `switch_port = false`，否则会换掉正确的端口。
