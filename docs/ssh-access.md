# SSH 授权

`hb` 可以统一管理舰队里“谁能登录谁”。规则只有一条：**A 的某个角色允许登录 B，A 就能登录 B。** 要收紧一台机器，改它的角色；出了事，用隔离。

这是可选功能。不启用时，SSH 授权仍由你自己维护，只有控制端的公钥会加到各节点。

## 术语

- **运维端**：带 `secrets` 角色、持有舰队 age 私钥的控制端。只有它能修改授权。
- **策略**：一份签过名的授权清单，存在配置仓库里。每台机器只接受签名正确、版本不倒退的策略。
- **接收端**：可以被登录的机器。`hb` 只改写它 `authorized_keys` 里自己的区块，你手写的条目不动。

## 哪些角色能登录哪里

| 角色 | 能登录 |
| --- | --- |
| `controller`、`temp-controller`、`workstation` | 全部机器 |
| `workspace-hc`、`workspace-mount` | 只有 `workspace.source` 指定的工作区 |
| `mobile` | 带 `workstation` 角色的机器 |
| 其他角色 | 不能登录别的机器 |

这张表来自角色目录的 `ssh` 字段。

## 启用

开始之前，先确认你有不依赖 SSH 的入口，例如服务商的网页控制台或显示器键盘。授权写错时要靠它恢复。

1. 在运维端生成签名密钥和运维密钥。两把私钥都加密后存进配置仓库：

   ```bash
   hb ssh init
   ```

2. 逐台登记接收端。先预览，核对账户和指纹后再执行：

   ```bash
   hb ssh adopt mac-arm
   hb ssh adopt mac-arm --apply
   ```

   它会在目标机上固定策略的签名公钥，并把运维公钥加到 `authorized_keys` 里 `hb` 不管理的部分。这样即使策略写错，运维端也能连上去修正。

3. 在要发起登录的机器上生成它自己的密钥，把输出的公钥交给运维端登记：

   ```bash
   hb ssh key                                              # 在 mac-arm 上
   hb ssh enroll mac-arm --public-key ~/mac-arm.pub        # 在运维端
   ```

   只用 SSH 管理的机器没有 `hb`，登记时写明账户和从控制台取得的主机公钥：

   ```bash
   hb ssh enroll vps-a --account root --host-keys ~/vps-a-host.pub
   ```

4. 预览，暂存到各台机器，测试通过后启用：

   ```bash
   hb ssh plan --activate
   hb ssh apply
   hb ssh test vps-a                 # 在发起登录的机器上
   hb ssh apply --activate
   hb ssh status
   ```

启用后，在运维端执行 `hb fleet provision` 会给新机器自动完成第 2 步。

## 日常变更

- 在运维端用 `hb role change` 等命令改角色后，这台机器的授权随之更新。
- 改了线路、跳板或多台机器的角色时，`hb ssh status` 会提示不一致。预览后再同步：

  ```bash
  hb ssh sync
  hb ssh sync --apply
  ```

### 经跳板的授权

目标有一条经跳板的线路时，能登录目标但不能登录跳板的机器，会在跳板上得到一条**只能转发**的授权。它只能连到登记过的地址和端口，不能开 shell。

### 不装 hb 的客户端

平板、手机上的 SSH 客户端可以登记为外部发起端。它们只能登录别人，不接受登录：

```bash
hb ssh external add tablet --alias 平板 --role mobile --public-key -     # 从标准输入粘贴公钥
hb ssh external list
hb ssh external remove tablet
```

只接受 Ed25519 公钥。不要把这类公钥手工加到 `authorized_keys`，手工条目不受角色约束，也不会被隔离撤下。

支持扫码配对的客户端（例如 Whip）不用粘贴公钥。扫码后，在终端核对 6 位校验码：

```bash
hb ssh external pair tablet --alias 平板 --target ctl-linux
```

### 更换密钥

```bash
hb ssh key --new                                # 在 mac-arm 上生成新密钥
hb ssh rotate mac-arm ~/mac-arm-new.pub         # 在运维端登记
hb ssh test vps-a --fingerprint SHA256:...      # 在 mac-arm 上确认新密钥可用
hb ssh revoke mac-arm SHA256:...                # 在运维端撤销旧密钥
```

## 隔离一台机器

机器丢失或疑似被入侵时，按需要选择级别：

