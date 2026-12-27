# Clash 网络配置

`hb` 可以管理舰队里 Clash 客户端（Clash Verge Rev、FlClash 等使用 Mihomo 内核的程序）的配置。它解决两类问题：

- **Clash 和 Tailscale 互相干扰。** 舰队的机器名被解析成 `198.18.x.x` 这样的 fake-IP 假地址，或者 Tailnet 网段被 TUN（虚拟网卡）抢走。
- **每台设备都要手改配置。** 订阅一刷新，手写的规则就没了。

不使用 Clash 时可以跳过这一篇。

## 两种用法

| 用法 | 适合 | 命令 |
| --- | --- | --- |
| 按设备合成完整配置 | 大多数情况。上游订阅、你的规则和舰队网络合成一份 | `hb clash compose` |
| 受管覆盖层 | 继续使用客户端里现有的配置，只由 `hb` 补上网络规则 | `hb clash apply` |

两种用法共用同一份网络登记。

## 登记网络

```toml
[clash]
enabled = true

[clash.networks.tailnet]
type = "tailnet"                    # 100.64.0.0/10 和 Tailnet 的 IPv6 网段直连

[clash.networks.office]
type = "app_connector"              # 经 Tailscale App Connector 访问的域名
domains = ["*.corp.example.com"]
provider_name = "ctl-linux"         # 提供连接的 Tailscale 设备

[clash.networks.lab]
type = "tailnet_subnet"             # 经 Tailscale 子网路由访问的网段
cidrs = ["192.0.2.0/24"]
provider_name = "ctl-linux"

[clash.networks.tailscale-derp]
type = "direct"                     # 只加直连规则
patterns = ["derp*.tailscale.com"]

[clash.probes.wiki]                 # 应用配置前后用它确认网络可达
network = "office"
type = "https"
target = "https://wiki.corp.example.com"
```

- App Connector 要先在 Tailscale 管理后台登记域名和路由策略。只在设备上开启 `--advertise-connector` 是不够的，`hb` 会报告“尚未登记并学到域名路由”。
- 设备改名后 `provider_name` 会对不上。写 `provider_id`（`tailscale status --json` 里的稳定 ID）更可靠。

## 按设备合成完整配置

```toml
[clash_compose]
upstream_secret = "upstream-url"    # 上游订阅地址在机密里的键名
rules_repo = "alice/rules"          # 存放规则名单的 GitHub 仓库，可以是私有的
rules_direct = ["direct.yaml"]      # 直连名单
rules_proxy = ["proxy.yaml"]        # 走代理的名单

[clash_compose.devices.ctl-linux]
client = "verge"

[clash_compose.devices.mac-arm]
client = "flclash"
```

```bash
hb secret set upstream-url                      # 粘贴订阅地址，按 Ctrl+D 结束
hb clash compose ctl-linux                      # 合成并核对，只显示摘要
hb clash compose ctl-linux --isolated           # 再用本机内核启动一次作校验
hb clash compose ctl-linux --write ~/ctl.yaml   # 写出文件，含节点凭据
```

规则从上到下的次序是：

1. 登记的网络和 Tailnet。
2. 舰队主机的公网地址直连。
3. 你的直连名单，然后是代理名单。
4. 订阅原有的规则，最后以 `MATCH` 兜底。

其他处理：

- 订阅里的节点和策略组保持原样。`external-controller`、`secret` 等由客户端自己管理的设置会被删除。
- `client` 有三种。`verge` 完整保留；`flclash` 去掉只在 Linux 上有效的网卡绑定；`mobile` 不含 Tailnet 和受管网段，因为手机上通常不能同时开两个 VPN。
- 上游订阅缓存 6 小时，`--refresh` 立即重新下载。规则名单经 `gh` 读取，读取失败时使用上次的副本。
- 合成结果要通过结构核对：策略组成员和规则目标都存在，受管规则排在最前，最后一条是 `MATCH`。

### 发布成订阅地址

