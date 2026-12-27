# 扩展

扩展是独立的可执行文件，给 `hb` 增加子命令、设备端命令、角色处理器、巡检项、看板页签和后台任务，不需要改核心代码。

可运行的完整例子在 [`examples/ext-hello`](../examples/ext-hello/src/main.rs)，每个扩展点各有一个最小实现。建议从复制它开始。

## 快速开始

1. 新建一个 Rust 程序，可执行文件名为 `hb-x-<名字>`，依赖 `hf-ext-sdk`；要做看板页签再加 `hf-tui`。

   ```rust
   use std::ffi::OsString;
   use hf_ext_sdk::app::Extension;
   use hf_ext_sdk::env::Env;
   use hf_ext_sdk::manifest::{Command, Manifest};

   struct Hello;

   impl Extension for Hello {
       fn manifest(&self) -> Manifest {
           Manifest {
               name: "hello".into(),
               version: "0.1.0".into(),
               interface: 1,
               commands: vec![Command { name: "hello".into(), help: "问候".into(), ..Default::default() }],
               ..Default::default()
           }
       }
       fn command(&self, env: &Env, _name: &str, _args: &[OsString]) -> i32 {
           println!("你好，{}", env.node);
           0
       }
   }

   fn main() -> ! {
       hf_ext_sdk::app::run(Hello)
   }
   ```

2. 把编译结果放进扩展目录，并算出它的 SHA-256：

   ```bash
   install -Dm755 target/release/hb-x-hello ~/.local/share/hb/ext/hb-x-hello
   sha256sum ~/.local/share/hb/ext/hb-x-hello
   ```

3. 在舰队配置 `fleet.toml` 里登记：

   ```toml
   [ext.hello]
   sha256 = ["<64 位十六进制>"]
   commands = ["hello"]
   ```

4. 运行 `hb hello`。不能用时先看 `hb doctor`，它会列出每个扩展的状态和原因。

扩展必须是原生可执行文件。Linux 上，核心执行的是已经校验过的文件描述符，带 `#!` 的脚本无法这样执行。macOS 没有这种方式，核心在执行前再核对一次文件是否被替换。

## 安装与登记

扩展名的写法是 `[a-z][a-z0-9-]{0,31}`。文件固定为 `~/.local/share/hb/ext/hb-x-<名字>`；试装和测试时可以用环境变量 `HB_EXT_DIR` 换一个目录，登记和校验不因此放宽。

| 字段 | 说明 |
| --- | --- |
| `sha256` | 必填，字符串或数组。文件的哈希等于其中一个即可。多平台和滚动升级时同时登记新旧两个，全部换好后去掉旧的 |
| `version` | 可选，只用于显示 |
| `commands`、`agents`、`internal` | 接管的子命令、agent、设备端命令。清单里有而这里没写的不生效 |
| `roles` | 可选。声明了这些角色的设备应当安装它；控制端总是应当安装；`"*"` 表示所有节点。应装而没装时 `hb doctor` 会提示 |
| `node_fields` | 可选。扩展自己的节点字段，核心不再报“未知字段” |
| `node_refs` | 可选。值为设备名数组的配置路径，例如 `hello.targets`。设备改名时一并修改 |
| `node_secrets` | 可选。按节点存放的机密段，结构必须是 `{"version": …, "nodes": {"<设备名>": …}}`。给隔离节点加密时只带它自己的那一份，结构不符时拒绝写入 |

`commands`、`agents`、`internal` 要在登记里重复写，是因为没装扩展的设备也要能报出“需要扩展 hello，本机没有安装”。

没有舰队配置的设备（`ssh_hosts` 里的机器）读取扩展目录下的 `registry.toml`，格式相同。有舰队配置时它不起作用。

### 执行前的校验

任何一条不满足就不执行，并说明原因：

- 名字合法，并且在当前配置里登记过。删掉登记后立即不能执行。
- 扩展目录和文件都不是符号链接，属主是当前用户或 root，组和其他人不可写。
- 文件的 SHA-256 在登记里。

