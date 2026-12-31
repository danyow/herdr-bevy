#!/bin/sh
# hb EasyTier 备用组网：成员建虚拟网卡（Linux 为 et-hf，macOS 为系统分配的 utun），发现节点只转发并监听公网端口。
# 用法：install.sh [--from <部署包目录>] on|off <设备名> <虚拟地址或空> <端口> <公网 IP 或空> [easytier-core 参数...]
# 由 hb role change <设备> --add/--remove easytier 调用，可重复执行；网络密钥随部署包传来（secret 文件）。
#
# macOS 上本脚本由 bootstrap 安装为 root 所有的 /opt/hf/libexec/easytier-apply，sudoers 只对它免密。
# 旁边有哈希登记 easytier.sha256 时进入受管模式：二进制必须与登记一致，参数只接受白名单。
set -eu

self=$(cd "$(dirname "$0")" && pwd)
here=$self
if [ "${1:-}" = --from ]; then
    here=$(cd "$2" && pwd)
    shift 2
fi
action=$1 name=$2 ip=$3 port=$4 public_ip=$5
shift 5
system=$(uname -s)
root=/opt/hf-easytier
conf=/etc/hf-easytier
unit=/etc/systemd/system/hf-easytier.service
label=com.hf.easytier
plist=/Library/LaunchDaemons/$label.plist
[ "$(id -u)" = 0 ] || { echo "部署 EasyTier 需要 root"; exit 3; }

managed() {
    # 受管模式：参数白名单、拒绝发现节点；把二进制和密钥先复制到 root 临时目录再校验，避免校验后被替换。
    [ -f "$self/easytier.sha256" ] || return 0
    case $name in *[!A-Za-z0-9._-]*|'') echo "设备名不合法：$name"; exit 2;; esac
    case $port in *[!0-9]*|'') echo "端口不合法：$port"; exit 2;; esac
    case $ip in *[!0-9./]*) echo "虚拟地址不合法：$ip"; exit 2;; esac
    [ -z "$public_ip" ] || { echo "受管入口不部署发现节点"; exit 2; }
    mode=flag
    for item in "$@"; do
        case $item in
            --private-mode|--rpc-portal|-l|-p|--disable-p2p|--disable-tcp-hole-punching|--disable-udp-hole-punching|\
            --disable-ipv6|--lazy-p2p|--need-p2p|--enable-kcp-proxy|--enable-quic-proxy|--default-protocol|--bind-device)
                mode=one; continue;;
            --latency-first) mode=flag; continue;;
            --stun-servers) mode=many; continue;;
            -*) echo "不允许的参数：$item"; exit 2;;
        esac
        [ "$mode" != flag ] || { echo "多余的参数值：$item"; exit 2; }
        case $item in *[!A-Za-z0-9.:/_-]*) echo "参数值不合法：$item"; exit 2;; esac
        [ "$mode" = one ] && mode=flag
    done
    [ "$action" = on ] || return 0
    staged=$(mktemp -d)
    trap 'rm -rf "$staged"' EXIT
    for file in easytier-core easytier-cli secret; do
        [ -f "$here/$file" ] || { echo "部署包缺少 $file"; exit 2; }
        cat "$here/$file" > "$staged/$file"
    done
    chmod 755 "$staged/easytier-core" "$staged/easytier-cli"
    (cd "$staged" && shasum -a 256 -c "$self/easytier.sha256" >/dev/null 2>&1) || {
        echo "二进制与 bootstrap 登记的哈希不一致；版本变化后在设备上重新运行 hb easytier bootstrap 给出的命令"; exit 4; }
    here=$staged
}

hf_bin() {
    # 开关端口时用。sudo 会重置 HOME，再按 SUDO_USER 找登录用户的 hb。
    for p in "${HB_BIN:-}" "$HOME/.local/bin/hb" /usr/local/bin/hb /usr/bin/hb; do
        if [ -n "$p" ] && [ -x "$p" ]; then echo "$p"; return 0; fi
    done
    if [ -n "${SUDO_USER:-}" ]; then
        p=$(getent passwd "$SUDO_USER" | cut -d: -f6)/.local/bin/hb
        if [ -x "$p" ]; then echo "$p"; return 0; fi
    fi
    command -v hb 2>/dev/null || true
}

firewall() {
    # 只有发现节点监听公网端口。
    [ -n "$public_ip" ] || return 0
    hf_firewall "TCP/UDP $port" easytier "$1" "$public_ip" "$port"
}

