#!/usr/bin/env bash
# 发布新版本：改版本号，推到 release/ 分支，等 CI 跑完全部测试和四平台构建，再原子推送主线与标签，标签触发发布工作流建好草稿，最后在本机签名并公开。
# 用法：在需求分支上执行 scripts/release.sh [--minor] "<摘要>"。默认增加第三段版本号，--minor 增加第二段。
# 失败后用同样的参数重试，会复用已创建的发布提交。
#
# HB_RELEASE_REPO 换成别的仓库，用于预演；HB_RELEASE_WAIT_SECONDS 是等待工作流出现的秒数，默认 300。
set -euo pipefail
usage='用法：scripts/release.sh [--minor] "<摘要>"'
minor=0
if [ "${1:-}" = --minor ]; then minor=1; shift; fi
[ $# = 1 ] && [ -n "$1" ] && [ "${1#-}" = "$1" ] || { echo "$usage" >&2; exit 2; }
summary=$1
repo=${HB_RELEASE_REPO:-danyow/herdr-bevy}
wait_seconds=${HB_RELEASE_WAIT_SECONDS:-300}
[[ $wait_seconds =~ ^[1-9][0-9]*$ ]] || { echo 'HB_RELEASE_WAIT_SECONDS 必须为正整数' >&2; exit 2; }
cd "$(git rev-parse --show-toplevel)"
# 读配置里的原始地址，不受 insteadOf 改写影响。
origin=$(git config --get remote.origin.url || true)
case ${origin%.git} in
    "https://github.com/$repo"|"git@github.com:$repo"|"ssh://git@github.com/$repo") ;;
    *) echo "origin 不是 ${repo}：${origin:-（无）}" >&2; exit 1 ;;
esac
branch=$(git symbolic-ref --quiet --short HEAD) || { echo '请使用需求分支，不能在分离的 HEAD 上发版' >&2; exit 1; }
[[ $branch != main ]] || { echo '请在需求分支发版' >&2; exit 1; }
[ -z "$(git status --porcelain)" ] || { echo '工作树有未提交的改动' >&2; exit 1; }
git fetch -q origin
base=$(git rev-parse origin/main)
git merge-base --is-ancestor "$base" HEAD || { echo '需求分支未包含最新主线，请先整合' >&2; exit 1; }

toml_version() { sed -n 's/^version = "\(.*\)"$/\1/p' | head -1; }
# Cargo.lock 里没有 source 的包就是工作区成员。
lock_versions() { awk 'BEGIN{RS="";FS="\n"} /\[\[package\]\]/ && !/\nsource = /{for(i=1;i<=NF;i++) if ($i ~ /^version = /) {gsub(/^version = "|"$/,"",$i); print $i}}' Cargo.lock | sort -u; }
old=$(git show origin/main:Cargo.toml | toml_version)
[[ $old =~ ^([0-9]+)\.([0-9]+)\.([0-9]+)$ ]] || { echo "主线的版本号无效：$old" >&2; exit 1; }
if [ "$minor" = 1 ]; then new="${BASH_REMATCH[1]}.$((BASH_REMATCH[2] + 1)).0"; else new="${BASH_REMATCH[1]}.${BASH_REMATCH[2]}.$((BASH_REMATCH[3] + 1))"; fi
current=$(toml_version < Cargo.toml)
tag="v$new"
title="发布 ${new}：$summary"
# 没有签名私钥就发不了版，先核对，免得跑完测试才发现。
HB_RELEASE_REPO=$repo scripts/sign-release.sh --check
version_files=(herdr-plugin.toml Cargo.toml Cargo.lock)
pending=0
# 创建提交前失败时，撤回本脚本写入的版本号。
restore_pending() { if [ "$pending" = 1 ]; then git restore --staged --worktree -- "${version_files[@]}" || true; fi; }
trap restore_pending EXIT
if [ "$current" = "$old" ]; then
    pending=1
    # 不用 sed -i 和 awk 的 GNU 扩展，在 macOS 上也能发版。
    python3 -I - "$old" "$new" <<'PY'
import re, sys
old, new = (f'version = "{v}"' for v in sys.argv[1:])
def edit(name, change):
    with open(name, encoding="utf-8") as f:
        text = f.read()
    with open(name, "w", encoding="utf-8") as f:
        f.write(change(text))
for name in ("herdr-plugin.toml", "Cargo.toml"):
    edit(name, lambda text: text.replace(old, new, 1))
