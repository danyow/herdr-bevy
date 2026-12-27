#!/bin/sh
# 在单台 VPS 上创建或更新固定的 chromium 工作容器；失败时保留现场供回滚检查。
set -eu

# 所有路径与资源限制都由调用方显式传入，避免脚本猜测生产节点配置。
image=${HF_CHROMIUM_IMAGE:?请设置 HF_CHROMIUM_IMAGE（必须包含 @sha256 摘要）}
hostname=${HF_CHROMIUM_HOSTNAME:?请设置 HF_CHROMIUM_HOSTNAME}
agent_home=${HF_CHROMIUM_AGENT_HOME:?请设置 HF_CHROMIUM_AGENT_HOME}
hostkeys=${HF_CHROMIUM_HOSTKEYS:?请设置 HF_CHROMIUM_HOSTKEYS}
authorized=${HF_CHROMIUM_AUTHORIZED:?请设置 HF_CHROMIUM_AUTHORIZED}
volume=${HF_CHROMIUM_CONFIG_VOLUME:?请设置 HF_CHROMIUM_CONFIG_VOLUME}
restart=${HF_CHROMIUM_RESTART:?请设置 HF_CHROMIUM_RESTART}
memory=${HF_CHROMIUM_MEMORY:?请设置 HF_CHROMIUM_MEMORY}
cpus=${HF_CHROMIUM_CPUS:?请设置 HF_CHROMIUM_CPUS}
base=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)
target=/opt/chromium

# 固定摘要防止节点在不同时间拉到不同镜像。
case "$image" in
    *@sha256:*) ;;
    *) printf '镜像必须使用固定 manifest 摘要：%s\n' "$image" >&2; exit 2 ;;
esac
case "$restart" in
    no|unless-stopped) ;;
    *) printf 'restart 只能是 no 或 unless-stopped：%s\n' "$restart" >&2; exit 2 ;;
esac
if [ "$(id -u)" -ne 0 ]; then
    printf '请在目标 VPS 上以 root 运行。\n' >&2
    exit 2
fi

# 先验证持久化入口，缺少目录时拒绝启动并提示先恢复数据。
for path in "$agent_home" "$hostkeys"; do
    test -d "$path" || { printf '持久目录不存在：%s\n' "$path" >&2; exit 1; }
done
test -f "$authorized" || { printf '授权文件不存在：%s\n' "$authorized" >&2; exit 1; }

# 配置目录只允许管理员读取，镜像摘要与节点差异写入 .env。
install -d -m 0700 "$target"
# 从目标目录直接执行时，源文件与目标相同；此时保留已校验文件。
if [ "$base/compose.yaml" != "$target/compose.yaml" ]; then
    install -m 0644 "$base/compose.yaml" "$target/compose.yaml"
fi
umask 077
{
    printf 'HF_CHROMIUM_IMAGE=%s\n' "$image"
    printf 'HF_CHROMIUM_HOSTNAME=%s\n' "$hostname"
    printf 'HF_CHROMIUM_AGENT_HOME=%s\n' "$agent_home"
    printf 'HF_CHROMIUM_HOSTKEYS=%s\n' "$hostkeys"
    printf 'HF_CHROMIUM_AUTHORIZED=%s\n' "$authorized"
    printf 'HF_CHROMIUM_CONFIG_VOLUME=%s\n' "$volume"
    printf 'HF_CHROMIUM_RESTART=%s\n' "$restart"
    printf 'HF_CHROMIUM_MEMORY=%s\n' "$memory"
    printf 'HF_CHROMIUM_CPUS=%s\n' "$cpus"
} >"$target/.env"

cd "$target"
# 镜像必须先由受控认证流程拉取；这里不处理 PAT，避免写入 shell 历史或配置文件。
docker image inspect "$image" >/dev/null 2>&1 || {
    printf '固定镜像尚未拉取：%s\n' "$image" >&2
    exit 1
}