unload() {
    # launchctl bootout 返回时服务可能还在卸载，紧接着 bootstrap 会报 5: Input/output error。
    launchctl bootout "system/$label" 2>/dev/null || true
    i=0
    while launchctl print "system/$label" >/dev/null 2>&1 && [ $i -lt 40 ]; do sleep 0.25; i=$((i + 1)); done
}

managed "$@"
# 发现节点在动手之前先确定由谁开关端口；该由扩展处理而扩展不可用时，在这里就停下。
if [ -n "$public_ip" ]; then
    . "$self/../firewall/firewall.sh"
    hf_firewall_probe "$(hf_bin)"
fi

if [ "$action" = off ]; then
    if [ "$system" = Darwin ]; then
        unload
        rm -f "$plist"
        rm -rf "$root" "$conf"
    else
        systemctl disable --now hf-easytier.service 2>/dev/null || true
        rm -f "$unit"
        rm -rf "$root" "$conf"
        systemctl daemon-reload
        firewall off
    fi
    echo "EasyTier 已停止并移除"
    exit 0
fi
[ "$action" = on ] || { echo "未知操作 $action"; exit 2; }
[ -x "$here/easytier-core" ] && [ -s "$here/secret" ] || { echo "部署包缺少 easytier-core 或网络密钥"; exit 2; }
case $(cat "$here/secret") in *[!A-Za-z0-9_-]*|'') echo "网络密钥格式不对"; exit 2;; esac

install -d -m 755 "$root"
install -d -m 700 "$conf"
install -m 755 "$here/easytier-core" "$here/easytier-cli" "$root/"
umask 077
printf 'ET_NETWORK_NAME=hf-easytier\nET_NETWORK_SECRET=%s\n' "$(cat "$here/secret")" > "$conf/env"
umask 022

args="--hostname $name"
if [ -n "$ip" ]; then
    args="$args --ipv4 $ip"
    # macOS 的 TUN 只能用系统分配的 utun 名称。
    [ "$system" = Darwin ] || args="$args --dev-name et-hf"
else
    args="$args --no-tun"
fi
for item in "$@"; do args="$args $item"; done

if [ "$system" = Darwin ]; then
    # launchd 没有 EnvironmentFile：由 root 所有的包装脚本读取密钥后 exec。
    cat > "$root/run.sh" <<RUN
#!/bin/sh
# 由 hb 角色 easytier 生成，手工修改会在下次部署时被覆盖。
set -a
. $conf/env
set +a
exec $root/easytier-core $args
RUN
    chmod 755 "$root/run.sh"
    cat > "$plist" <<PLIST
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<!-- 由 hb 角色 easytier 生成，手工修改会在下次部署时被覆盖。 -->
<plist version="1.0">
<dict>
  <key>Label</key><string>$label</string>
  <key>ProgramArguments</key><array><string>/bin/sh</string><string>$root/run.sh</string></array>
  <key>RunAtLoad</key><true/>
  <key>KeepAlive</key><true/>
  <key>StandardOutPath</key><string>/var/log/hf-easytier.log</string>
  <key>StandardErrorPath</key><string>/var/log/hf-easytier.log</string>
</dict>
</plist>
PLIST
    chmod 644 "$plist"
    unload
    # 旧服务刚卸载时仍可能报 5: Input/output error，稍等重试，避免服务停在未加载的状态。
    i=0
    until launchctl bootstrap system "$plist"; do
        i=$((i + 1))
        [ $i -lt 5 ] || exit 1
        sleep 2
    done
    sleep 3
    pgrep -f "$root/easytier-core" >/dev/null || { tail -n 20 /var/log/hf-easytier.log 2>/dev/null; exit 1; }
    echo "EasyTier 已运行（${name}）"
    exit 0
fi

cat > "$unit" <<UNIT
# 由 hb 角色 easytier 生成，手工修改会在下次部署时被覆盖。
[Unit]
Description=hb EasyTier 备用组网（${name}）
After=network-online.target tailscaled.service
Wants=network-online.target

[Service]
EnvironmentFile=$conf/env
ExecStart=$root/easytier-core $args
Restart=always
RestartSec=5

[Install]
WantedBy=multi-user.target
UNIT
systemctl daemon-reload
firewall on
systemctl enable hf-easytier.service >/dev/null 2>&1
systemctl restart hf-easytier.service
sleep 2
systemctl is-active --quiet hf-easytier.service || { journalctl -u hf-easytier.service -n 20 --no-pager; exit 1; }
echo "EasyTier 已运行（${name}）"
