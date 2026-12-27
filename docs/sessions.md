# 远程会话

装了 Herdr 的机器各自运行自己的 Herdr 服务。你可以把其他机器上的会话挂到本机窗口的侧栏，像操作本机工作区一样操作它们。

## 新建和打开

```bash
hb session ls                           # 本机与远端的会话
hb session new work                     # 在本机新建
hb session new dev --on mac-arm --mount work    # 在 mac-arm 上新建，并挂到本机的 work
hb herdr work                           # 打开 work，侧栏带上它挂载的会话
```

在看板“会话 › 会话”里：

- 在本机会话上按 `m`，勾选要挂载的机器和会话，按 `a` 保存。
- 在远程会话上按 `m`，把它加入当前会话的挂载列表。
- 在远程会话上按 `Enter`，选择打开方式：复制命令、新终端窗口，或 herdr-app 的新标签。

要让一台机器的命名会话出现在控制端侧栏，写进配置后执行 `hb fleet sync`：

```toml
[nodes.mac-arm]
herdr_sessions = ["dev"]
```

`hb fleet sync` 会停用各节点 `default` 会话在侧栏的旧入口。`default` 仍可以在看板里打开。

## 挂载配置

```toml
[sessions.work]
node = "ctl-linux"                      # 这份配置属于哪台机器的 work 窗口
machines = ["mac-arm/dev"]              # 写作 节点/会话

[session_aliases]
"mac-arm/dev" = "开发"                  # 侧栏显示的名字
```

也可以用命令设置：

```bash
hb session-machines work mac-arm/dev
hb session-machines work --show
hb session mount mac-arm/dev --window work
```

- `node` 在保存时自动写入。别的机器上恰好同名的窗口不会使用这份配置。
- 节点改名或别名变化后，守护进程自动更新侧栏，不用重开窗口。
- `hb doctor` 会报告失效的挂载。

## 为挂载选择线路

每个挂载可以单独选线路，不影响其他连接：

```bash
hb session-route work                               # 查看
hb session-route work mac-arm/dev --probe           # 测量全部候选
hb session-route work mac-arm/dev via:vps-a         # 固定经 vps-a
hb session-route work mac-arm/dev auto              # 恢复自动
```

在挂载页选中会话后按 `r` 也能选择。固定线路的挂载使用 `~/.ssh/hf_config` 里单独的条目，主机公钥仍按原来的登记校验。

## 管理会话

```bash
hb session rename mac-arm/dev 开发       # 只改显示名
hb session stop mac-arm/dev
hb session restart mac-arm/dev
hb session delete mac-arm/dev           # 停止并删除，同时清理挂载和别名
```

`stop`、`restart` 和 `delete` 影响正在使用这个会话的所有人，先确认里面没有要保留的工作。
