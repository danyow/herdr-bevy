#!/bin/sh
# 安卓桌面按需启动所需的宿主机 systemd drop-in：Waydroid LXC 随桌面单元一起停止，按需停止的退出码 143 记为正常。
# 用法：on-demand.sh on|off <桌面单元名，如 my-waydroid.service>
# 由 android 角色（服务 lifecycle = "on_demand"）的 hb role change / hb role init 调用，可重复执行。
set -eu

action=${1:-} unit=${2:-}
[ "$(id -u)" = 0 ] || { echo "写 systemd drop-in 需要 root"; exit 3; }
case $unit in *.service) ;; *) echo "单元名不对：$unit"; exit 2;; esac
lxc=/etc/systemd/system/waydroid-container.service.d/hf-on-demand.conf
own=/etc/systemd/system/$unit.d/hf-on-demand.conf

if [ "$action" = off ]; then
    rm -f "$lxc" "$own"
    systemctl daemon-reload
    echo "已移除安卓按需启动的 drop-in"
    exit 0
fi
[ "$action" = on ] || { echo "未知操作 $action"; exit 2; }
install -d -m 0755 "$(dirname "$lxc")" "$(dirname "$own")"
printf '# 由 hb android 角色管理：Waydroid LXC 随 %s 一起停止，空闲时不常驻占内存。\n[Unit]\nPartOf=%s\n' "$unit" "$unit" > "$lxc"
printf '# 由 hb android 角色管理：按需停止时脚本以 SIGTERM 退出（143），属于正常停止。\n[Service]\nSuccessExitStatus=143\n' > "$own"
systemctl daemon-reload
echo "已写入安卓按需启动的 drop-in（${unit}）"
