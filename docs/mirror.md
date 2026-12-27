# Herdr App 双向镜像

Herdr App 是 Herdr 的图形客户端。双向镜像让 App 里的空间和终端版 Herdr 里的工作区保持一致：在一边新建标签、分屏或改名，另一边跟着变。两边看到的是同一批 `hc` 终端，任务只有一份。

镜像由终端所在机器的 `hb daemon` 处理。安装时 Herdr 的默认 shell 已设为 `hf-pane-shell`，不用另外设置。不需要时关闭：

```toml
[app]
link = false
```

## 操作

1. 运行 `hb board --tab sessions`，用方向键找到“双向镜像”。
2. App 里新建的空间在“待关联”中。按 `Enter` 选择要关联的会话，再按 `Enter` 确认。已关联过的工作区不用重复操作。
3. 在已关联的空间上按 `Enter`，可以重新关联、解除，或立即核对。

需要注意：

- **关闭窗格、标签或工作区会结束里面的任务。** 只想离开时，退出客户端即可。
- 解除关联后，两边的布局不再同步，正在运行的程序不受影响。在 App 里关闭终端仍会结束它。
- 两边各自保留焦点、滚动位置和缩放。分屏按比例换算，窗口大小不同时会有少量差异。

## 限制

- 一个空间只能包含同一台机器的终端。混用多台机器的工作区、浮动窗格、固定像素布局和含非终端面板的标签，不能完整同步。
- 官方的 App 0.1.21 可以共用终端，但不接受精确的布局同步，看板会显示等待扩展。需要布局同步时，用下文的补丁构建。

## 排查

- **显示“同步异常”**：看板会写明原因。先恢复会话或连接，再选“立即核对”。无法确认一个窗格为什么关闭时，`hb` 会保留任务。
- **关联关系损坏**：它保存在 `$HB_STATE_DIR/mirror.json`。文件损坏或 `hc` 的身份不符时，镜像会暂停。保留这个文件，先确认节点名和 `hc` 是否换过。

## 原理

`hb` 按窗格名 `hf.pane.<节点>.<会话>`、`herdr.space`、`herdr.tab` 标签和 `hc` 地址识别终端。布局写在 `hc` 的 `hf-mirror` 文档里，每次改动带版本号。App 核对版本后自行保存，两边读回一致才算同步完成。

## 构建支持布局同步的 App

`patches/` 里有针对 Herdr App 0.1.21 的补丁，上游没有收录。它不影响已经安装的官方版本。先按上游的说明准备 Rust 1.95.0、Zig 0.16.0 和图形开发库，再在本仓库根目录执行：

```bash
root=$PWD
app=$(mktemp -d)
git clone --branch v0.1.21 --depth 1 https://github.com/herdrdev/herdr-app.git "$app"
(
    set -e
    cd "$app"
    test "$(git rev-parse HEAD)" = 4e6c8b3b3a146925aeae9069d4c06d328c2c44a1
    git submodule update --init --depth 1
    git apply "$root/patches/herdr-app-0.1.21.patch"
    cargo test --locked --bin herdr-app mirror
    cargo build --locked
)
```

验证（Linux，需要 Herdr 0.9.5、`hc` 0.1.23、`jq`、`socat` 和 `xvfb-run`）：

```bash
cargo build --release --locked
scripts/tests/mirror-test.sh target/release/hb --stock                              # 官方版 App
PATH="$app/target/debug:$PATH" scripts/tests/mirror-test.sh target/release/hb --peer  # 打过补丁的 App
```

测试使用临时的 `hc` 核心，不影响正在使用的会话。
