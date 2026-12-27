# 配置、机密与备份

舰队的设置都在一个 Git 仓库里，每个节点有一份检出：`~/.config/hb/fleet/`。主要文件是 `fleet.toml`，完整的示例见 [`examples/fleet/fleet.toml`](../examples/fleet/fleet.toml)。

这个仓库必须是私有的。原因和保护办法见 [SECURITY.md](../SECURITY.md)。

## 修改配置

```bash
hb config show                          # 查看
hb config edit                          # 用编辑器修改，保存时校验
hb config set nodes.mac-arm.maintenance true
hb config unset nodes.mac-arm.maintenance
hb config publish -m "调整线路"          # 直接改过文件后，用它提交并分发
```

写入时严格校验，字段写错会拒绝。读取时遇到不认识的字段只警告并忽略，所以新旧版本的 `hb` 可以同时使用一份配置。

发布的过程是：提交、推送到远端主线、通知各节点、节点自己拉取并应用。离线的节点由守护进程继续重试。

```bash
hb config status                        # 本机版本、拉取错误和未送达的通知
hb config pull                          # 立即拉取并应用
hb config log
hb config rollback "2 days ago"
```

## 开关

四个开关按“全局、agent、节点、节点上的 agent”的顺序逐层覆盖，越具体越优先：

```toml
[defaults]
yolo = true                     # agent 免审批
restore = true                  # 重启后恢复会话
hc_wrap = true                  # 把 agent 放进 hc 持久终端

[agents.codex]
extra_args = ["--search"]       # 启动时附加的参数

[nodes.mac-arm]
yolo = true

[nodes.mac-arm.agents.claude]
yolo = false
```

```bash
hb set all yolo off
hb set mac-arm yolo on --agent codex
hb set mac-arm yolo inherit             # 删除覆盖，恢复继承
```

## 常用的段落

| 段落 | 内容 | 说明 |
| --- | --- | --- |
| `[fleet]` | 配置仓库的地址 | 用 `hb config remote` 设置 |
| `[nodes.<名>]`、`[ssh_hosts.<名>]` | 机器、线路、角色和服务 | [连接方式](connections.md)、[角色](roles.md) |
| `[role_params.<名>.<角色>]` | 角色的参数 | [角色](roles.md) |
| `[node_aliases]`、`[session_aliases]` | 显示名 | [看板](board.md) |
| `[sessions.<名>]` | 会话挂载 | [远程会话](sessions.md) |
| `[agents.<名>]` | agent 的设置 | [agent 与会话](agents.md) |
| `[work]` | 工作树和需求编号的约定 | [工作台](worktrees.md) |
| `[monitor]`、`[traffic]`、`[ssh_logins]` | 采样间隔和告警阈值 | [监视](monitoring.md) |
| `[patrol]`、`[residue]` | 定时巡检和残留扫描 | [角色](roles.md#巡检与权限回收) |
| `[clash]`、`[clash_compose]` | Clash 配置 | [Clash 网络配置](clash-network.md) |
| `[ext.<名>]` | 扩展登记 | [扩展](extensions.md) |

每台机器自己的身份在 `~/.config/hb/node.toml`，不进仓库。用 `hb node` 查看，用 `hb node --name <节点名>` 改名。

给已登记的节点改名时，要连同所有引用一起改：

```bash
hb fleet rename mac-arm mac-new             # 预览
hb fleet rename mac-arm mac-new --apply
```

再到那台机器上执行 `hb node --name mac-new`。

## 机密

机密用 [age](https://github.com/FiloSottile/age) 加密，以 `secrets.age` 保存在配置仓库里，随配置一起同步。没有安装 age 时，`hb` 会从它的官方 Release 下载。

```bash
hb secret init                              # 生成私钥并登记公钥
echo token | hb secret set gitlab-token:git.example.com
hb secret list
hb secret get gitlab-token:git.example.com
```

- 私钥在 `~/.config/hb/age.key`，**不会提交到仓库**。把它的内容保存到密码管理器，丢失后所有机密都无法解开。
- `hb secret escrow` 用口令加密私钥，存进配置仓库。新机器用 `hb secret recover` 输入口令取回。口令要足够长，因为仓库泄露后对方可以离线猜测。
- 需要解密的机器声明 `secrets` 角色，数量越少越好。
- 可以让一个节点只拿到自己的机密：给它写上 `secret_recipient`（这台节点自己的 age 公钥），`hb` 会在下一次写入机密时另外生成一份只含它自己内容的加密文件。这份内容来自扩展登记的 `node_secrets` 段，见 [扩展](extensions.md)；没有这样的扩展时，它是空的。

## GitHub Deploy Key

配置仓库在 GitHub 上时，每个节点使用自己的 Deploy Key 拉取，不依赖你的个人密钥。私钥只留在节点上。

```bash
hb fleet github-keys                        # 查看要新增或修改哪些
hb fleet github-keys --apply
hb fleet github-keys --apply --revoke       # 同时吊销不属于任何节点的旧 key
```

- 控制端的 key 可以写，其他节点只读。要同时满足两条才算控制端：配置里声明了 `controller` 角色，机器上执行过 `hb promote`。
- 接入新机器、增减控制端时自动对账。
- 需要控制端装好 `gh` 并登录，账号对仓库有管理权限。
- `[fleet].source` 可以再登记一个源码仓库，节点会多一把只读的 key。一般用不到，因为 `hb upgrade` 从公开的 Release 下载。

`hb gh status` 列出各设备 `gh` 的登录账号、权限范围和过期时间。

## 备份

配置仓库本身就有完整历史。还可以用 [rclone](https://rclone.org) 再存一份到别处：

```toml
[backup]
targets = ["r2:example-backup"]     # rclone 的远端路径，可以有多个
keep = 30                           # 保留多少份
```

```bash
hb backup push
hb backup status
hb backup restore --from r2:example-backup
```

控制端的守护进程每天备份一次。机密在备份里仍是加密的，age 私钥不在其中，要另外保管。

## 目录

| 路径 | 内容 | 环境变量 |
| --- | --- | --- |
| `~/.config/hb/` | 本机身份、age 私钥，以及 `fleet/` 配置仓库 | `HB_CONFIG_DIR` |
| `~/.local/state/hb/` | 状态、缓存和日志 | `HB_STATE_DIR` |
| `~/.local/share/hb/ext/` | 扩展 | `HB_EXT_DIR` |

想试验又不影响正在使用的配置时，把这几个变量指到临时目录。
