#!/bin/sh
# hf-disk-care 1
# 小盘 VPS 的定期清理，由 hf-disk-care.timer 每周执行，也可手动运行。只清缓存和不再使用的镜像，不碰数据。
# 上面第二行的版本号供 hb role check 核对；改动清理内容时一起加一。
set -u

say() { printf '%s\n' "$*"; }
size() { df -Pk / | awk 'NR==2 { printf "%.1fG", $4 / 1048576 }'; }
say "清理前剩余 $(size)"

# 宿主机的包管理和工具缓存，用到时会重新下载。
command -v apt-get >/dev/null && apt-get clean && say "已清 apt 缓存"
for uv in /root/.local/bin/uv "$(command -v uv 2>/dev/null)"; do
    [ -x "$uv" ] && { "$uv" cache clean >/dev/null 2>&1 && say "已清 root 的 uv 缓存"; break; }
done
command -v npm >/dev/null && npm cache clean --force >/dev/null 2>&1 && say "已清 root 的 npm 缓存"

if command -v docker >/dev/null && docker info >/dev/null 2>&1; then
    # 只删登记仓库里、没有任何容器（含已停止的）引用、且比在用版本旧的镜像；
    # 比在用版本新的镜像可能是预先拉好、准备切换的，保留。
    used=$(docker ps -aq | xargs -r docker inspect --format '{{.Image}}' 2>/dev/null | sort -u)
    for repo in $(cat /etc/hf-disk-care/images 2>/dev/null); do
        newest_used=$(for id in $(docker images --no-trunc -q "$repo" | sort -u); do
            echo "$used" | grep -qx "$id" && docker inspect --format '{{.Created}}' "$id"
        done | sort | tail -1)
        [ -n "$newest_used" ] || continue
        for id in $(docker images --no-trunc -q "$repo" | sort -u); do
            echo "$used" | grep -qx "$id" && continue
            created=$(docker inspect --format '{{.Created}}' "$id")
            [ "$created" \< "$newest_used" ] || continue
            docker rmi "$id" >/dev/null 2>&1 && say "已删除旧镜像 $repo ${id#sha256:}"
        done
    done
    # 容器内 agent 家目录（挂载到 /agent-home）的缓存，以容器内的家目录属主执行。
    for c in $(docker ps -q); do
        src=$(docker inspect --format '{{range .Mounts}}{{if eq .Destination "/agent-home"}}{{.Source}}{{end}}{{end}}' "$c")
        [ -n "$src" ] && [ -d "$src" ] || continue
        name=$(docker inspect --format '{{.Name}}' "$c"); name=${name#/}
        docker exec -u "$(stat -c %u "$src")" -e HOME=/agent-home "$c" sh -c '
            PATH="$HOME/.local/bin:$PATH"
            command -v uv >/dev/null && uv cache clean >/dev/null 2>&1
            command -v npm >/dev/null && npm cache clean --force >/dev/null 2>&1
            rm -f "$HOME"/.local/bin/agy.*.old
            true' && say "已清 $name 的 agent 缓存"
    done
fi
say "清理后剩余 $(size)"