以 root 运行时，核心使用 `hb` 所在家目录（或 `sudo` 发起者）的扩展。`hb` 本身属于 root 时只接受 root 属主的扩展。

同一用户运行的程序本来就能替换 `hb`，这里不防御这种情况。

## 清单

`hb-x-<名字> --hb-manifest` 在 5 秒内向标准输出写一个 JSON 对象，不读配置、不联网。用 SDK 时由 `manifest()` 生成。核心按文件哈希缓存它。

除 `name`、`version`、`interface` 外都可省略，未知字段忽略。`agent_help` 是接管 agent 后 `hb <agent>` 在帮助与手册里的说明，键是 agent 名：

```json
{
  "name": "hello",
  "version": "0.1.0",
  "interface": 1,
  "commands": [{"name": "hello", "help": "示例命令", "subcommands": ["greet"], "readonly": ["greet"]}],
  "agents": [],
  "agent_help": {},
  "internal": ["hello-device"],
  "internal_aliases": {"hello-device": ["hello-old"]},
  "handlers": [{"name": "greeter", "install": true, "remove": true}],
  "tabs": [{"key": "hello", "label": "问候", "group": "tab-hello", "group_label": "示例", "after": "", "aliases": [], "keys": "↑↓ 选择  Esc 返回"}],
  "board_help": [{"command": "hb hello", "text": "示例命令", "after": "hb doctor"}],
  "bundles": ["hello-kit"],
  "patrol": ["greeting"],
  "ticks": [{"name": "beat", "every": 600, "on": "controller"}],
  "services": [{"name": "echo", "on": "all"}],
  "hooks": ["role-check", "overview"]
}
```


各项名字的写法是 `[a-z0-9][a-z0-9_-]*`。子命令不能叫 `agent`、`internal`、`role`、`hook`、`board`、`bundle`、`tick`、`service`。

与核心内置的命令、设备端命令、页签或部署包重名时，用内置的。两个扩展声明同一项时，两边都不生效。`hb doctor` 会列出这两种情况。

## 调用约定

| 用途 | 命令行 | SDK 方法 |
| --- | --- | --- |
| 子命令 | `<子命令> <参数…>` | `command` |
| 接管 agent | `agent <名字> <参数…>` | `agent` |
| 设备端命令 | `internal <名字> <参数…>` | `internal` |
| 角色处理器 | `role install\|remove <处理器> --device <设备> --component <组件>` | `role` |
| 一问一答 | `hook <扩展点>`，标准输入和标准输出各一个 JSON 对象 | `hook` |
| 看板页签 | `board --tab <页签>` | `board` |
| 部署包 | `bundle <包名>`，标准输出是 tar | `bundle` |
| 定时任务、常驻服务 | `tick <名字>`、`service <名字>` | `tick`、`service` |

子命令、agent 和设备端命令直接替换核心进程，退出码原样返回给用户。其余由核心启动子进程，0 表示成功；失败时核心取标准错误的最后一行作为原因。

**原因会显示给用户，不能含密钥或令牌。** 输入和输出可能含机密，核心不把它们写进日志，扩展也不要写。

### 环境变量

| 变量 | 内容 |
| --- | --- |
| `HB_EXT_INTERFACE` | 核心的接口版本 |
| `HB_EXT_NAME`、`HB_EXT_NODE` | 扩展名；本机的节点登记名，没有登记时为空 |
| `HB_CONFIG_DIR`、`HB_STATE_DIR` | 配置目录、状态目录。以 root 使用登录用户的扩展时不设置 |
| `HB_BIN`、`HB_CORE_VERSION` | 核心可执行文件的路径、版本号 |
| `HB_VERBOSE` | 用户加了 `-v` 时为 `1` |
| `HB_EXT_TICK_LOG` | 运行定时任务时为 `1`，表示标准错误会逐行写进守护进程日志 |
| `HB_EXT_RESULT` | 需要结构化结果时的临时文件，例如角色处理器的 `{"error": "原因"}`；`error` 为空串表示原因已经打印过 |

