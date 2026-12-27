#!/bin/sh
# herdr-bevy 一键接入：安装 hc（herdr-core）与 hb（静态二进制），然后运行 hb join。
#
#   ./install.sh                                              第一台机器：新建舰队配置
#   ./install.sh --repo git@github.com:alice/fleet-config.git  接入已有的舰队
#
# 参数原样传给 hb join（--repo、--name、--tag、--no-control）。--repo 是你自己的私有配置仓库，没有默认值。
# hb 从本仓库的 Release 下载（HB_RELEASE_BASE 可覆盖），核对发布签名与 SHA256SUMS 后由它执行 hb upgrade 安装到 ~/.local/bin。
set -eu

BASE="${HB_RELEASE_BASE:-https://github.com/danyow/herdr-bevy/releases}"
# 发布者的公钥，与 hb 内置的相同。自己构建并发布的版本用 HB_RELEASE_KEY 指定。
KEY="${HB_RELEASE_KEY:-ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIHEi1E4e7rpPM3Q9PCLou6Fym6dyIj7zeCXSu30aTyz/}"
BIN="$HOME/.local/bin"
export PATH="$BIN:$PATH"

say() { printf '==> %s\n' "$*"; }
die() { printf '%s\n' "$*" >&2; exit 1; }

for tool in git curl ssh-keygen; do
    command -v "$tool" >/dev/null 2>&1 || die "需要 ${tool}，请先安装（Debian/Ubuntu: apt install git curl openssh-client；macOS: xcode-select --install）"
done

if ! command -v hc >/dev/null 2>&1; then
    say "安装 hc（herdr-core）"
    # 先下载完整再执行：管道会掩盖下载失败。
    s=$(mktemp)
    curl -fsSL https://releases.herdr.dev/core/install.sh -o "$s" || die "下载 hc 安装脚本失败"
    sh "$s" </dev/null || die "安装 hc 失败"
    rm -f "$s"
fi

case "$(uname -s)-$(uname -m)" in
    Linux-x86_64) t=x86_64-unknown-linux-musl ;;
    Linux-aarch64|Linux-arm64) t=aarch64-unknown-linux-musl ;;
    Darwin-arm64) t=aarch64-apple-darwin ;;
    Darwin-x86_64) t=x86_64-apple-darwin ;;
    *) die "本仓库的 Release 没有 $(uname -s)-$(uname -m) 平台的 hb" ;;
esac

if "$BIN/hb" upgrade --probe >/dev/null 2>&1; then
    say "升级 hb"
    "$BIN/hb" upgrade --no-restart
else
    mkdir -p "$HOME/.cache/hf-tmp"
    d=$(mktemp -d "$HOME/.cache/hf-tmp/install.XXXXXX")
    trap 'rm -rf "$d"' EXIT
    v=$(curl -fsSL --connect-timeout 15 "$BASE/latest/download/VERSION" | tr -d ' \r\n')
    [ -n "$v" ] || die "读取发布版本失败（$BASE/latest/download/VERSION），已放弃安装"
    case "$v" in *[!0-9.]*) die "发布版本的格式不对（$BASE/latest/download/VERSION），已放弃安装" ;; esac
    say "下载 hb ${v}（${t}）"
    for f in "hf-$t" SHA256SUMS SHA256SUMS.sig; do
        curl -fsSL --connect-timeout 15 -o "$d/$f" "$BASE/download/v$v/$f" || die "下载 $BASE/download/v$v/$f 失败，已放弃安装"
    done
    printf '%s\n' "herdr-bevy namespaces=\"herdr-bevy-release\" $KEY" > "$d/signers"
    ssh-keygen -Y verify -f "$d/signers" -I herdr-bevy -n herdr-bevy-release -s "$d/SHA256SUMS.sig" < "$d/SHA256SUMS" >/dev/null 2>&1 \
        || die "SHA256SUMS 的发布签名核对不通过（需要 OpenSSH 8.1 以上），已放弃安装"
    grep -E " [*]?hf-$t\$" "$d/SHA256SUMS" > "$d/want" || die "SHA256SUMS 中没有 hf-${t}，已放弃安装"
    (
        cd "$d"
        if command -v sha256sum >/dev/null 2>&1; then sha256sum -c want; else shasum -a 256 -c want; fi
    ) >/dev/null 2>&1 || die "hf-$t 与 SHA256SUMS 不符，已放弃安装"
    chmod +x "$d/hf-$t"
    "$d/hf-$t" upgrade "$v" --no-restart
fi

if command -v tailscale >/dev/null 2>&1; then
    tailscale status >/dev/null 2>&1 || say "tailscale 未登录：完成后请运行 tailscale up（建议加 --ssh 开启 Tailscale SSH）"
else
    say "未安装 tailscale：其他节点将无法通过 MagicDNS 访问本机（https://tailscale.com/download）"
fi

hb shell-path >/dev/null
say "接入舰队"
hb join "$@"
say "完成。需要本机作为控制端时运行：hb promote"
