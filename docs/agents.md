# agent 与会话

`hb` 用一张表描述每种 agent 的差异：怎样启动、怎样免审批、怎样恢复会话。它认识 claude、codex、gemini、agy、grok、cursor、opencode、copilot、aider 等二十多种。

## 启动

```bash
hb claude                       # 等同于 hb launch claude
hb codex "修复失败的测试"
hb launch aider                 # 其余 agent 用 hb launch
```

启动时 `hb` 会做三件事：

- 把 agent 放进 hc 持久终端。Herdr 重启不影响它，其他机器也能连到同一个终端。
- 加上该 agent 的免审批参数，下文称 YOLO。
- 把会话 ID 记在终端上，供以后恢复。

**YOLO 默认开启**，agent 执行命令前不会征求同意。直接输入 `claude`、`codex` 等命令也一样，因为 `hb` 在 shell 里接管了它们（`hb shell uninstall` 可撤掉）。不想要时可以这样关闭：

```bash
hb set all yolo off                     # 关闭默认值；单独开启过的位置会列出来，要逐个恢复继承
hb set mac-arm yolo off --agent claude  # 只关一台机器上的一种 agent
HB_NO_YOLO=1 hb claude                  # 只关这一次
```

命令行里已经写了权限参数时，`hb` 不再添加。

Codex 有与仓库同名的 profile 时，会自动选用它。

## 恢复会话

机器重启后，hc 给每个终端换上新的 shell。`hb` 认出其中曾经运行过 agent 的终端，用原来的会话 ID 恢复对话。claude、codex 和 agy 支持恢复。用 `hb set <节点> restore off` 关闭。

会话 ID 也写成 `whip.transcript.*` 标签。支持这组标签的客户端可以直接打开对话记录。

## 开一个看得见的会话

agent 用 `hc run --bg` 开出的终端不属于任何窗格，用户看不到。需要用户观察或接管时，用 `hb spawn`：

```bash
hb spawn --json --name review claude "只审查 src/lib.rs，完成后用 hc send $HC_TERMINAL_ID 汇报"
hb spawn --json --on mac-arm codex "修复失败的测试"
hb spawn --json -- tail -f app.log          # 任意命令；什么都不写则开 shell
```

- 新终端开在当前 Herdr 工作区的新标签里，默认不抢焦点。`--session`、`--workspace` 指定别的位置，`--focus` 切换过去。
- 它同时出现在 Herdr 和 herdr-app（Herdr 的图形客户端）中。
- 它是调用者的子终端，但调用者退出后仍然保留。之后用 `hc send`、`hc wait`、`hc read` 与它交互。
- agent 和 shell 的终端意外中断或机器重启后会原地恢复。`--` 后面的普通命令中断后直接结束，加 `--keep` 才会换上 shell 保留终端。

终端不会自动清理。`hb status --stale` 列出没有窗格、闲置超过一天的 shell，以及名字只有末尾编号不同、成批留下的终端。它只列出，确认不再需要后用 `hc kill` 和 `hc rm` 清理。

## 给 agent 用的手册

`hb --skill` 打印完整的使用手册，供 agent 阅读。两个角色负责把手册和规范下发到 agent 环境。

**`agent-skills`** 把 hb、hc、herdr 的手册装到每种 agent 的 skill 目录，例如 `~/.claude/skills`。只覆盖带生成标记的文件。

```bash
hb skill status
hb skill install
```

**`agent-rules`** 用在经 hc 访问远端项目的设备上，也就是带 `workspace-hc` 角色的设备。它为每个项目建一个入口目录，里面只放 `AGENTS.md`，写明代码在哪台机器、怎样操作。

```bash
hb rules status
hb rules sync
hb rules sync --prune       # 同时删除只含生成文件的残留入口
```

- 入口目录的层次是 `<来源别名>/<来源目录名>/<项目>`。
- 模板放在舰队配置仓库的 `agent-rules/` 下：`_entry.md` 是入口说明，`_common.md` 是通用规范，`<项目名>.md` 是项目规范。
- 手写的 `AGENTS.md` 不会被覆盖。源端已经消失的项目只列出，不删除。
- 看板每 2 分钟检查一次。有差异时总览会提示，按 `Enter` 预览，再按一次执行。

```toml
[role_params.mac-arm.agent-rules]
root = "~/projects"             # 入口的根目录，默认是家目录
include = ["proj*"]
exclude = ["*-old"]
git_only = true                 # 只处理 Git 仓库
```

## 改动 agent 表

在 `fleet.toml` 里覆盖内置的设置，或增加新的 agent：

```toml
[agents.codex]
extra_args = ["--search"]               # 每次启动附加的参数

[agents.grok]
skill_dirs = ["~/.grok/skills"]         # 手册装到哪里

[agents.mybot]                          # 新增
commands = ["mybot"]
yolo_args = ["--yes"]
resume = ["--resume", "{id}"]           # 恢复会话的参数，{id} 换成会话 ID
```

可用的键：`commands`、`entrypoints`、`yolo_args`、`default_args`、`extra_args`、`mode_flags`、`resume`、`persist_flags`、`hook`、`prompt`、`repo_profile`、`skill_dirs`、`rules_files`，以及开关 `yolo`、`restore`。写错键名时，整份配置会拒绝加载。
