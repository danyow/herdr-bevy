#!/bin/sh
# hb 自建 DERP：derper 提供中转和 STUN，准入服务只放行舰队节点。
# 用法：install.sh on|off <监听地址> <公网 IP> <DERP TCP 端口> <STUN UDP 端口> <准入端口>
# 由 hb role change <设备> --add/--remove tailnet-derp 调用，可重复执行。
set -eu

action=$1 bind_ip=$2 public_ip=$3 derp_port=$4 stun_port=$5 admit_port=$6
here=$(cd "$(dirname "$0")" && pwd)
root=/opt/hf-derp
conf=/etc/hf-derp
state=/var/lib/hf-derp
[ "$(id -u)" = 0 ] || { echo "部署 DERP 需要 root"; exit 3; }

# 准入服务由 hb internal 实现；hb role change 传入登录用户的 hb（HB_BIN）。
hf=${HB_BIN:-}
if [ -z "$hf" ]; then
    for p in "$HOME/.local/bin/hb" /usr/local/bin/hb /usr/bin/hb; do
        if [ -x "$p" ]; then hf=$p; break; fi
    done
fi
# 要用真正的文件：升级时被替换的是它。
[ ! -L "$hf" ] || hf=$(readlink -f "$hf")
if [ -z "$hf" ] || ! "$hf" internal --has derp-admit >/dev/null 2>&1; then
    echo "找不到带 internal derp-admit 的 hb；先在该机运行 hb upgrade，或用 HB_BIN=<hb 绝对路径> 指定"
    exit 2
fi

# 动手之前先确定由谁开关端口；该由扩展处理而扩展不可用时，在这里就停下。
. "$here/../firewall/firewall.sh"
hf_firewall_probe "$hf"
firewall() {
    hf_firewall "TCP $derp_port 与 UDP $stun_port" derp "$1" "$public_ip" "$derp_port" "$stun_port"
}

if [ "$action" = off ]; then
    systemctl disable --now hf-derp-admit-update.path hf-derper.service hf-derp-admit.service 2>/dev/null || true
    firewall off
    echo "DERP 已停止；$state 中的密钥和证书保留，重新启用后 CertName 不变"
    exit 0
fi
[ "$action" = on ] || { echo "未知操作 $action"; exit 2; }
[ -x "$here/derper" ] || { echo "部署包缺少 derper 二进制"; exit 2; }

install -d -m 0755 "$root" "$root/bin" "$conf"
install -m 0755 "$here/derper" "$root/bin/derper.new"
mv -f "$root/bin/derper.new" "$root/bin/derper"
# 准入服务在 ProtectHome 下运行，读不到登录用户目录里的 hb，复制一份到 $root/bin。
# 服务每次启动前以 root 从 $hf 刷新这份副本，hf-derp-admit-update.path 在 $hf 被 hb upgrade 替换后重启服务，
# 所以副本随 hb 升级自动更新；$hf 不在或太旧时保留原副本。
case $hf in
    *\'*|*' '*) echo "hb 路径不能含单引号或空格：$hf"; exit 2 ;;
esac
install -m 0755 "$hf" "$root/bin/hb.new"
mv -f "$root/bin/hb.new" "$root/bin/hb"
rm -f "$root/admit.py"
# 节点公钥不是机密，但只有 root 能改。先写临时文件再改名，准入服务不会读到半个文件。
install -m 0644 "$here/allow.json" "$conf/allow.json.new"
mv -f "$conf/allow.json.new" "$conf/allow.json"

cat > /etc/systemd/system/hf-derp-admit.service <<EOF
[Unit]
Description=hb DERP 准入（只放行舰队节点公钥）

[Service]
ExecStartPre=+/bin/sh -c 'if "\$\$1" internal --has derp-admit >/dev/null 2>&1; then install -m 0755 "\$\$1" "\$\$2.new" && mv -f "\$\$2.new" "\$\$2"; fi' refresh $hf $root/bin/hb
ExecStart=$root/bin/hb internal derp-admit $admit_port
Environment=HF_DERP_ALLOW=$conf/allow.json
DynamicUser=yes
ProtectSystem=strict
ProtectHome=yes
PrivateTmp=yes
NoNewPrivileges=yes
Restart=always
RestartSec=2

[Install]
WantedBy=multi-user.target
EOF

# hb upgrade 替换 $hf 后重启准入服务（启动前会刷新副本）；不连带重启 derper。
cat > /etc/systemd/system/hf-derp-admit-update.path <<EOF
[Unit]
Description=hb 升级后更新 DERP 准入服务用的 hb

[Path]
PathChanged=$hf
Unit=hf-derp-admit-update.service

[Install]
WantedBy=multi-user.target
EOF

cat > /etc/systemd/system/hf-derp-admit-update.service <<EOF
[Unit]
Description=hb 升级后重启 DERP 准入服务

[Service]
Type=oneshot
ExecStart=/bin/systemctl try-restart hf-derp-admit.service
EOF

cat > /etc/systemd/system/hf-derper.service <<EOF
[Unit]
Description=hb 自建 DERP 中转与 STUN
After=network-online.target hf-derp-admit.service
# 准入只在新客户端连入时查询；用 Wants 而不是 Requires，准入重启（例如 hb 升级后）不会连带重启 derper、断开中转连接。
Wants=network-online.target hf-derp-admit.service

[Service]
ExecStart=$root/bin/derper -c $state/derper.key -a $bind_ip:$derp_port -http-port -1 -stun-port $stun_port -certmode manual -hostname $public_ip -certdir $state/certs -home blank -verify-client-url http://127.0.0.1:$admit_port/ -verify-client-url-fail-open=false
DynamicUser=yes
StateDirectory=hf-derp
ProtectSystem=strict
ProtectHome=yes
PrivateTmp=yes
NoNewPrivileges=yes
Restart=always
RestartSec=3

[Install]
WantedBy=multi-user.target
EOF

systemctl daemon-reload
systemctl enable hf-derp-admit.service hf-derper.service hf-derp-admit-update.path >/dev/null 2>&1
systemctl restart hf-derp-admit-update.path
systemctl restart hf-derp-admit.service hf-derper.service
firewall on

# 首次启动时 derper 生成自签名证书；客户端靠 derpMap 中的 CertName 固定这张证书。
cert="$state/certs/$public_ip.crt"
i=0
while [ ! -s "$cert" ] && [ $i -lt 30 ]; do sleep 0.5; i=$((i + 1)); done
[ -s "$cert" ] || { echo "derper 没有生成证书"; journalctl -u hf-derper.service -n 20 --no-pager; exit 1; }
systemctl is-active --quiet hf-derper.service || { echo "derper 未运行"; journalctl -u hf-derper.service -n 20 --no-pager; exit 1; }
certname=$("$hf" internal derp-certname "$cert")
echo "$certname" > "$conf/certname"
echo "HF_DERP_CERTNAME=$certname"