if docker compose version >/dev/null 2>&1; then
    # 新系统使用 Compose，保留统一模板和配置校验。
    docker volume inspect "$volume" >/dev/null 2>&1 || docker volume create "$volume" >/dev/null
    docker compose config -q
    if docker inspect chromium >/dev/null 2>&1; then
        label=$(docker inspect --format '{{index .Config.Labels "com.docker.compose.project.working_dir"}}' chromium 2>/dev/null || true)
        if [ "$label" != "$target" ]; then
            printf '已存在同名 chromium，但不属于 %s；请先确认并迁移。\n' "$target" >&2
            exit 1
        fi
    fi
    docker compose up -d --no-build --pull never
else
    # Debian 11 的 Docker 没有 Compose 插件，使用等价的受管 docker create。
    image_id=$(docker image inspect --format '{{.Id}}' "$image")
    docker volume inspect "$volume" >/dev/null
    if docker inspect chromium >/dev/null 2>&1; then
        managed=$(docker inspect --format '{{index .Config.Labels "io.hf.chromium.managed"}}' chromium 2>/dev/null || true)
        actual_id=$(docker inspect --format '{{.Image}}' chromium)
        if [ "$managed" != 1 ] || [ "$actual_id" != "$image_id" ]; then
            printf '已存在未经本安装器管理或镜像不一致的 chromium，拒绝覆盖。\n' >&2
            exit 1
        fi
        docker start chromium >/dev/null
    else
        docker create --name chromium --hostname "$hostname" \
            --restart "$restart" --read-only --cpus "$cpus" --memory "$memory" \
            --pids-limit 768 --shm-size 512m \
            --sysctl net.ipv6.conf.all.disable_ipv6=1 --security-opt no-new-privileges \
            --tmpfs /run:exec,size=96m --tmpfs /tmp:exec,size=256m,mode=1777 \
            --log-driver json-file --log-opt max-size=10m --log-opt max-file=3 \
            --health-cmd 'pgrep -x selkies >/dev/null && pgrep -x chromium >/dev/null && curl -fsS --max-time 5 -o /dev/null http://127.0.0.1:3000/' \
            --health-interval 15s --health-timeout 6s --health-retries 4 --health-start-period 45s \
            -p 127.0.0.1:22224:2222 -p 127.0.0.1:3000:3000 -p 127.0.0.1:3002:3002 -e DISABLE_IPV6=true \
            -e SELKIES_AUDIO_ENABLED=false -e SELKIES_MICROPHONE_ENABLED=false \
            -e SELKIES_UI_SIDEBAR_SHOW_AUDIO_SETTINGS=false \
            --mount type=bind,src="$agent_home",dst=/agent-home \
            --mount type=bind,src="$hostkeys",dst=/run/hostkeys \
            --mount type=bind,src="$authorized",dst=/run/keys/authorized_keys,readonly \
            --mount type=volume,src="$volume",dst=/config \
            --label io.hf.chromium.managed=1 "$image" >/dev/null
        docker start chromium >/dev/null
    fi
fi

# 等待健康状态和页面响应，避免安装脚本在 Selkies 尚未监听时报告成功。
attempt=0
while [ "$attempt" -lt 60 ]; do
    state=$(docker inspect --format '{{.State.Status}}' chromium 2>/dev/null || true)
    health=$(docker inspect --format '{{if .State.Health}}{{.State.Health.Status}}{{else}}-{{end}}' chromium 2>/dev/null || true)
    if [ "$state" = running ] && { [ "$health" = healthy ] || [ "$health" = - ]; } && \
       curl -fsS --max-time 4 -o /dev/null http://127.0.0.1:3000/; then
        printf 'chromium 已就绪：%s\n' "$image"
        exit 0
    fi
    attempt=$((attempt + 1))
    sleep 1
done

# 超时只输出少量日志，完整容器保留供人工检查。
docker logs --tail 80 chromium >&2 2>&1 || true
printf 'chromium 健康检查超时；未自动删除容器。\n' >&2
exit 1
