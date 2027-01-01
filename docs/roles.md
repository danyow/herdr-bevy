# 角色

每台机器用一组角色说明自己负责什么。`hb` 按角色决定要装什么、检查什么、能登录哪里，并报告实际情况与声明的差异。

```toml
[nodes.ctl-linux]
form = "pc"                     # 形态：pc、vps 或 container
roles = ["controller", "secrets", "workstation", "docker-host", "agent-sub"]
```

- `form` 是它是什么，只能有一个。`roles` 是它负责什么，可以有多个。
- `[nodes]` 里的机器装了 `hb`，`[ssh_hosts]` 里的只用 SSH 管理。有些角色只适用于其中一种。
- `tags` 只是备注，不影响行为。

## 日常使用

```bash
hb role ls                      # 全部角色和方案
hb role show mac-arm            # 一台机器的角色、依赖和参数
hb role check                   # 连接各台机器，只读核对
hb role check --static          # 只核对配置，不连接
hb role plan mac-arm            # 列出要处理的步骤
hb role init mac-arm            # 预览自动处理
hb role init mac-arm --apply
```

增删角色：

```bash
hb role change mac-arm --add github-cli                         # 预览
hb role change mac-arm --add github-cli --apply --confirm
hb role change mac-arm --remove github-cli --apply --confirm
```

- `change` 先检查阻止条件，再安装或停用组件，核对通过后才写入声明。中途失败时声明不变。
- 移除角色默认保留数据卷、登录态和项目目录。别的角色还在用的组件不会卸载。
- `hb role add`、`rm`、`set` 只改声明，不动设备。

核对结果有五种：

| 结果 | 含义 |
| --- | --- |
| `ok` | 一致 |
| `drift` | 有偏差 |
| `missing` | 缺少 |
| `unknown` | 连不上，无法判断 |
| `blocked` | 主机公钥不符等安全问题，必须由人处理 |

`hb role map docker-host` 查看一个角色对应的命令、组件和资源，参数也可以是命令名或资源名。看板“机器”分组的“设备角色”和“功能对照”是同样的内容。

## 角色列表

以 `hb role ls` 的输出为准。