SDK 的 `Env` 已读好这些变量，并提供常用操作：

- `own_state()`：扩展自己的状态目录 `<状态目录>/ext/<名字>/`。
- `fleet()`：舰队配置的原始内容。
- `node_exec(节点, 脚本, 时限)`：在另一台设备上执行 sh 脚本，由核心选路和授权。等同于 `$HB_BIN internal node-exec --node <设备> --timeout <秒>`，脚本走标准输入，输出和退出码原样返回，核心自己失败时返回 255。脚本不超过 96 KB。
- `hf(参数)`、`hc(参数, 时限)`：执行核心或 hc 命令。

## 扩展点

在清单的 `hooks` 里声明后，核心在对应时机提问。输入和输出都是 JSON 对象。

| 扩展点 | 时机 | 输入 | 输出 | 时限 |
| --- | --- | --- | --- | --- |
| `launch-env` | 启动或恢复带站点标识（`--relay-site`）的 agent | `{"agent","node","site","args","check"}` | `{"args":[…],"env":{"名":"值或 null"},"forwards":[{"env","to"}],"notes":["文字"]}` | 60 秒，`check` 为真时 10 秒 |
| `role-check` | 角色核对、巡检 | `{"devices":[{"name","kind","form","roles","probe"}],"names","live"}` | `{"findings":[核对项]}` | 120 秒 |
| `role-preflight` | 角色变更预览和执行前 | `{"stage","device","before","after","steps":[{"action","handler","component"}]}` | `{"blockers":["原因"]}` | 60 秒 |
| `patrol` | 巡检，只读 | `{"items","live","cached"}` | `{"findings":[],"title","alerts":[{"level","source","title","detail","step","tab"}],"maintained":["文字"],"state":{}}` | 300 秒 |
| `overview` | 看板总览 | `{"controller"}` | `{"issues":[{"level","title","detail","tab","step"}]}` | 10 秒 |
| `devices` | 看板机器页的外部设备 | `{}` | `{"devices":[{"name","alias","summary","lines":[]}]}` | 10 秒 |
| `inventory` | 残留盘点 | `{"device","roles"}` | `{"protected":["资源模式"],"inventory":["资源"]}` | 30 秒 |
| `config-check` | 写入舰队配置前 | `{"fleet":整份配置}` | `{"errors":["原因"]}` | 10 秒 |
| `subscription` | Clash 合成、发布、导入 | `{"op","source",…}`，见下 | `{"text"}` | 120 秒 |
| `skill` | 生成技能手册 | `{}` | `{"rows":["\| 表格 \| 行 \|"],"rules":["需先征得同意的操作"],"topics":["领域"],"commands":[{"name","help","subcommands":[{"name","help"}]}]}` | 5 秒 |

- `role-check`、`patrol`、`overview`、`devices`、`inventory`、`skill` 失败时，其余内容照常输出，并附一条说明。
- `devices` 与核心已知的外部设备按 `name` 合成一行：`summary` 接在行尾，`lines` 排在详情的标题之后。核心不知道的设备也会列出，显示名先取 SSH 登记里的，再取 `alias`。
- `skill` 的 `commands` 排在命令速查的内置命令之后，只接受这个扩展登记过的命令。
- `launch-env`、`role-preflight`、`config-check`、`subscription` 失败时，调用它的操作随之失败。登记了但本机没装时，`config-check` 跳过并提示一行。
- `patrol` 的 `cached` 为真时只读上次的结果，不联网。需要改动设备的维护放进定时任务，结果写在自己的状态目录里，由下一次 `patrol` 读出来。
- `patrol` 的 `title` 是日志里告警计数前的名称，不写则显示“扩展”。`state` 里的键原样写进巡检快照 `patrol.json`，与核心自己的键重名时忽略。
- `role-check` 的 `probe` 是核心这次探测这台设备得到的键值（见 `crates/hf/src/roles.rs` 的 `PROBE`），连不上或没有探测时为空。扩展不必为同样的信息再连一次设备。
- `level` 在 `alerts` 和 `issues` 里是 `error`、`warn`、`info`。
- `launch-env` 的 `env` 里，值为 `null` 表示删除这个变量。`check` 为真时只看是否成功，不要返回密钥。`forwards` 让核心在本机开一个只监听回环地址的转发，把地址写进 `env` 指定的变量；`notes` 逐行显示给用户。
- 一问一答要明确拒绝时，输出 `{"error":"原因"}` 并以 0 退出，原因原样显示给用户；以非 0 退出则按扩展出错处理。
- `skill` 的 `topics` 是扩展涉及的领域，写进手册的介绍与触发词。