edit("Cargo.lock", lambda text: re.sub(r"(?ms)^\[\[package\]\]\n.*?(?=^\[\[|\Z)", lambda m: m[0] if "\nsource = " in m[0] else m[0].replace(old, new, 1), text))
PY
    git add -- "${version_files[@]}"
    git commit -q -m "$title"
    pending=0
elif [ "$current" = "$new" ] && git log --format=%s "$base..HEAD" | grep -xF -- "$title" > /dev/null; then
    # 上次 CI 没通过时，之后可以再补修复提交，标签打在最新的提交上。
    echo "复用已有的发布提交，发布 $(git rev-parse --short HEAD)"
else
    echo '当前版本与主线版本不一致，或发布提交的摘要不匹配' >&2
    exit 1
fi
versions=$({ toml_version < herdr-plugin.toml; toml_version < Cargo.toml; lock_versions; } | sort -u)
[ "$versions" = "$new" ] || { echo "各处版本号不一致：$versions" >&2; exit 1; }
commit=$(git rev-parse HEAD)
if [ -n "$(git ls-remote origin "refs/tags/$tag")" ]; then echo "远端已有标签 $tag" >&2; exit 1; fi

# 取最近一次 push 触发的运行编号：<工作流> <分支或标签> <提交>
find_run() {
    local run elapsed=0
    while :; do
        run=$(gh run list -R "$repo" --workflow "$1" --event push --branch "$2" --commit "$3" --limit 1 --json databaseId --jq '.[0].databaseId // empty')
        if [ -n "$run" ]; then echo "$run"; return; fi
        [ "$elapsed" -lt "$wait_seconds" ] || return 1
        sleep 5
        elapsed=$((elapsed + 5))
    done
}
# 主线保护要求提交先通过 CI，而且只认 push 触发的检查，所以推到 release/ 分支，不手动触发。
candidate="release/$tag"
git push -q origin "HEAD:refs/heads/$candidate"
run=$(find_run ci.yml "$candidate" "$commit") || { echo "没有等到 CI，请到 GitHub 查看；没有推送主线" >&2; exit 1; }
url="https://github.com/$repo/actions/runs/$run"
echo "等待 CI：$url"
[ "$(gh run view "$run" -R "$repo" --json headSha --jq .headSha)" = "$commit" ] || { echo 'CI 运行的不是本次提交' >&2; exit 1; }
gh run watch "$run" -R "$repo" --exit-status --interval 15 > /dev/null || { echo "CI 没有通过，没有推送主线：$url" >&2; exit 1; }
[ "$(gh run view "$run" -R "$repo" --json conclusion --jq .conclusion)" = success ] || { echo "CI 没有通过，没有推送主线：$url" >&2; exit 1; }

# 测试期间主线被推进时，必须重新整合并测试。
git fetch -q origin
[ "$(git rev-parse origin/main)" = "$base" ] || { echo '测试期间远端主线已变化，请先整合并重新发版' >&2; exit 1; }
if git rev-parse -q --verify "refs/tags/$tag" > /dev/null; then
    [ "$(git rev-parse "$tag^{commit}")" = "$commit" ] || { echo "本地标签 $tag 指向其他提交" >&2; exit 1; }
else
    git tag -a "$tag" -m "$title"
fi
# 原子推送，避免主线成功、标签失败。
git push --atomic origin HEAD:main "refs/tags/$tag"
echo "已推送主线和 ${tag}，等待发布工作流"
run=$(find_run release.yml "$tag" "$commit") || { echo "标签已推送，但没有等到发布工作流，请到 GitHub 查看" >&2; exit 1; }
gh run watch "$run" -R "$repo" --exit-status --interval 15 > /dev/null || { echo "发布工作流失败。标签已推送，修好后在 GitHub 上重新运行它：$run" >&2; exit 1; }
HB_RELEASE_REPO=$repo scripts/sign-release.sh "$tag" || { echo "草稿已建好但没有公开，解决后执行 scripts/sign-release.sh $tag" >&2; exit 1; }
[ "$(gh release view "$tag" -R "$repo" --json isDraft --jq .isDraft)" = false ] || { echo "没有找到已发布的 $tag" >&2; exit 1; }
git push -q origin --delete "$candidate" || echo "没有删掉分支 $candidate，可以手工删除" >&2
echo "已发布 $tag"
