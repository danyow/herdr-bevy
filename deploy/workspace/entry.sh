#!/bin/sh
# 工作区容器入口：准备主机密钥，监管 hb 守护进程，前台运行 sshd。
set -eu
key=/run/hostkeys/ssh_host_ed25519_key
if [ ! -f "$key" ]; then
  ssh-keygen -q -t ed25519 -N '' -f "$key"
fi

# 临时目录在持久盘上，启动时清空，保持与 /tmp 内存盘相同的重启即清空语义。
rm -rf /agent-home/.cache/tmp /agent-home/.cache/claude-tmp
mkdir -p /agent-home/.cache
install -d -m 0700 /agent-home/.cache/tmp /agent-home/.cache/claude-tmp

# 容器没有 systemd：hb 安装后由这里保持 hb daemon 运行。
# hb daemon restart 结束旧进程后，这个循环会先拉起新进程；重复启动由 hb 的 daemon.lock 拦截。
(
  while :; do
    hb=/agent-home/.local/bin/hb
    if [ -x "$hb" ]; then
      "$hb" daemon >>/agent-home/.local/state/hf-daemon.out 2>&1 || true
    fi
    sleep 10
  done
) &

exec /usr/sbin/sshd -D -e -f /etc/ssh/sshd_config