核对项的字段是 `device`、`role`、`check`、`state`（`ok`、`drift`、`missing`、`unknown`、`blocked`）、`detail`、`level`（空、`auto`、`confirm`、`manual`、`audit`）、`step`。另可带 `"init": {"id","label","level"}`，表示这一项能由 `hb role init` 处理，执行时核心调用 `role install <id>`。权限超出角色定义时带 `"excess": {"risk","handling","impact","action"}`，这一项会列进 `hb role audit` 和巡检的越权；`risk` 为 `高` 的排在前面。

`subscription` 的操作。`source` 是 `[clash_compose].self_source` 指定的订阅入口，为空时由扩展按自己的配置决定：

| `op` | 其他输入 | `text` |
| --- | --- | --- |
| `source` | 无 | 订阅入口所在节点的登记名；没有配置时以失败说明原因 |
| `url` | 无 | 通用的订阅地址，看板用它生成二维码 |
| `provider` | 无 | 扩展提供的节点集，`{"proxies":[…]}` 的 JSON 文字 |
| `list` | 无 | 已发布的设备订阅，JSON 对象文字 |
| `put` | `name`、`text`（完整配置） | 订阅地址 |
| `remove` | `name` | 忽略 |
| `import` | `target` | 让设备导入通用订阅，返回给用户看的结果 |
| `import-raw` | `target`、`url`、`name` | 让设备导入指定地址，返回给用户看的结果 |

## 角色

在舰队配置仓库的 `roles.d/*.toml` 里增加角色，处理器写作 `ext:<扩展>/<处理器>`：

```toml
[components.greeter-unit]
label = "问候服务"
handler = "ext:hello/greeter"
resources = ["unit:greeter.service"]
data = ["path:/var/lib/greeter"]

[roles.greeter]
commands = ["hello greet"]
components = ["greeter-unit"]
install = "have"
remove = "have"
group = "工作"
summary = "运行问候服务"
requires = ["member"]
conflicts = []
forms = ["pc", "vps"]
kinds = ["hf"]
level = "confirm"
short = "问候"
services = []
services_any = []
services_label = ""
desktop_services = []
```

- 只能新增，与内置角色、组件或其他文件重名时报错，并指出文件和行号。
- 还可以有 `[profiles]`（方案名对应角色列表）和 `[shared]` 的 `commands`（不属于任何角色的命令）。
- `conflicts` 双向生效。
- `services` 里的每个服务都要登记，缺少时核对报缺失。`services_any` 里的服务登记任意一个即可；配上 `services_label`（这些服务的统称）后，登记了服务却没有声明角色的设备会提示补上角色。
- `desktop_services` 列出属于桌面的服务，桌面使用方（`desktop-client`）默认可以转发它们的端口。
- `short` 是看板里的短名，不写则显示角色名。
- 用到 `claude-cli`、`codex-cli`、`agy-cli`、`dsh-cli` 组件的角色算作 agent 角色：核心照内置的 `agent-sub` 核对 CLI、安装 hook。
- 处理器成功后，核心重新读取舰队配置并回读核对；角色的核对项由 `role-check` 提供。
- 文件有错误时，`hb role`、写入舰队配置、残留盘点、SSH 授权推导和巡检都会停下来报告；其余地方忽略出错的文件并警告。

## 看板页签

