#!/usr/bin/env bash
# 给发布工作流建好的草稿签名，然后公开。scripts/release.sh 最后会调用它；中途失败时可以单独重跑。
# 用法：scripts/sign-release.sh v<版本>
#
# 私钥默认是 ~/.config/hb-release/signing-key，可用 HB_RELEASE_SIGNING_KEY 指定。不要放进本仓库，也不要设为 GitHub Actions 的机密。
# --check 只核对私钥存在且与代码里的公钥一致。
set -euo pipefail
repo=${HB_RELEASE_REPO:-danyow/herdr-bevy}
key=${HB_RELEASE_SIGNING_KEY:-$HOME/.config/hb-release/signing-key}
cd "$(git rev-parse --show-toplevel)"
[ $# = 1 ] || { echo '用法：scripts/sign-release.sh v<版本>' >&2; exit 2; }
[ -f "$key" ] && [ -f "$key.pub" ] || { echo "没有签名私钥：$key" >&2; exit 1; }
public=$(awk '{print $1" "$2}' "$key.pub")
grep -qF -- "$public" install.sh && grep -qF -- "$public" crates/hf/src/upgrade.rs || { echo "签名私钥与代码里的公钥不一致：$key" >&2; exit 1; }
[ "$1" != --check ] || exit 0
tag=$1
[[ $tag =~ ^v[0-9]+\.[0-9]+\.[0-9]+$ ]] || { echo "标签格式不对：$tag" >&2; exit 2; }

commit=$(git rev-parse -q --verify "refs/tags/$tag^{commit}") || { echo "本机没有标签 $tag，先执行 git fetch --tags" >&2; exit 1; }
# 查询失败或返回意外的值时停止，不能当作私有仓库跳过来源证明。
visibility=$(gh repo view "$repo" --json visibility --jq .visibility) || visibility=
case $visibility in PUBLIC | PRIVATE) ;; *) echo "查不到 $repo 是公开还是私有，没有签名" >&2; exit 1 ;; esac
[ "$(gh release view "$tag" -R "$repo" --json isDraft --jq .isDraft)" = true ] || { echo "$tag 不是草稿，不再签名" >&2; exit 1; }
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
gh release download "$tag" -R "$repo" -D "$work/dist"
[ "$(cat "$work/dist/VERSION")" = "${tag#v}" ] || { echo 'VERSION 与标签不一致' >&2; exit 1; }
rm -f "$work/dist/SHA256SUMS.sig"
# 清单和附件都只能是这几个文件，不多不少。
files=(THIRD-PARTY-LICENSES.txt VERSION hf-aarch64-apple-darwin hf-aarch64-unknown-linux-musl hf-x86_64-apple-darwin hf-x86_64-unknown-linux-musl)
want=$(printf '%s\n' "${files[@]}")
listed=$(sed -E 's/^[0-9a-f]{64} [ *]//' "$work/dist/SHA256SUMS" | LC_ALL=C sort)
[ "$listed" = "$want" ] || { echo 'SHA256SUMS 列出的文件不对' >&2; exit 1; }
present=$(cd "$work/dist" && find . -mindepth 1 ! -name SHA256SUMS | sed 's|^\./||' | LC_ALL=C sort)
[ "$present" = "$want" ] || { echo '草稿里的附件不对' >&2; exit 1; }
(cd "$work/dist" && if command -v sha256sum > /dev/null; then sha256sum -c SHA256SUMS; else shasum -a 256 -c SHA256SUMS; fi) > /dev/null || { echo '下载的文件与 SHA256SUMS 不符' >&2; exit 1; }
# 公开仓库的产物带构建来源证明：确认它们由本仓库的发布工作流从这个标签的提交构建，而不是后来被人换上去的。
if [ "$visibility" = PUBLIC ]; then
    for file in "$work"/dist/hf-*; do
        gh attestation verify "$file" -R "$repo" --signer-workflow "$repo/.github/workflows/release.yml" --source-ref "refs/tags/$tag" --source-digest "$commit" > /dev/null ||
            { echo "构建来源证明核对不通过：${file##*/}" >&2; exit 1; }
    done
fi
ssh-keygen -q -Y sign -f "$key" -n herdr-bevy-release "$work/dist/SHA256SUMS"
gh release upload "$tag" -R "$repo" --clobber "$work/dist/SHA256SUMS.sig"
gh release edit "$tag" -R "$repo" --draft=false --latest > /dev/null
echo "已签名并公开 $tag"