`hb clash publish <设备>` 把合成结果发布成一个订阅地址，客户端以后可以自己更新。它需要一个提供 `subscription` 扩展点的[扩展](extensions.md#扩展点)来存放文件。没有这样的扩展时，用 `--write` 写出文件再导入客户端。

扩展还可以提供自建节点，合成时放进单独的策略组。

### 自建节点经上游的策略组连接

```toml
[clash_compose]
self_via = "自动选择"               # 上游订阅里的一个自动选择组
self_skip = ["old-exit"]            # 可选：不放进配置的自建节点
```

设置 `self_via` 后，有公网地址的自建节点会带上 Mihomo 的 `dialer-proxy`，先经这个组再连接。不设置时直接连接。

- 只接受 `url-test`、`fallback`、`load-balance` 类型的组。组不存在，或者是手选组时，合成会报错。
- 内网地址的节点（例如 `mesh-exit`）不受影响。
- 自动选择组只测通用网址，不检查能否连到自建节点。启用之前，先逐个确认组里的节点能连上。
- 不支持 `dialer-proxy` 的客户端用不了这些节点。
- `self_skip` 用于已停用、但仍登记在订阅源里的节点。手机的 `tailnet_via` 不能引用被跳过的节点。

### 两种内网出口

以下角色让没装 Tailscale 的设备也能访问舰队，要配合 `hb clash publish` 使用：

- `tailnet-gateway`：在一台机器上运行只监听局域网地址的网关容器。同一局域网里、`client = "mobile"` 的设备经它访问 Tailnet。
- `mesh-exit`：没有公网地址的 macOS 设备，经 EasyTier 给舰队里的其他电脑当代理出口。它不允许访问所在的内网。

## 受管覆盖层

登记设备。`read_only` 只查看，`managed` 才会写入：

```toml
[clash.devices.ctl-linux]
adapter = "clash-verge"
mode = "managed"
profile = "personal"
process_mode = "systemd-system"     # api、systemd-user 或 systemd-system
guard = true                        # 订阅刷新后自动补回规则

[clash.subscriptions.main]
profile = "personal"
secret = "upstream-url"
interval_hours = 24
```

```bash
hb clash inspect                                # 查看各设备上的安装情况
hb clash import personal ~/clash-verge.yaml     # 把现有配置存成加密快照
hb clash refresh main                           # 或者从订阅刷新
hb clash preview ctl-linux                      # 查看将要改动的字段
hb config publish -m "登记 Clash 配置"
hb clash verify ctl-linux                       # 用临时内核验证，不动正式配置
hb clash apply ctl-linux
```

`apply` 只接受已经提交的配置。它先备份，再替换，然后核对：规则已加载，舰队的机器名没有解析成假地址，登记的探针能通过。任何一项失败都会恢复原配置。

手动回退：

```bash
hb clash rollback ctl-linux
hb clash rollback ctl-linux --version 2
```

覆盖层只改这几处：

- `dns.fake-ip-filter` 加上受管域名和舰队的机器名，并去掉它们的静态 `hosts`。
- `rules` 最前面加上受管域名和网段的 `DIRECT`。
- `tun.route-exclude-address` 加上受管网段。

节点、策略组和其他规则不变。`fake-ip-filter-mode` 必须是 `blacklist`，否则拒绝应用。

### 规则守护

`guard = true` 时，守护进程每 5 分钟检查一次。客户端重新生成配置导致受管规则丢失时，在当前配置上补回，保留刚刷新的节点。执行 `hb clash rollback` 后守护暂停，直到下一次 `apply`。

### 按所在网络切换

配置里有一个手选策略组（selector），在两种网络下要选不同的项时，`hb` 可以自动切换：

```toml
[clash.devices.ctl-linux]
selector = "scene"                  # 配置里已有的策略组
home_option = "home"                # 平时选这一项
office_option = "office"            # 命中下面任意一项时选这一项
office_ssids = ["Example-Office"]
office_dns_suffixes = ["corp.example.com"]
office_gateways = ["192.0.2.1"]
```

依据是 Wi-Fi 名、DNS 搜索域和默认网关。证据不足时保持不变。`hb clash scene ctl-linux` 立即重新判断。

## 看板

“网络 › 订阅”列出每台设备使用的配置：

| 按键 | 操作 |
| --- | --- |
| `a` | 合成并发布 |
| `i` | 导入到设备 |
| `v`、`c` | 显示二维码、复制地址 |
| `t`、`r` | 验证、刷新 |
| `o` | 打开受管覆盖层的子页 |

## 常见问题

**客户端是系统服务，没有写入权限。** `process_mode = "systemd-system"` 需要免密的 `sudo -n`。没有权限时 `hb` 只读并报错。

**Linux 开机后 Clash Verge 的内核没有启动。** 它的服务要用的运行目录在 `/run` 下，每次开机都会清空。声明 `clash-client` 角色后，`hb role init` 会让系统在开机时建好这个目录。

**本地网段和远端子网路由相同。** `hb` 会阻止自动应用，避免把本地流量送错地方。先改掉其中一边的网段，或者去掉这个受管网段。