清单里的 `group` 写现有分组的键（例如 `tab-fleet`）就插入该组，`after` 指定排在哪个子页签之后；写新的键则新建分组，名称取 `group_label`。

页面实现 `hf_tui::app::{Layer, Page}`，用 `hf_tui::ext::run` 启动：

```rust
const TABS: &[SubTab] = &[sub("hello", "问候", "main", "")];

fn board(&self, _env: &Env, tab: &str) -> i32 {
    hf_tui::ext::run(TABS, |_| hf_tui::ext::boxed(Page::new()), tab)
}
```

- 标题行、健康栏、页签栏、帮助、滚动和拖选复制都由 `hf-tui` 绘制和处理。页面只画自己的内容，不提供按钮，操作全部用按键。
- 按键说明写在清单页签的 `keys` 里，帮助页会显示；清单的 `board_help` 往帮助页的“常用命令”里加行，`after` 指定排在哪条命令之后。
- 帮助页由核心生成并传给扩展，在哪个页签打开都一样。
- 进程在整个看板期间常驻。切走时只交还终端，后台线程继续运行，光标和输入内容保留。
- 耗时操作放进 `app::spawn`，在 `tick` 里收取结果并 `cx.notify`。用户已经切走时，核心会把它显示为通知。
- `cx.show("machines")` 跳到其他页签，`cx.back()` 回到之前的页签，`cx.exec_after(命令)` 退出看板后执行命令。
- 异常退出时，核心恢复终端，显示退出码和标准错误的最后几行，按 Enter 重试。

### 不用 hf-tui 的页签

核心用一对 Unix 套接字与扩展通信，描述符编号在 `HB_BOARD_CONTROL`，双方每行一个 JSON：

| 方向 | 消息 |
| --- | --- |
| 核心到扩展 | `{"op":"show","tab","context"}`：接管终端；`{"op":"context","context"}`：外框内容有变化；`{"op":"quit"}`：立即退出 |
| 扩展到核心 | `{"op":"notify","level","text"}`：显示通知；`{"op":"leave","code","show","exec","current","maximized"}`：交还终端 |

收到 `show` 之前和发出 `leave` 之后都不能读写终端。套接字关闭等同 `quit`。启动后先给描述符设 `CLOEXEC` 并删除环境变量。

简单的页签可以不理会控制通道，直接以退出码结束，`show`、`exec`、`current` 写进 `HB_EXT_RESULT`。`leave` 的 `code` 用同一套值：

| 值 | 含义 |
| --- | --- |
| 0 | 回到之前的页签 |
| 10 | 退出看板 |
| 11、12 | 上一个、下一个顶层页签 |
| 13 | 切到 `show` 指定的页签 |
| 14 | 退出看板后执行 `exec` |

## 后台任务

`on` 为 `controller` 时只在控制端运行，为 `all` 时在每个装了扩展的节点运行，都由 `hb` 的守护进程启动。

**定时任务**每 `every` 秒一次，最少 30 秒，守护进程启动后先运行一次。上一次没结束时跳过，不会强行终止。守护进程重启时任务继续运行；SDK 在运行任务前取得文件锁，防止新旧两份同时写。返回的一行文字写进守护进程日志；成功时，写到标准错误的每一行也原样写入。

**常驻服务**退出后按 5 秒起、最长 5 分钟的间隔重启。守护进程持有它标准输入的写端，写端关闭就必须退出。用 SDK 时以 `stop.wait(时长)` 代替休眠，返回真就收尾；超过 10 秒仍未退出会被强制结束。扩展文件或登记变化时，服务会被停掉并以新文件启动。

服务写到标准错误的每一行都原样进入守护进程日志，扩展要自己保证里面没有机密。

直接依赖 `hb` 库的扩展，启动时要先调用 `hf::paths::set_hf_exe`，传入 `$HB_BIN`。库在需要再次执行 `hb` 时用的是这个路径，不设置就会执行到扩展自己。

## 部署包

