# 跳板逐段选路

经跳板连接有两段：本机到跳板，跳板到目标。`hb` 可以分别指定每一段走哪条路。

例如本机经 Tailscale 到 `vps-a`，再由 `vps-a` 直连 `ctl-linux`，打开它的桌面：

```bash
hb open ctl-linux/chromium --via vps-a --entry tailscale --egress direct
```

只想换一条路试试时，用 `--via` 就够了。要让跳板使用它自己的 Clash 或指定网卡时，才需要下文的专用账号。

## 每一段的选项

| 选项 | 第一段 `--entry`（本机到跳板） | 第二段 `--egress`（跳板到目标） |
| --- | --- | --- |
| `auto` | 用 `hb` 给跳板选出的线路（默认） | — |
| `system` | — | 按跳板的系统路由（默认） |
| `direct` | 绑定本机的上网网卡，绕开 TUN | 绑定跳板的上网网卡 |
| `clash` | 经本机的 Clash | 经跳板自己的 Clash |
| `tailscale` | 用跳板的 Tailnet 地址 | 用目标的 Tailnet 地址 |

指定的方式不通时直接报错，说明是哪一段失败，不会自动换别的路。

在看板的服务、会话或机器上按 `v`，每台跳板占一行。选中后按 `Enter` 走默认路径，按 `e` 逐段选择，按 `p` 测速。

`--stop` 按相同的参数找到并关闭转发：

```bash
hb open ctl-linux/chromium --via vps-a --entry tailscale --egress direct --stop
```

## 设置默认值

```toml
[ssh_hosts.vps-a.jump]
entry = "auto"
egress = "system"

[ssh_hosts.vps-a.jump.targets.ctl-linux]    # 只对这个目标生效
egress = "tailscale"
```

次序是：命令里指定的、对这个目标的设置、跳板的默认设置。`[nodes.<名>.jump]` 的写法相同。

## 原理

```mermaid
flowchart LR
    subgraph local["本机"]
        browser["浏览器"] --> ssh["ssh"]
    end
    subgraph jump["跳板 vps-a"]
        jsshd["sshd"] --> dial["按出站方式拨号"]
    end
    subgraph target["目标 ctl-linux"]
        tsshd["sshd"] --> app["127.0.0.1:3000"]
    end
    ssh -->|第一段| jsshd
    dial -->|第二段| tsshd
```

- 跳板只转发字节。目标的主机公钥在本机核对，私钥也只在本机使用，跳板看不到内容。
- 出站用 `system` 时，走 OpenSSH 自带的 `ProxyJump` 或 `ssh -W`，跳板上不需要安装任何东西。
- 其他出站方式要由跳板自己选择网卡或代理，所以在跳板上运行 `hb jump-relay`。

## 让跳板使用自己的出口

给跳板建一个专用账号，它只能执行 `hb jump-relay`，不能登录 shell。

1. 在跳板上把 `hb` 放到管理员维护的位置，例如 `/opt/hf-jump-relay/bin/hb`。从 [Release](https://github.com/danyow/herdr-bevy/releases) 下载对应平台的文件即可，没有其他依赖。

2. 写授权文件 `/etc/hf/jump-relay.toml`，属主是 root，专用账号可读。没有列出的目标和出站方式都会被拒绝：

   ```toml
   # jump-relay.toml
   clash_proxy = "http://127.0.0.1:7897"           # 跳板自己的 Clash
   # tailscale_proxy = "socks5://127.0.0.1:1055"   # 跳板的 Tailscale 是用户态模式时才需要

   [targets.ctl-linux]
   system = { host = "192.0.2.10", port = 22 }
   direct = { host = "192.0.2.10", port = 22 }
   clash = { host = "192.0.2.10", port = 22 }
   tailscale = { host = "ctl-linux.tailnet.example.net", port = 22 }
   ```

   ```bash
   hb jump-relay --check
   ```

3. 新建账号 `hf-relay`，把有权使用跳板的公钥放进它的 `authorized_keys`，再加一段 sshd 配置：

   ```text
   Match User hf-relay
       AuthenticationMethods publickey
       DisableForwarding yes
       PermitTTY no
       PermitUserRC no
       ForceCommand /opt/hf-jump-relay/bin/hb jump-relay
   ```

   保留一个已登录的会话，用 `sshd -t` 检查后再重载。

4. 在舰队配置里登记账号：

   ```toml
   [ssh_hosts.vps-a.jump]
   relay_user = "hf-relay"
   egress = "clash"
   ```

5. 先在看板里用 `p` 测一次，确认可用。

## 用在会话上

远程会话选了一次性线路时，`hb` 把选择放在环境变量里，只影响这一次启动的程序。复制出来的命令可以在任意终端执行：

```bash
env HB_CONNECT_VIA=vps-a HB_CONNECT_ENTRY=tailscale HB_CONNECT_EGRESS=direct \
    herdr --remote ctl-linux.hf --session dev
```

要长期固定某个挂载的线路，用 [`hb session-route`](sessions.md#为挂载选择线路)。
