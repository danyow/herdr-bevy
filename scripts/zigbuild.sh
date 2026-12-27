#!/usr/bin/env bash
# 用固定版本的 cargo-zigbuild 和 zig 交叉编译，参数原样传给 cargo-zigbuild。
# 先用 uv 本机缓存，缺少时才联网，避免 PyPI 超时让发布失败。
set -euo pipefail
tool=(--from cargo-zigbuild==0.25.1 --with ziglang==0.17.1 cargo-zigbuild)
if uvx --offline -q "${tool[@]}" --version >/dev/null 2>&1; then
    exec uvx --offline -q "${tool[@]}" "$@"
fi
echo '本机没有缓存 cargo-zigbuild 或 zig，联网下载' >&2
exec uvx -q "${tool[@]}" "$@"
