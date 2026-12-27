# 监视：资源、登录与流量

三项监视都只读取数据，不改设备上的程序。结果显示在看板的“用量”分组，超过阈值时出现在总览里。

## 资源

控制端默认每 60 秒采样一次 CPU、负载、内存和磁盘。

```bash
hb monitor              # 最近一次采样；有告警时退出码为 1
hb monitor --now        # 立即采样
```

```toml
[monitor]
enabled = true          # false 关闭定时采样，看板里仍可手动采样
interval = 60           # 秒，最小 30
disk_warn = 85          # 磁盘已用百分比：警告、错误
disk_error = 95
disk_free_gb = 5        # 剩余低于此值也警告
memory_warn = 90
memory_error = 97
cpu_warn = 90           # 连续 cpu_samples 次不低于此值才警告
cpu_samples = 5
```

## SSH 登录

统计各设备的 SSH 登录次数、来源和 SSH 占用的内存，用来发现过于频繁的登录。它不限制登录，也不改 sshd、防火墙或授权。

内存分三项：sshd 进程、会话里的程序，以及登录结束后没有释放的内核资源。旧内核上频繁登录会让第三项持续上涨，只看进程发现不了。

```bash
hb ssh logins                           # 各设备摘要
hb ssh logins vps-a --days 30           # 来源和每日趋势
hb ssh logins vps-a --refresh           # 立即读取
hb ssh logins vps-a --install           # 在设备上安装统计
hb ssh logins vps-a --uninstall         # 停止统计，保留数据
```

```toml
[ssh_logins]
enabled = true
interval = 600          # 控制端读取的间隔，秒，最小 300
per_hour = 120          # 同一密钥一小时内超过此次数时提醒
percpu = 10             # 内核 Percpu 超过总内存的百分比时提醒
```

- 设备上由 systemd 定时器每 5 分钟读一次登录日志，只存汇总，保留约 70 天。不记录执行过的命令，公钥只存指纹。
- 没有 systemd 的容器和 macOS 不装定时器，由控制端读取时统计。
- 读不到登录日志的设备显示“无数据”，不显示为 0。

## VPS 流量

很多 VPS 按月限制流量。登记后，`hb` 统计本计费周期的用量：

```toml
[role_params.vps-a.traffic]
quota_gb = 1000         # 每期额度，1 GB = 1000³ 字节；不写则只统计，不告警
reset_day = 5           # 每月几号重置，1 到 28
mode = "sum"            # out 只算出站，sum 出入相加，max 取大者
interface = "eth0"      # 不写则取默认路由所在的网卡

[traffic]
enabled = true
interval = 600          # 控制端读取的间隔，秒，最小 60
warn = 80               # 已用百分比：警告、错误
error = 95
```

```bash
hb traffic install vps-a        # 安装定时器，从现在开始累计
hb traffic                      # 最近一次读取；有告警时退出码为 1
hb traffic --refresh            # 先立即读取
hb traffic status vps-a         # 设备上的定时器和每日用量
hb traffic uninstall vps-a      # 移除定时器，保留累计数据
```

安装之前的用量不会计入。服务商面板上已经有用量时，用它校准一次：

```bash
hb traffic calibrate vps-a 420           # 面板显示本期已用 420 GB
```

校准只影响本期。改 `reset_day` 立即生效，改 `interface` 后要重新安装。

### 代理订阅的额度

配置了 `[clash_compose]` 时，流量页最后一行显示上游订阅的已用、总额和到期日。数据来自下载订阅时的响应头，缓存超过 6 小时才重新下载。阈值沿用 `[traffic]` 的 `warn` 和 `error`，剩余 7 天内到期时警告。见 [Clash 网络配置](clash-network.md#按设备合成完整配置)。
