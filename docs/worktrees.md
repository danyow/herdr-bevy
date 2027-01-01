# 工作台：工作树与会话

agent 常常各自在独立的 Git 工作树里干活，时间一长会留下很多目录。工作台把它们汇总起来，核对是否已经合并，并帮你安全地回收。

守护进程在每台运行 agent 的设备上采集数据，不需要登记项目。仓库从终端所在目录和近 30 天的 agent 会话里自动发现。

## 查看

```bash
hb work trees                   # 附属工作树：是否合并、有无改动、最近活跃和建议
hb work trees --all             # 含主工作树
hb work trees --unmerged --sort size
hb work show proj-fix           # 单个工作树的完整证据
hb work sessions                # agent 会话及其需求、合并请求和工作树
hb work scan --disk             # 立即采集一次，并计算磁盘占用
```

合并判断既认普通合并，也认 squash 和 cherry-pick。目标分支默认取 `origin/HEAD`，取不到时尝试常见的主干名。

## 回收

```bash
hb work reclaim --dry-run       # 只列出可以回收的
hb work reclaim                 # 逐个复核，确认一次后删除
```

只处理一个工作树时，先取得预览票据再执行：

```bash
hb work cleanup-preview ~/worktrees/proj-fix
hb work cleanup-apply <票据>
```

回收只删除附属工作树的目录，**分支保留**。有下面任何一种情况都不会删除：

- 它是主工作树、已锁定、已登记保留，或配置的保留登记表无法读取或解析。
- 有未提交的改动或 Git 忽略项。单树预览会尝试列出忽略项数量、逻辑大小和示例路径。即使文件为空也保留，不能确认内容时暂停清理。
- 有进程、终端或窗格停在里面，或者有会话近期在这里操作。
- 目录里嵌着别的工作树，或者当前目录位于仍在使用的工作树内。
- 当前用户的可见进程仍打开树内文件，或无法完成文件占用检查。Linux 检查当前用户可读取的文件描述符和内存映射，关闭描述符后仍然映射的文件也受保护。系统隔离导致工作目录与文件均不可见、但命令行可读的进程仍按命令行判断。macOS 通过系统 lsof 查询。
- 不能证明内容已经进入远端目标分支。没有远端的仓库因此一律不回收。
- hc 或 Herdr 读取失败，无法确认上面这些条件。

列表使用最近采集结果。执行时会重新核对票据，移走前再次检查工作树登记、锁定、分支、文件状态和保留登记。若有变化，先核实本地内容，再重新预览。

## 项目约定

这些设置都是可选的，写在 `fleet.toml`：

```toml
[work]
requirements = [                        # 从分支名和目录名认出需求编号，例如 TASK-12
  { prefix = "TASK", short = "t", side = "T" },
]

[work.projects."git.example.com/team/proj"]     # 按 git remote 的“主机/路径”匹配
alias = "P"                             # 显示名
mr_prefix = "P"                         # 合并请求写作 P12
target = "origin/main"

[nodes.ctl-linux.work]                  # 只对一台设备生效
roots = ["~/worktrees"]                 # 额外扫描的目录
retain_registries = ["~/worktrees/keep.json"]   # 外部登记，标为 retained 的禁止回收
build_processes = ["cargo", "rustc"]    # 视为“构建中”的进程名
containers = '^(task(\d+))-(.+)$'      # 测试容器名：第 1 组是分组，第 2 组是需求号
containers_requirement = "TASK"
```

工作台检查 `roots` 下两层目录。前两层中遇到 `wt` 或 `worktrees` 时，还会检查其中的任务目录和仓库。工作台也会从本机活动终端的目录向上查找至多三级父目录中的这两类目录，并用 Git 登记核对归属。其他布局可以把更具体的目录加入 `roots`。

目录缺失后，原占用只保留在历史字段 `last_disk_bytes`，不再计入当前磁盘统计。清理之前仍需检查忽略文件、历史验证数据和运行版本。

配置了 `containers` 后，一个需求的工作树全部可以回收时，会一起删除同一需求号的容器。加 `--keep-containers` 保留。找不到对应工作树的容器默认不动，加 `--orphan-containers` 才删除。

## 看板

看板的“工作台”有“工作树”和“代理会话”两个子页签，在 Herdr 里按 `prefix+t` 直接打开，按 `prefix+shift+c` 直接进入回收。

| 键 | 作用 |
| --- | --- |
| `Enter` | 工作树：完整证据。会话：跳到所在终端，或恢复历史会话 |
| `c` / `C` | 预览清理当前工作树 / 一键回收 |
| `/` | 搜索。多个词都要命中，`TASK-12`、`task12`、`t12` 找到同一个需求 |
| `o` | 勾选几个会话，新开一个 agent 向它们提问 |
| `m` | 查询合并请求的状态，支持 GitHub、GitLab 和 CNB（cnb.cool） |
| `s` / `r` | 切换排序 / 立即采集 |

查询 GitLab 需要令牌，依次从环境变量 `GITLAB_TOKEN`（只用于 `GITLAB_HOST` 指定的主机，默认 `gitlab.com`）、机密 `gitlab-token:<主机>` 和 git 凭据读取。CNB 用 `CNB_TOKEN` 或机密 `cnb-token`。

经 `sshfs` 挂载的目录不采集：仓库配置由另一台机器决定，而 `git status` 会执行其中指定的程序。

数据保存在 `~/.local/state/hb/work/work.sqlite`。
