#!/bin/sh
# hb 磁盘维护：限制 systemd 日志总量，每周清理缓存和旧镜像。
# 用法：install.sh on <日志上限> [镜像仓库…] | install.sh off
# 由 hb role change <设备> --add/--remove disk-care 或 hb role init 调用，可重复执行。
set -eu

action=${1:-}
here=$(cd "$(dirname "$0")" && pwd)
root=/opt/hf-disk-care
conf=/etc/hf-disk-care
dropin=/etc/systemd/journald.conf.d/hf-size.conf
[ "$(id -u)" = 0 ] || { echo "磁盘维护需要 root"; exit 3; }
command -v systemctl >/dev/null || { echo "磁盘维护需要 systemd"; exit 3; }

if [ "$action" = off ]; then
    systemctl disable --now hf-disk-care.timer 2>/dev/null || true
    rm -f /etc/systemd/system/hf-disk-care.service /etc/systemd/system/hf-disk-care.timer "$dropin"
    rm -rf "$root" "$conf"
    systemctl daemon-reload
    systemctl restart systemd-journald
    echo "已停用磁盘维护，日志上限恢复系统默认"
    exit 0
fi
[ "$action" = on ] || { echo "未知操作 $action"; exit 2; }
journal_max=${2:?缺少日志上限}
shift 2
case $journal_max in *[!0-9KMG]*|'') echo "日志上限格式不对：${journal_max}（例如 300M）"; exit 2;; esac

install -d -m 0755 "$(dirname "$dropin")" "$root" "$conf"
printf '# 由 hb disk-care 角色管理，请勿手改；改 role_params.<设备>.disk-care.journal_max 后 hb role init。\n[Journal]\nSystemMaxUse=%s\n' \
    "$journal_max" > "$dropin"
printf '%s\n' "$@" > "$conf/images"
install -m 0755 "$here/clean.sh" "$root/clean.sh"

cat > /etc/systemd/system/hf-disk-care.service <<EOF
[Unit]
Description=hb 磁盘维护：清理缓存和旧镜像

[Service]
Type=oneshot
ExecStart=$root/clean.sh
EOF
cat > /etc/systemd/system/hf-disk-care.timer <<EOF
[Unit]
Description=每周运行 hb 磁盘维护

[Timer]
OnCalendar=weekly
RandomizedDelaySec=1h
Persistent=true

[Install]
WantedBy=timers.target
EOF
systemctl daemon-reload
systemctl restart systemd-journald
journalctl --vacuum-size="$journal_max" >/dev/null 2>&1 || true
systemctl enable --now hf-disk-care.timer
"$root/clean.sh"
echo "磁盘维护已启用：日志上限 ${journal_max}，每周清理一次"
