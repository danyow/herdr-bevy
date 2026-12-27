#!/bin/sh
# hb EasyTier 的 macOS 一次性提权：安装 root 所有的受管入口，并只为它配置 NOPASSWD。
# 用法：sudo sh bootstrap-macos.sh（由 hb easytier bootstrap <设备> 推送并给出完整命令）。
# EasyTier 版本变化后重新运行一次，以更新二进制哈希登记。
set -eu

here=$(cd "$(dirname "$0")" && pwd)
dir=/opt/hf/libexec
apply=$dir/easytier-apply
pins=$dir/easytier.sha256
rule=/etc/sudoers.d/hf-easytier

[ "$(uname -s)" = Darwin ] || { echo "只用于 macOS"; exit 2; }
[ "$(id -u)" = 0 ] || { echo "请用 sudo 运行"; exit 3; }
user=${SUDO_USER:-}
case $user in ''|root|*[!A-Za-z0-9._-]*) echo "请以登录用户身份用 sudo 运行（SUDO_USER 为空或不合法）"; exit 2;; esac
[ -s "$here/install.sh" ] && [ -s "$here/easytier.sha256" ] || { echo "缺少 install.sh 或 easytier.sha256"; exit 2; }
grep -Eq '^[[:space:]]*[#@]includedir[[:space:]]+(/private)?/etc/sudoers\.d' /etc/sudoers || {
    echo "/etc/sudoers 没有包含 /etc/sudoers.d，未做任何修改"; exit 2; }

install -d -o root -g wheel -m 755 /opt/hf "$dir"
# sudoers 按路径放行，路径上任何一级可被普通用户改写都会让免密等于无防护。
for path in /opt /opt/hf "$dir"; do
    [ -d "$path" ] && [ ! -L "$path" ] || { echo "$path 不是普通目录"; exit 2; }
    [ "$(stat -f %u "$path")" = 0 ] || { echo "$path 不属于 root"; exit 2; }
    case $(stat -f %Sp "$path") in ?????w????|????????w?) echo "$path 可被他人写入"; exit 2;; esac
done
install -o root -g wheel -m 755 "$here/install.sh" "$apply"
install -o root -g wheel -m 644 "$here/easytier.sha256" "$pins"

tmp=$(mktemp)
trap 'rm -f "$tmp"' EXIT
printf '# 由 hb easytier bootstrap 生成：只允许免密运行 EasyTier 受管入口。\n%s ALL=(root) NOPASSWD: %s\n' "$user" "$apply" > "$tmp"
visudo -cf "$tmp" >/dev/null || { echo "sudoers 校验失败，未写入"; exit 1; }
install -o root -g wheel -m 440 "$tmp" "$rule"

echo "已安装 ${apply}，并为 $user 配置免密运行"
echo "回到控制端执行 hb role change <设备> --add easytier --apply --confirm"
