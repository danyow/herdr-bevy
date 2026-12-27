# 工作区容器

给 `workspace` 角色用的容器：没有桌面，只提供 SSH 入口和开发工具。项目目录从宿主机挂载进来，声明了 `workspace-hc` 的 agent 经 hc 进入容器工作，不需要宿主机的登录权限。

## 隔离

- 全程以 uid 1000 的 `agent` 运行。没有 root 和 sudo，根文件系统只读，去掉全部 capability，开启 `no-new-privileges`。
- sshd 也不用 root。它只接受 `agent` 的密钥登录，关闭所有转发，端口只发布到宿主机的 `127.0.0.1`。
- 项目目录按宿主机的原路径挂载，容器内外的路径一致。宿主机上的文件属主也要是 uid 1000。
- 镜像只放通用部分。`hb` 由 `hb fleet provision` 装进家目录卷，Herdr 要加 `--herdr`。容器没有 systemd，由入口脚本保持 `hb daemon` 运行。

## 启动容器

下面以在 `ctl-linux` 上运行节点 `box-mnt` 为例。和这台机器有关的设置都放在 `~/.local/share/hb/box-mnt/`，不进仓库：

| 文件 | 内容 |
| --- | --- |
| `box-mnt.env` | `compose.yaml` 用到的变量，见下 |
| `box-mnt.override.yaml` | 项目目录的挂载，例如 `/srv/work`。要让项目的 `.venv` 在容器里也能用，再只读挂载宿主机上 uv 的 Python |
| `authorized_keys` | 允许登录的公钥。第一次启动前，放入运维端的登录公钥 |
| `hostkeys/` | SSH 主机密钥。重建容器后指纹不变 |

```sh
# box-mnt.env
HF_WORKSPACE_IMAGE=hf-workspace:dev
HF_WORKSPACE_NAME=hf-box-mnt
HF_WORKSPACE_HOSTNAME=box-mnt
HF_WORKSPACE_SSH_PORT=2322
HF_WORKSPACE_HOME_VOLUME=box-mnt-home
HF_WORKSPACE_HOSTKEYS=/home/alice/.local/share/hb/box-mnt/hostkeys
HF_WORKSPACE_AUTHORIZED=/home/alice/.local/share/hb/box-mnt/authorized_keys
```

```sh
docker build -t hf-workspace:dev deploy/workspace
d=~/.local/share/hb/box-mnt
docker compose -p hf-box-mnt -f deploy/workspace/compose.yaml -f $d/box-mnt.override.yaml --env-file $d/box-mnt.env up -d
```

家目录卷保存 hb 的配置、固定下来的 SSH 签名公钥和设备私钥。重建容器或给节点改名时沿用原来的卷，就不用重新接入。

## 接入舰队

1. **登记节点。** 写 `parent`、`container`、`container_user = "agent"`、角色 `workspace` 和 `workspace.provides`，字段的含义见[连接方式](../../docs/connections.md#容器)，完整的例子见 [`examples/fleet/fleet.toml`](../../examples/fleet/fleet.toml)。用 `host_authorized_keys` 写明上面那份 `authorized_keys` 的路径。

2. **加一条直连容器 sshd 的线路。** 默认的做法是登录宿主机再 `docker exec`，需要宿主机的完整登录权限。走下面这条线路，使用方在宿主机上只需要转发权限：

   ```toml
   [[nodes.box-mnt.routes]]
   name = "sshd"
   type = "ssh"
   host = "127.0.0.1"
   port = 2322
   user = "agent"
   jump = "ctl-linux.hf"
   ```

3. **登记主机公钥**（启用了 [SSH 授权](../../docs/ssh-access.md) 的舰队）。把宿主机上 `hostkeys/ssh_host_ed25519_key.pub` 的内容写进节点的 `host_keys`，再执行：

   ```bash
   hb ssh enroll box-mnt
   hb fleet sync box-mnt
   ```

4. **安装工具。** 在运维端执行：

   ```bash
   hb fleet provision box-mnt            # 只装 hb
   hb fleet provision box-mnt --herdr    # 同时装 Herdr
   ```

   不在运维端执行时，按提示到运维端补一次 `hb ssh adopt box-mnt --apply`。接管后，从 `authorized_keys` 删掉第一次放入的那行公钥，否则会提示“受管公钥还在其他授权入口”。这个文件是单独挂载的，要原地改写（`cat 新内容 > authorized_keys`），不能用新文件替换。

5. **让使用方改用它。** 把使用方的 `workspace.source` 指向 `box-mnt`，已有别的来源时加进 `workspace.sources`。然后在运维端同步全部机器，宿主机上才会出现使用方的转发授权：

   ```bash
   hb ssh sync --apply
   ```

   最后在使用方登记 hc 机器，再生成项目入口：

   ```bash
   hc machine add --via "hb via box-mnt" --name box-mnt --install
   hb rules sync
   ```

换了家目录卷之后，要在运维端重新执行 `hb ssh adopt box-mnt --apply`。