`bundle` 返回一个不压缩的 tar，用 `hf_ext_sdk::bundle::Tar` 生成，上限 32 MB。路径都以包名开头，不超过 100 字节，只能有普通文件和目录。核心只保留内容和可执行位。

## 设备端命令

- `hb internal --has <名字>`：0 表示可用；1 表示没有这个命令，也没有扩展登记它；4 表示登记了但本机不可用。
- 登记了却不可用时，`hb internal <名字>` 返回 96，并在标准错误写 `hf-ext-unavailable <扩展名>`。
- 给命令改名时，把旧名字写进 `internal_aliases`，控制端会先试新名字再试旧名字。
- 以 root 执行时（例如经 `sudo` 运行的部署脚本），依次在这些家目录里找第一个有舰队配置或 `registry.toml` 的：`hb` 自身所在的 `<家目录>/.local/bin/hb`、sudo 发起者、`$HOME`。只接受 root 和该家目录用户的文件，而且后者必须就是 `hb` 可执行文件的属主。装在系统目录、属主是 root 的 `hb` 不会以 root 执行普通用户的扩展。

### 防火墙

`firewall` 是约定的名字：部署脚本用它开关端口，核心不实现。声明了这个设备端命令的扩展会收到 `firewall <组件> on|off <参数…>`：

| 组件 | 参数 |
| --- | --- |
| `derp` | 公网地址、DERP 的 TCP 端口、STUN 的 UDP 端口 |
| `easytier` | 公网地址、TCP/UDP 端口 |

扩展自己的部署脚本可以用别的组件名，参数由扩展自定。返回 0 表示已处理，3 表示扩展可用但这台设备的防火墙不归它管（部署脚本改为提示人工放行），其他值使部署失败。

部署脚本在改动任何东西之前用 `--has firewall` 探测（`deploy/firewall/firewall.sh`）：

| 情况 | 处理 |
| --- | --- |
| 可用 | 部署中调用它 |
| 没有扩展登记 | 按人工维护处理，打印要放行的端口。设备上有 hb 受管防火墙文件（`/opt/hf-*/firewall.nft`）时改为中止 |
| 登记了但不可用 | 中止，以 96 退出 |
| 控制端登记的 `roles` 要求这台设备安装它，却找不到 | 中止，以 96 退出 |

控制端把 `internal_aliases` 里 `firewall` 的旧名字一并交给脚本，在新名字探测不到时使用，所以扩展版本较旧的设备也能部署。

## 接口版本

`interface` 是扩展要求的最低接口版本，当前为 1。大于核心的版本时提示升级 `hb`，低于核心支持的最低版本时提示升级扩展。0.3.0 之前，版本 1 的内容仍可能增补。

`hf-ext-sdk` 和 `hf-tui` 遵守这套版本规则。`hb` 的库部分没有兼容保证，直接依赖它的扩展必须锁定同一个标签。

## 测试

`crates/hf/tests/contract/ext.rs` 在沙盒里安装示例扩展并走通以上全部内容，可以作为自己扩展的测试参考。手动试用时，把 `HB_CONFIG_DIR`、`HB_STATE_DIR` 和 `HB_EXT_DIR` 指到临时目录，不影响正在使用的配置。`HB_DAEMON_TICK=<扩展>/<任务> hb daemon` 单独运行一次定时任务后退出。

`crates/hf-testkit` 是核心约定测试用的设施：沙盒、桩、归一化、金样与快照、伪终端，以及在沙盒里安装和登记扩展的函数。扩展把它写进 `dev-dependencies` 就能用同样的写法测试，被测的核心会自动构建，也可以用环境变量 `HB_BIN` 指定。金样和用例数据放在扩展自己的 `tests/contract/` 下。

要让每个沙盒都自动带上扩展，在 `tests/contract/attach.json` 里写 `{"name": "hello", "roles_d": "../roles.d/hello.toml"}`（路径相对扩展目录，`roles_d` 可省略）。登记内容取 `register.toml`，只在被测程序运行期间写进沙盒的舰队配置，不出现在快照和 git 提交里。用 `HB_BIN` 换成别的核心时不附加。
