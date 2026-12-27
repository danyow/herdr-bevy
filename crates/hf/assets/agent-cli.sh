# agent CLI 的状态判定与安装（依赖调用方脚本里先定义好的 hf_find）。
# 状态：yes 已装且能自更新；stale 已装但所在目录当前用户不能写（例如只读镜像里的固定版本）；no 未安装。
# 非交互 shell 不加载 nvm，再到 nvm 各版本的 bin 目录里找一次，避免把 nvm 装的 CLI 当成没装而重复安装。
hf_cli_path() {
  p=$(hf_find "$1") && [ -n "$p" ] && { echo "$p"; return 0; }
  for p in "${NVM_DIR:-$HOME/.nvm}"/versions/node/*/bin/"$1"; do
    [ -x "$p" ] && { echo "$p"; return 0; }
  done
  return 1
}

hf_cli_state() {
  p=$(hf_cli_path "$1") || { echo no; return; }
  r=$(readlink -f "$p" 2>/dev/null) && [ -n "$r" ] || r=$p
  if [ -w "$(dirname "$r")" ]; then echo yes; else echo stale; fi
}

# 把 $1 指定的 CLI 装到 $HOME/.local，之后由 CLI 自己更新；已能自更新时跳过。
# claude、codex、agy 用各自官方的原生安装器；dsh 只有 npm 包（Node 程序），装到 ~/.local 前缀。
hf_cli_install() {
  name=$1
  state=$(hf_cli_state "$name")
  [ "$state" = yes ] && { echo "$name 已安装：$(hf_cli_path "$name")"; return 0; }
  [ "$state" = stale ] && echo "$name 装在不能写的位置（$(hf_cli_path "$name")），无法自动更新，改装到 ~/.local"
  free=$(df -Pk "$HOME" 2>/dev/null | awk 'NR==2 { print $4 }')
  if [ -n "$free" ] && [ "$free" -lt 1048576 ]; then
    echo "家目录所在磁盘剩余不足 1G（$((free / 1024))M），先清理再安装 $name"; return 1
  fi
  mkdir -p "$HOME/.local/bin" || return 1
  url=; pkg=
  case $name in
    claude) url=https://claude.ai/install.sh ;;
    agy) url=https://antigravity.google/cli/install.sh ;;
    codex) url=https://chatgpt.com/codex/install.sh ;;
    # dsh 只发布预发布版本，npm 默认的 * 范围匹配不到，显式取 latest 标签。
    dsh) pkg=@deepseek-ai/dsh@latest ;;
    *) echo "不认识的 agent CLI：$name"; return 3 ;;
  esac
  if [ -n "$url" ]; then
    t=$(mktemp) || return 1
    curl -fsSL "$url" >"$t" || { rm -f "$t"; echo "下载 $url 失败"; return 1; }
    CODEX_NON_INTERACTIVE=true bash "$t" </dev/null; rc=$?; rm -f "$t"
    [ "$rc" = 0 ] || return "$rc"
  else
    command -v npm >/dev/null || { echo "安装 $name 需要 npm"; return 3; }
    npm install -g --prefix "$HOME/.local" "$pkg" || return 1
  fi
  state=$(hf_cli_state "$name")
  [ "$state" = yes ] || { echo "$name 安装后仍不能自动更新（$(hf_cli_path "$name") 状态 ${state}）"; return 1; }
  echo "$name 已装到 $(hf_cli_path "$name")"
}
