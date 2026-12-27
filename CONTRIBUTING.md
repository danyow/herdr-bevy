# 参与贡献

欢迎提交问题和改动。报告安全问题请看 [SECURITY.md](SECURITY.md)，不要公开提交。

## 提交问题

写明 `hb --version` 的输出、操作系统、执行的命令和完整的报错。`hb doctor` 的结果通常有帮助。

**贴出之前先检查内容。** 输出里可能有机器名、IP 地址、用户名和订阅地址，请换成 `ctl-linux`、`vps-a`、`198.51.100.7` 这样的示例值。

大的改动先开一个 Issue 讨论。新功能先看 [核心还是扩展](docs/roles.md#新组件接入清单)，很多需求写成[扩展](docs/extensions.md)更合适。

## 构建

需要稳定版 Rust（支持 2024 edition）和 C 编译器。

```bash
git clone https://github.com/danyow/herdr-bevy
cd herdr-bevy
cargo build --release
./target/release/hb --version
```

试用自己构建的版本时，不要影响正在使用的配置：

```bash
export HB_CONFIG_DIR=$(mktemp -d) HB_STATE_DIR=$(mktemp -d) HB_NODE=ctl-linux
cp -r examples/fleet "$HB_CONFIG_DIR/fleet"
./target/release/hb board
```

这样只隔离了 `hb` 的配置。本机装有 `hc` 时，看板仍会列出它真实的机器，并向同名的在线机器查询会话。要完全隔离，再加上 `HOME=$(mktemp -d)`，并把 `hc`、`herdr` 从 PATH 里去掉。

代码的位置：

| 目录 | 内容 |
| --- | --- |
| `crates/hf` | 主程序，编译出 `hb`。内部的 crate 名是 `hf` |
| `crates/hf-tui` | 看板的界面框架，扩展也用它 |
| `crates/hf-ext-sdk` | 扩展的开发库 |
| `crates/hf-testkit` | 测试设施 |
| `deploy` | 部署到设备上的脚本和容器 |
| `examples` | 示例舰队和示例扩展 |

## 测试

```bash
cargo test --release
```

提交前必须全部通过。写法见 [测试](docs/testing.md)。改动了输出时，重新生成金样并在 PR 里说明原因。

在 Mac 上跑测试时加 `RUST_TEST_THREADS=4`：macOS 对新写的脚本第一次执行要排队检查，并行太多会让用例随机超时。

CI 在 Linux x86_64、Linux aarch64 和 macOS arm64 上运行同一套测试，还会检查编译警告、依赖的许可证和误提交的密钥：

```bash
cargo clippy --release --locked --all-targets -- -D warnings -A clippy::style -A clippy::complexity -A clippy::perf
```

代码没有用 `rustfmt` 统一格式，CI 不检查。请保持所在文件原来的写法，不要对整个文件运行 `cargo fmt`。

## 规则

- **不出现真实标识。** 提交信息、代码注释、测试数据和文档里，不写真实的机器名、地址、账号和域名。使用 `examples/fleet` 里的名字，地址用 `192.0.2.0/24`、`198.51.100.0/24`、`203.0.113.0/24`，域名用 `example.com`。
- **界面全键盘可用。** 看板不使用按钮，规则见 [AGENTS.md](AGENTS.md)。
- **文档和注释使用中文。** Issue 和 PR 可以用英文。
- **文档写结论和用法。** 命令和配置要能运行，测试会检查。

## 依赖与第三方代码

- 依赖只用 crates.io 上的版本，许可证要在 `deny.toml` 的允许清单里。用 `cargo deny check advisories licenses bans sources` 检查（`cargo install --locked cargo-deny`）。
- 改动 `Cargo.lock` 后运行 `scripts/third-party.py`，更新 [第三方声明](THIRD-PARTY-NOTICES.md) 里的依赖清单，测试会核对它。
- 照着别的项目的代码改写时，先确认许可证与 MIT 兼容，再在文件开头写明来源、版本和许可证，并加进第三方声明。

## 提交改动

1. 从最新的 `main` 建分支。
2. 一个 PR 只做一件事，附上测试。
3. 说明改了什么、为什么、怎样验证。看板的改动写明实际操作过的流程。

提交的内容按本项目的 MIT 许可证发布。
