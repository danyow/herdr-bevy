#!/usr/bin/env bash
# 用临时仓库和假的 gh 验证 scripts/release.sh 与 sign-release.sh：版本号、失败重试、主线并发、草稿签名后才公开。不联网。
set -euo pipefail
script=$(cd "$(dirname "$0")/.." && pwd)/release.sh
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
export GIT_CONFIG_GLOBAL="$tmp/gitconfig" GIT_CONFIG_SYSTEM=/dev/null HB_RELEASE_REPO=alice/demo HB_TEST_ROOT="$tmp"
git config --global user.name 测试
git config --global user.email test@example.com
git config --global init.defaultBranch main
fail() { echo "失败：$*" >&2; exit 1; }
refuse() { # <期望出现的文字> <命令…>
    local want=$1; shift
    if "$@" > "$tmp/out" 2>&1; then cat "$tmp/out"; fail "本应拒绝：$*"; fi
    grep -qF -- "$want" "$tmp/out" || { cat "$tmp/out"; fail "没有说明“${want}”"; }
}
sign=$(dirname "$script")/sign-release.sh
export HB_RELEASE_SIGNING_KEY="$tmp/key"
ssh-keygen -q -t ed25519 -N '' -C 测试 -f "$tmp/key"
ssh-keygen -q -t ed25519 -N '' -C 别人 -f "$tmp/other-key"
public=$(cut -d' ' -f1,2 "$tmp/key.pub")
draft() { # 发布工作流建好的草稿：<版本>
    rm -rf "$tmp/draft" "$tmp/published"
    mkdir "$tmp/draft"
    (
        cd "$tmp/draft"
        for t in x86_64-unknown-linux-musl aarch64-unknown-linux-musl aarch64-apple-darwin x86_64-apple-darwin; do echo "$t" > "hf-$t"; done
        echo "$1" > VERSION
        echo 许可证 > THIRD-PARTY-LICENSES.txt
        if command -v sha256sum > /dev/null; then sha256sum -- *; else shasum -a 256 -- *; fi > "$tmp/sums"
        mv "$tmp/sums" SHA256SUMS
    )
}
signed() { # 草稿已公开，而且签名能用公钥核对
    [ -f "$tmp/published" ] || return 1
    printf 'herdr-bevy namespaces="herdr-bevy-release" %s\n' "$public" > "$tmp/signers"
    ssh-keygen -Y verify -f "$tmp/signers" -I herdr-bevy -n herdr-bevy-release -s "$tmp/draft/SHA256SUMS.sig" < "$tmp/draft/SHA256SUMS" > /dev/null
}
mkdir "$tmp/bin"
cat > "$tmp/bin/gh" <<'SH'
#!/usr/bin/env bash
set -euo pipefail
echo "$*" >> "$HB_TEST_ROOT/gh.log"
case "$1 $2" in
    'run view') case "$*" in *headSha*) git rev-parse HEAD ;; *) echo success ;; esac ;;
    'run watch')
        [ "$3" != 123 ] || [ -z "${HB_TEST_CI_FAILS:-}" ] || exit 1
        if [ "$3" = 123 ] && [ -n "${HB_TEST_ADVANCE:-}" ]; then
            # 模拟测试期间别人推进了主线。
            git clone -q "$HB_TEST_ADVANCE" "$HB_TEST_ROOT/other"
            git -C "$HB_TEST_ROOT/other" commit -q --allow-empty -m 并发提交
            git -C "$HB_TEST_ROOT/other" push -q origin HEAD:main
        fi ;;
    'run list') case "$*" in *'ci.yml --event push --branch release/v'*) echo 123 ;; *'release.yml --event push --branch v'*) echo 456 ;; *) exit 2 ;; esac ;;
    'release view') if [ -f "$HB_TEST_ROOT/published" ]; then echo false; else echo true; fi ;;
    'release download') mkdir -p "$7"; cp "$HB_TEST_ROOT"/draft/* "$7" ;;
    'release upload') cp "$7" "$HB_TEST_ROOT/draft/" ;;
    'release edit') case "$*" in *--draft=false*) touch "$HB_TEST_ROOT/published" ;; esac ;;
    'repo view') [ -z "${HB_TEST_OFFLINE:-}" ] || exit 1; echo "${HB_TEST_VISIBILITY:-PRIVATE}" ;;
    'attestation verify') [[ "$*" == *"--source-digest $(git rev-parse HEAD)"* ]]; [ -z "${HB_TEST_FORGED:-}" ] ;;
    *) exit 2 ;;
esac
SH
chmod +x "$tmp/bin/gh"
export PATH="$tmp/bin:$PATH"
make_repo() { # <名字>：远端是本机的空仓库，地址用 insteadOf 换成 GitHub 的写法
    git init -q --bare "$tmp/$1.git"
    git init -q "$tmp/$1"
    cd "$tmp/$1"
    git config "url.$tmp/$1.git.insteadOf" https://github.com/alice/demo.git
    git remote add origin https://github.com/alice/demo.git
    printf '[workspace.package]\nversion = "0.3.9"\n' > Cargo.toml
    printf 'id = "demo"\nversion = "0.3.9"\n' > herdr-plugin.toml
    printf '[[package]]\nname = "dep"\nversion = "0.3.9"\nsource = "registry"\n\n[[package]]\nname = "hf"\nversion = "0.3.9"\n\n[[package]]\nname = "hf-tui"\nversion = "0.3.9"\n' > Cargo.lock
    mkdir -p scripts crates/hf/src
    cp "$sign" scripts/
    echo "KEY='$public'" | tee install.sh > crates/hf/src/upgrade.rs
    git add . && git commit -qm 初始提交 && git push -q -u origin main
    git switch -qc feature
    git commit -q --allow-empty -m 需求提交
}
remote() { git --git-dir="$tmp/$1.git" "${@:2}"; }

make_repo retry
refuse 用法 "$script"
refuse 用法 "$script" --major 测试
refuse '不是 bob/demo' env HB_RELEASE_REPO=bob/demo "$script" 测试
before=$(remote retry rev-parse main)
refuse 没有签名私钥 env HB_RELEASE_SIGNING_KEY="$tmp/none" "$script" 测试
refuse 与代码里的公钥不一致 env HB_RELEASE_SIGNING_KEY="$tmp/other-key" "$script" 测试
[ "$(git log -1 --format=%s)" = 需求提交 ] || fail '没有私钥却改了版本号'
refuse 'CI 没有通过' env HB_TEST_CI_FAILS=1 "$script" 测试
[ "$(remote retry rev-parse main)" = "$before" ] || fail 'CI 没通过却推进了主线'
[ -z "$(remote retry tag -l)" ] || fail 'CI 没通过却推送了标签'
refuse 摘要不匹配 "$script" 别的摘要
git commit -q --allow-empty -m 修复
draft 0.3.10
"$script" 测试 > "$tmp/out" 2>&1 || { cat "$tmp/out"; fail 重试; }
[ "$(remote retry rev-parse main)" = "$(git rev-parse HEAD)" ] || fail '主线不是发布的提交'
[ "$(remote retry cat-file -t v0.3.10)" = tag ] || fail '标签不是附注标签'
[ "$(git log --format=%s | grep -c '^发布 0.3.10：测试$')" = 1 ] || fail '重试时重复创建了发布提交'
[ "$(grep -c 0.3.10 Cargo.lock) $(grep -c 0.3.9 Cargo.lock)" = '2 1' ] || fail '锁文件的版本号不对'

signed || fail '没有签名并公开'
[ -z "$(remote retry branch --list 'release/*')" ] || fail '发布后没有删掉 release/ 分支'
refuse 不是草稿 "$sign" v0.3.10

# 单独重跑签名：草稿有问题时都不公开。
draft 0.3.10
echo 换掉的程序 > "$tmp/draft/hf-aarch64-apple-darwin"
refuse '与 SHA256SUMS 不符' "$sign" v0.3.10
draft 0.3.11
refuse 'VERSION 与标签不一致' "$sign" v0.3.10
draft 0.3.10
grep -v aarch64-apple "$tmp/draft/SHA256SUMS" > "$tmp/sums" && cp "$tmp/sums" "$tmp/draft/SHA256SUMS"
refuse 'SHA256SUMS 列出的文件不对' "$sign" v0.3.10
draft 0.3.10
echo 多出来的 > "$tmp/draft/extra"
refuse '草稿里的附件不对' "$sign" v0.3.10
draft 0.3.10
refuse 查不到 env HB_TEST_OFFLINE=1 "$sign" v0.3.10
refuse 查不到 env HB_TEST_VISIBILITY=null "$sign" v0.3.10
refuse 本机没有标签 "$sign" v0.3.99
draft 0.3.10
refuse 构建来源证明核对不通过 env HB_TEST_VISIBILITY=PUBLIC HB_TEST_FORGED=1 "$sign" v0.3.10
[ ! -f "$tmp/published" ] && [ ! -f "$tmp/draft/SHA256SUMS.sig" ] || fail '有问题的草稿被签名或公开'
HB_TEST_VISIBILITY=PUBLIC "$sign" v0.3.10 > "$tmp/out" 2>&1 || { cat "$tmp/out"; fail 单独签名; }
signed || fail '单独签名后没有公开'

make_repo minor
draft 0.4.0
"$script" --minor 新功能 > "$tmp/out" 2>&1 || { cat "$tmp/out"; fail '--minor'; }
[ -n "$(remote minor tag -l v0.4.0)" ] || fail '--minor 的版本号不对'
git switch -q main
refuse 请在需求分支发版 "$script" 测试

make_repo concurrent
refuse 远端主线已变化 env HB_TEST_ADVANCE="$tmp/concurrent.git" "$script" 并发
[ -z "$(remote concurrent tag -l)" ] || fail '主线变化后仍推送了标签'
[ "$(remote concurrent log -1 --format=%s main)" = 并发提交 ] || fail '覆盖了别人的提交'
echo '发布脚本测试通过'
