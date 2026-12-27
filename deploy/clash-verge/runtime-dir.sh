#!/bin/sh
# Clash Verge Rev 的服务开机恢复内核时要用 /run/clash-verge-service/users/<uid>，但不会自己建这个目录；
# /run 每次开机都会清空，恢复失败后内核不再自动启动。这里用 systemd-tmpfiles 在开机时建好。
# 用法：runtime-dir.sh on|off [登录用户]
# 由 clash-client 角色的 hb role change / hb role init 调用，可重复执行；没装 clash-verge-service 时跳过。
set -eu

action=${1:-} user=${2:-$(id -un)}
conf=/etc/tmpfiles.d/hf-clash-verge.conf
case $action in on|off) ;; *) echo "未知操作 $action"; exit 2;; esac
if [ "$(id -u)" != 0 ]; then
    sudo -n true 2>/dev/null || { echo "写 /etc/tmpfiles.d 需要 root 或免密 sudo"; exit 3; }
    exec sudo -n sh "$0" "$action" "$user"
fi

if [ "$action" = off ]; then
    rm -f "$conf"
    echo "已移除 Clash Verge 运行目录规则"
    exit 0
fi
if ! systemctl cat clash-verge-service.service >/dev/null 2>&1; then
    echo "没有安装 clash-verge-service，无需运行目录规则"
    exit 0
fi
uid=$(id -u "$user") group=$(id -gn "$user")
tmp=$(mktemp "$conf.XXXXXX")
{
    echo '# 由 hb clash-client 角色管理：Clash Verge Rev 的服务开机恢复内核前不会自建用户目录（/run 每次开机清空）。'
    echo 'd /run/clash-verge-service 0755 root root -'
    echo 'd /run/clash-verge-service/users 0755 root root -'
    echo "d /run/clash-verge-service/users/$uid 0700 $user $group -"
} > "$tmp"
chmod 0644 "$tmp"
mv "$tmp" "$conf"
systemd-tmpfiles --create "$conf"
echo "已写入 Clash Verge 运行目录规则（${user}，uid ${uid}）"