| 级别 | 效果 |
| --- | --- |
| `keys` | 撤下它的公钥，也不再允许别人登录它 |
| `sessions` | 另外断开 `hb` 管理的现有连接、桌面转发和登记过的反向隧道 |
| `network` | 另外从外部切断网络，需要先接入下文的控制接口 |

```bash
hb ssh plan --isolate vps-a --level sessions                                # 预览影响
hb ssh isolate vps-a --level sessions --reason "异常登录" --apply
hb ssh retry vps-a                                                          # 重试没有送达的机器
```

- 手工建立的连接、别的 SSH 账号和 Tailscale SSH 不在 `hb` 的管理范围内，会列为待核对项。
- 隔离撤不回对方已经复制走的私钥和令牌。相关的机密要另外更换。

恢复前，先从控制台确认机器干净，再重新登记它的公钥：

```bash
hb ssh recover vps-a --public-key ~/vps-a-new.pub --host-keys ~/vps-a-host.pub --verified
```

### 接入外部控制接口

`network` 级别需要一个不依赖这台机器的控制点。支持 Tailscale 的管理接口，或你自己写的程序：

```bash
hb ssh credentials-init                                 # 单独的加密身份，私钥另存到密码管理器
hb ssh credential-set tailscale                         # 粘贴 API 令牌
hb ssh bind vps-a tailnet tailscale nExampleDevice1 --approval-checked
```

自己写的程序登记在运维端的 `ssh-adapters.json`（名字对应可执行文件的绝对路径），用 `hb ssh bind … external 资源 --adapter 名字` 绑定。它从标准输入收到一个 JSON 对象，其中 `action` 是 `read`、`isolate` 或 `restore`；向标准输出返回同一个 `resource` 和布尔值 `isolated`。

没有接口时，在服务商控制台手工断网，再登记你看到的结果：

```bash
hb ssh acknowledge vps-a direct --evidence "控制台确认已断网"
```

## 备用机：凭手机动态码临时进入

有些设备平时不应该能登录别的机器，例如公用电脑，但偶尔要拿它救急。把它登记成备用机后，在它上面输对手机动态码，就能从机器列表里选一台登录。

```bash
hb ssh standby mac-arm --setup            # 在长期控制端上执行：扫二维码绑定手机，启用入口
hb standby                                # 在备用机上执行：输入 6 位码，选择机器
hb ssh standby mac-arm                    # 查看状态；hb ssh status 也会列出
hb ssh standby mac-arm --setup --rebind   # 换手机
hb ssh standby mac-arm --off              # 停用
```

- 手机上用任何通用的验证器（TOTP）都行，例如谷歌验证器。
- 登录之后输入 `exit` 回到列表，在列表里按 `q` 退出。单次最长 2 小时，列表和命令行空闲 15 分钟自动退出。
- 同一个码只能用一次。连续输错 5 次锁定 15 分钟。
- 备用机不会成为控制端，也拿不到控制端的密钥：它用一把单独的密钥连到控制端，这把密钥只能走到输码这一步，不能转发端口，而且只能从舰队配置里登记的地址登录。设备换了地址，`hb config apply` 会更新入口。
- 动态码密钥只存在执行 `--setup` 的那台控制端上。进出记录写在它的系统日志里：`journalctl -t hb-standby`。
- 设备被 `hb ssh isolate` 隔离后，入口同时失效。

> **挡不住的情况**：登录期间，如果有人正在远程看着或操作备用机的屏幕，他能看到、也能操作你打开的机器。用完就退出。

## 查看和断开连接

```bash
hb ssh sessions vps-a                               # 当前的 SSH 会话和来源
hb ssh disconnect vps-a 3                           # 预览要断开的会话
hb ssh disconnect vps-a 3 --apply --expect abc123   # 预览给出的标识，5 分钟内有效
```

共用一条 SSH 连接的通道会一起断开。登录次数的统计见 [监视](monitoring.md#ssh-登录)。

多个连接都经同一跳板时，可以复用第一段：

```toml
[nodes.ctl-linux]
ssh_reuse = ["vps-a"]           # 空闲 30 秒后释放
```

`deploy/ssh/hf-client-alive.conf` 是一份可选的 sshd 配置，用来及时清理已经断网的会话。安装前把 `Match Address` 改成自己的网段，并用 `sshd -t` 检查。

## 看板

“SSH”分组有四个页签：

- **角色矩阵**：哪种角色能登录哪种角色。
- **全部机器**：展开到每台机器的实际结果。选中后按 `Enter` 看详情。
- **管理操作**：同步、启用、登记和隔离。
- **实时会话**：查看和断开连接。
