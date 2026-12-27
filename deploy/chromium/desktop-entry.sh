#!/bin/sh
# 每次启动时把只读镜像中的配置复制到临时运行目录。
set -eu
# hc 和部分非登录命令不会读取 shell 启动文件，因此把 Agent 工具目录补进运行环境。
case ":${PATH:-}:" in
  *:/agent-home/.local/bin:*) ;;
  *) PATH="/agent-home/.local/bin:${PATH:-/usr/local/bin:/usr/bin:/bin}" ;;
esac
export PATH
# Claude Code 和其他程序的临时目录在持久盘上，启动时清空，保持与原 /tmp 内存盘相同的重启即清空语义。
rm -rf /agent-home/.cache/claude-tmp /agent-home/.cache/tmp
install -d -m 0700 -o 1000 -g 1000 /agent-home/.cache /agent-home/.cache/tmp /agent-home/.cache/claude-tmp
mkdir -p /run/herdr-nginx /run/herdr-nginx-data /run/herdr-nginx-log
cp -a /opt/herdr-nginx-default/. /run/herdr-nginx/
cp -a /opt/herdr-defaults /run/herdr-defaults
chmod 700 /run/herdr-defaults
# Docker 转发来自宿主机桥接地址。容器内的 Chromium 没有该来源地址。
gateway=$(ip -4 route show default | awk '$1 == "default" && $2 == "via" { print $3; exit }')
allow=
case "$gateway" in
  ''|*[!0-9.]*) ;;
  *) allow="allow $gateway;" ;;
esac
sed -i "s/TERMINAL_GATEWAY/$allow/" /run/herdr-defaults/default.conf
exec /init