| 分组 | 角色 | 用途 |
| --- | --- | --- |
| 基础 | `member`、`ssh-target` | 装了 `hb` 的机器、纯 SSH 机器。按登记方式自动获得 |
| 基础 | `disk-care` | 限制系统日志总量，每周清理缓存和旧镜像 |
| 控制 | `controller` | 长期控制端，要求同时有 `secrets` |
| 控制 | `temp-controller` | 临时控制端，见下文 |
| 控制 | `secrets`、`backup` | 持有机密私钥、执行[备份](configuration.md#备份) |
| 工作 | `workstation` | 人使用的机器，运行 Herdr |
| 工作 | `workspace` | 提供项目目录，见下文 |
| 工作 | `desktop-client`、`desktop-tools`、`desktop-terminal-client` | [桌面](desktops.md#权限)的使用和工具 |
| 工作 | `mobile` | [不装 hb 的 SSH 客户端](ssh-access.md#不装-hb-的客户端) |
| Agent | `agent-sub`、`agent-custom` | agent 直接登录订阅、认证由你自己配置 |
| Agent | `agent-skills`、`agent-rules`、`github-cli` | 技能手册、[工作区入口](worktrees.md)、`gh` |
| Agent | `workspace-mount`、`workspace-hc` | 使用别处的项目目录，见下文 |
| 网络 | `tailnet`、`tailnet-connector` | 接入 Tailscale、提供 App Connector |
| 网络 | `tailnet-derp`、`easytier` | [自建 DERP 与 EasyTier](tailnet-derp.md) |
| 网络 | `tailnet-gateway`、`mesh-exit`、`clash-client` | [Clash 网络配置](clash-network.md) |
| 网络 | `jump`、`transit`、`wg-peer` | 固定跳板、允许中转、持有 WireGuard 隧道 |
| 网络 | `latency-probe` | 参与[延迟矩阵](connection-latency.md) |
| 容器 | `docker-host` | 承载容器 |
| 服务 | `desktop`、`android` | [Chromium 桌面](desktops.md#chromium-桌面)、Waydroid 桌面 |

常用组合做成了方案（profile），写 `profile = "desktop-sub-hc"` 等于写出它包含的角色。`hb role ls` 的末尾列出全部方案。

## 工作区

agent 可以在一台机器上运行，而项目目录在另一台。提供目录的机器声明 `workspace`，使用的机器二选一：

| 角色 | 方式 |
| --- | --- |
| `workspace-mount` | 把目录挂载到本机（`sshfs`，同一宿主机上可用 `bind`） |
| `workspace-hc` | 不挂载，只能经 `hc` 在远端执行命令和读写文件 |

```toml
[nodes.box-mnt]
form = "container"
parent = "ctl-linux"
roles = ["workspace"]
workspace = { provides = ["/srv/work"] }

[nodes.mac-arm]
roles = ["workstation", "agent-sub", "workspace-mount"]
workspace = { source = "box-mnt", paths = ["/srv/work"], mount = "sshfs" }
```

- 本机路径和来源不同时，用 `remote_paths = { "/Users/alice/work" = "/srv/work" }` 对应。
- 有多个来源时改用数组 `[[nodes.<名>.workspace.sources]]`，每项各写 `source`、`via`、`paths`。
- `paths` 不是权限边界。使用的机器能以提供方的登录用户执行命令，读写该用户能访问的所有文件。要限制范围，就让一个容器只挂载需要共享的目录，由它声明 `workspace`。

`deploy/workspace` 有一个可以直接使用的工作区容器，见它的 [README](../deploy/workspace/README.md)。

## agent 命令行

agent 角色要求 `claude`、`codex`、`agy`、`dsh` 装在当前用户能写的位置，这样它们才能自己更新。装在只读位置会报 `drift`，`hb role init` 会在 `~/.local` 装一份。登录由你自己完成，`hb` 只检查登录态是否存在，不读取内容。

## 临时控制端

`temp-controller` 用于短期顶替，例如长期控制端正在重装。它能登录全部机器，但不得持有 age 私钥。

```bash
hb role temp ls                                                      # 有哪些临时控制端、为什么开着
hb role temp on laptop --reason "vps-a 重装" --until "vps-a 恢复"    # 预览；加 --apply 执行
hb role temp off laptop                                              # 预览；加 --apply 执行
```

看板的机器页按 `t` 也能切换。

- 只有长期控制端能操作，有 SSH 授权策略时要在运维端执行。临时控制端不能给自己续期，也不能打开别的机器。这项检查在命令里；能直接改配置仓库的人不受它限制。
- 打开时必须写原因和撤除条件，存在 `[role_params.<名>.temp-controller]` 的 `reason` 和 `retire_when`。没有关闭时，看板总览会一直提醒。
- 关闭前 `hb` 会确认还有健康的长期控制端。关闭会移除角色，收回 SSH 授权、控制端公钥和 Deploy Key，再到设备上取消控制端并回读确认。
- 设备离线时不能打开。关闭时先收回授权，设备上的步骤会报告为未完成；等它上线后再执行一次 `off`。

## 参数

需要配置的角色从 `[role_params.<机器>.<角色>]` 读取参数。必填的缺少时报错，不会猜测。

```toml
[role_params.vps-a.disk-care]           # 都可以省略
journal_max = "300M"                    # 系统日志的上限
images = ["registry.example.com/chromium-desktop"]      # 只清理这些仓库里没有使用的旧镜像
```

其他角色的参数见各自的文档。

## 巡检与权限回收

角色说明“应该有什么”，巡检找出“实际多了什么”。

```toml
[patrol]
enabled = true          # 控制端定时巡检，结果进看板总览
interval = 3600         # 秒，最小 300
```

```bash
hb role audit           # 超出角色的权限
hb role patrol          # 立即巡检一次
hb role revoke mac-arm  # 预览收回多余的控制端身份，加 --apply 执行
```

巡检只报告，不自动回收。它还会核对各节点的配置仓库：有未提交的改动、本地提交不在主线，或发布 15 分钟后仍然落后，都会提示。

收回权限不等于密钥失效。age 私钥或令牌可能已被复制，发现越权时要更换它们。

### 残留

残留是机器上不属于任何当前角色的容器、卷、镜像和单元。

```bash
hb role residue vps-a                                   # 只读盘点
hb role clean vps-a container:old-app                   # 预览
hb role clean vps-a container:old-app --apply
hb role ignore vps-a container:legacy-blog --reason "手工维护的旧站点"
hb role ignore vps-a container:legacy-blog --off         # 取消标记
```

- 只清理你写明的资源，不做批量匹配。运行中的容器、仍被引用的卷和镜像都会拒绝。
- 删除卷要另加 `--purge`，并用 `--confirm-device` 再写一遍机器名。

完整扫描会替换本地盘点快照，单台扫描保留其他在册设备的记录。设备离线或维护时保留错误，退役和改名后旧登记名不再显示。使用 `--draft` 试算不改写正式快照。已登记服务和容器节点挂载的卷随容器受保护，纯 SSH 主机只有扩展状态时也不视为遗留成员。

开发和回滚容器仍在保留期内时，用 `hb role ignore <设备> container:<名字> --reason "项目回滚备用" --until YYYY-MM-DD` 指明最后保留日。到期后再次扫描会恢复判定，超过 `stopped_days` 的停止容器进入复核清单。没有明确期限时保留并人工复核，盘点不会自动删除。

定时扫描默认关闭：

```toml
[residue]
enabled = true
interval = 86400        # 秒，最小 3600
disk_percent = 85       # 磁盘、内存占用超过时提醒
memory_percent = 90
stopped_days = 14       # 停止多久的容器算残留
```

rootless Podman 的容器要另外登记名字前缀，只统计数量，不参与清理：

```toml
[residue.inventory.nas]
podman_prefix = "app-"
```

## 自定义角色

在配置仓库的 `roles.d/*.toml` 里可以增加角色和方案，不需要改代码：

```toml
# roles.d/media.toml
[roles.media]
group = "服务"
summary = "媒体库"
requires = ["docker-host"]
services = ["media"]            # 声明了角色的机器要登记这个服务

[profiles]
media-box = ["docker-host", "media"]
```

只能新增，与内置角色重名会报错。全部字段见 [扩展](extensions.md#角色)。

内置角色的定义在 `crates/hf/assets/role-catalog.toml`。

## 新组件接入清单

给 `hb` 增加组件时逐条核对，尤其是会自己更新的 agent 命令行。

1. **判断它属于核心还是扩展。** 从上到下，命中即止：

   | 情况 | 归属 |
   | --- | --- |
   | 只是把已有的服务和检查组合成一个角色 | 不写代码，用 `roles.d/` |
   | 只对你自己的机器、账号或业务有意义 | [扩展](extensions.md)，放在你自己的仓库 |
   | 依赖某个特定服务商或自建服务，多数人不会安装 | 扩展 |
   | 核心提供一个通用的扩展点就能实现 | 核心加扩展点，具体实现放扩展 |
   | 多数舰队都用得上，能在虚构舰队上测试，不需要真实账号 | 核心 |

   拿不准时先写成扩展。扩展以后并入核心容易，核心功能移出去很难。

2. **用官方的安装方式，装到用户可写的目录。** agent 命令行装到 `~/.local`，由它自己更新。新增一个要同时改这几处：
   - `crates/hf/assets/agent-cli.sh`；
   - `roles.rs` 的 `AGENT_CLIS`，只有 npm 包的还有 `NPM_CLIS`；
   - `role_apply.rs` 的 `AGENT_CLI_TOOLS`；
   - `role-catalog.toml` 的组件和角色。

   不要往镜像里新增全局安装的 agent。镜像里已有的固定版本只作后备。

3. **检查要能发现“装得不对”。** 不能只看命令在不在：解析它的真实路径，没装报 `missing`，所在目录不可写报 `drift`，并让 `hb role init` 能修复。不要只认 `~/.local/bin`，用户可写的其他位置也算。

4. **安装可以重复执行。** 远程安装会因断线中断。脚本先判断是否已经装好，重新执行不能出错。下载失败时说明下一步怎么办。家目录剩余不足 1G 时不安装。

5. **考虑容器。** 仓库里的容器根文件系统只读，以 uid 1000 运行，只能写家目录卷。临时文件写到 `TMPDIR`，不要写死 `/tmp`，它是很小的内存盘。SSH 会话不继承 Dockerfile 的 `ENV`，需要的变量要同时写进 `sshd_config` 的 `SetEnv`。

6. **移除要写清楚。** 在 `role-catalog.toml` 写明停用时做什么、保留什么。默认保留数据。

7. **测试不留残留。** 用 `crates/hf-testkit` 的沙盒，见 [测试](testing.md)。
