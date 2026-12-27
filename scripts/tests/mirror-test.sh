#!/usr/bin/env bash
# 用独立的 HOME、HC 核心、X11 显示器和会话验证真实双端，永不操作用户的终端。
set -euo pipefail
for tool in herdr herdr-app hc jq socat xvfb-run; do command -v "$tool" >/dev/null; done
hf=$(realpath "${1:-target/release/hb}")
test -x "$hf"
root=$(mktemp -d /tmp/hf-mirror.XXXXXX)
export HOME=$root/home XDG_RUNTIME_DIR=$root/run XDG_CONFIG_HOME=$root/home/.config XDG_STATE_HOME=$root/state
export HERDR_APP_HOME=$root/app HB_NODE=test SHELL=/bin/bash PATH="$(dirname "$hf"):$PATH"
for key in ${!HC_@} ${!HERDR_@} ${!HB_@}; do
    case "$key" in HB_NODE|HERDR_APP_HOME) ;; *) unset "$key";; esac
done
unset DISPLAY WAYLAND_DISPLAY DBUS_SESSION_BUS_ADDRESS
export HERDR_APP_NO_UPDATE=1
mkdir -p "$XDG_CONFIG_HOME/herdr" "$XDG_RUNTIME_DIR"
chmod 700 "$XDG_RUNTIME_DIR"
cd "$root"
printf '#!/bin/bash\nexec %q pane-shell\n' "$hf" >hf-pane-shell
chmod +x hf-pane-shell
printf '[terminal]\ndefault_shell = "%s/hf-pane-shell"\n' "$root" >"$XDG_CONFIG_HOME/herdr/config.toml"
peer() (
    export HOME=$root/peer/home XDG_CONFIG_HOME=$root/peer/home/.config XDG_RUNTIME_DIR=$root/peer/run
    export XDG_STATE_HOME=$root/peer/state HERDR_APP_HOME=$root/peer/app
    "$@"
)
cleanup() {
    local rc=$?
    set +e
    if ((rc)); then
        tail -n 15 daemon.log app.log server.log
        cat "$XDG_STATE_HOME/hb/mirror.json"
        board
        herdr-app ls
    fi
    if [[ -n ${daemon:-} ]]; then kill "$daemon"; wait "$daemon"; fi
    if [[ -n ${peer_core:-} && $(peer hc server status | jq -r .core.id) == "$peer_core" ]]; then
        peer herdr-app do app.quit >/dev/null 2>&1
        if [[ -n ${peer_app:-} ]]; then wait "$peer_app"; fi
        peer hc machine rm lab >/dev/null 2>&1
        peer hc server stop >/dev/null
    fi
    herdr-app do app.quit >/dev/null 2>&1
    herdr --session mirror server stop >/dev/null 2>&1
    if [[ -n ${core:-} && $(hc server status | jq -r .core.id) == "$core" ]]; then
        for a in $(hc ls | jq -r '.terminals[].address'); do hc kill "$a" >/dev/null; done
        hc server stop >/dev/null
    fi
    if [[ -n ${app:-} ]]; then wait "$app"; fi
    cd /
    rm -rf "$root"
}
trap cleanup EXIT
core=$(hc server start | jq -er .core.id)
herdr --session mirror server >server.log 2>&1 &
xvfb-run -a herdr-app >app.log 2>&1 &
app=$!
"$hf" daemon >daemon.log 2>&1 &
daemon=$!

eventually() {
    for _ in {1..65}; do
        if "$@" >/dev/null 2>&1; then return; fi
        sleep .1
    done
    echo "等待失败 $*" >&2
    return 1
}
rpc() {
    jq -nc --arg m "$1" --argjson p "$2" '{jsonrpc:"2.0",id:1,method:$m,params:$p}' | hc connect | jq -ec .result
}
tui() {
    jq -nc --arg m "$1" --argjson p "$2" '{id:"test",method:$m,params:$p}' |
        socat -t 1 - "UNIX-CONNECT:$XDG_CONFIG_HOME/herdr/sessions/mirror/herdr.sock" | jq -ec .result
}
board() { rpc doc.get '{"name":"hf-mirror"}'; }
status() { board | jq -e --arg s "$1" '.value.rows[0].status==$s'; }
count() { hc ls | jq -e --argjson n "$1" '.terminals|length==$n'; }
eventually herdr-app ls
eventually tui session.snapshot '{}'
herdr-app do space.new --name test --tab alpha >/dev/null
for dir in right down right; do herdr-app do pane.split --direction "$dir" >/dev/null; done
eventually status 待关联
count 4
tui session.snapshot '{}' | jq -e '.snapshot.panes==[]'
before=$(rpc terminal.list '{}' | jq -c '[.terminals[]|[.address,.pid]]|sort')
req=$(board | jq -c '.name="hf-mirror"|.value.request={id:.value.rows[0].id,session:"mirror"}')
rpc doc.set "$req"
if rpc doc.set "$req" >/dev/null; then echo '旧版本未被拒绝'; exit 1; fi
eventually status 已同步
test "$before" = "$(rpc terminal.list '{}' | jq -c '[.terminals[]|[.address,.pid]]|sort')"
tid=$(tui session.snapshot '{}'|jq -er '.snapshot.tabs[0].tab_id')
if [[ ${2:-} == --peer ]]; then
    mkdir -p "$root/peer/home" "$root/peer/run"
    chmod 700 "$root/peer/run"
    {
        echo '#!/bin/bash'
        printf 'export HOME=%q XDG_CONFIG_HOME=%q XDG_RUNTIME_DIR=%q XDG_STATE_HOME=%q HERDR_APP_HOME=%q\n' \
            "$HOME" "$XDG_CONFIG_HOME" "$XDG_RUNTIME_DIR" "$XDG_STATE_HOME" "$HERDR_APP_HOME"
        echo 'exec /bin/bash -c "$1"'
    } >via
    chmod +x via
    peer_core=$(peer hc server start | jq -er .core.id)
    test "$core" != "$peer_core"
    peer hc machine add --name lab --via "$root/via" >/dev/null
    peer xvfb-run -a -s '-screen 0 1024x720x24' herdr-app >peer.log 2>&1 &
    peer_app=$!
    remote_ready() { peer herdr-app ls | jq -e 'any(.spaces[];.machine=="lab" and (.tabs[0].terminals|length)==4)'; }
    eventually remote_ready
    remote_tab=$(peer herdr-app ls | jq -er '.spaces[]|select(.machine=="lab")|.tabs[0].id')
fi
layout() { tui layout.export "$(jq -nc --arg t "$tid" '{tab_id:$t}')" | jq -c .layout.root; }
layout | jq -e '.direction=="right" and .second.direction=="down" and .second.second.direction=="right"'
initial=$(rpc doc.get '{"name":"herdr-app"}'|jq -c '.value.spaces[0].tabs[0].root')
for n in 0.43 0.62 0.34; do
    tui layout.set_split_ratio "$(jq -nc --arg t "$tid" --argjson n "$n" '{tab_id:$t,path:[true],ratio:$n}')" >/dev/null
done
ratio() { rpc doc.get '{"name":"herdr-app"}'|jq -e '(.value.spaces[0].tabs[0].root.children[1].children[0].size.weight * 100|round)==34'; }
if [[ ${2:-} == --stock ]]; then
    pending() { board | jq -e '.value.layout.version!=null and .value.rows[0].status=="同步异常"'; }
    eventually pending
    test "$initial" = "$(rpc doc.get '{"name":"herdr-app"}'|jq -c '.value.spaces[0].tabs[0].root')"
    echo '原版 App 已保留布局并提示缺少扩展'
    exit 0
fi
eventually ratio
# 回读版本后马上在 App 修改另一字段，覆盖曾丢失编辑的冲突窗口。
if [[ -n ${peer_app:-} ]]; then
    peer herdr-app do tab.rename --id "$remote_tab" --name changed
else
    herdr-app do tab.rename --name changed
fi
renamed() {
    tui session.snapshot '{}'|jq -e '.snapshot.tabs[0].label=="changed"' &&
        herdr-app ls | jq -e '.spaces[0].tabs[0].name=="changed"' && ratio
}
eventually renamed
if [[ -n ${peer_app:-} ]]; then
    peer hc machine rm lab >/dev/null
    disconnected() { peer herdr-app ls | jq -e '.spaces==[]'; }
    eventually disconnected
    count 4
    peer hc machine add --name lab --via "$root/via" >/dev/null
    eventually remote_ready
    peer herdr-app do app.quit >/dev/null
    wait "$peer_app"
    peer_app=
fi
agent=$(herdr-app ls | jq -er '.spaces[0].tabs[0].terminals[0].terminal')
hc send "$agent" "printf '\\033]7501;state=working:app=mirror-test:progress=40\\007'; sleep 3; printf '\\033]7501;state=clear\\007'" >/dev/null
working() {
    herdr-app ls | jq -e '.spaces[0].tabs[0].terminals[0].status=="working"' &&
        tui session.snapshot '{}' | jq -e 'any(.snapshot.panes[];.agent_status=="working")'
}
eventually working
first=$(herdr-app ls | jq -er '.spaces[0].tabs[0].terminals[0].pane')
last=$(herdr-app ls | jq -er '.spaces[0].tabs[0].terminals[-1].pane')
original=$(layout | jq -er '.first.pane_id')
herdr-app do pane.swap --pane "$first" --target "$last" >/dev/null
swapped() { layout | jq -e --arg id "$original" '.second.second.second.pane_id==$id'; }
eventually swapped
eventually status 已同步
pane=$(layout|jq -er '.second.second.second.pane_id')
moved=$(tui pane.move "$(jq -nc --arg p "$pane" '{pane_id:$p,destination:{type:"new_workspace",label:"moved"}}')")
ws=$(jq -er .move_result.pane.workspace_id <<<"$moved")
split() { board | jq -e '(.value.rows|length)==2 and all(.value.rows[];.status=="已同步")'; }
eventually split
both() { herdr-app ls | jq -e '(.spaces|length)==2 and any(.spaces[];.name=="moved" and (.tabs[0].terminals|length)==1)'; }
eventually both
test "$before" = "$(rpc terminal.list '{}' | jq -c '[.terminals[]|[.address,.pid]]|sort')"
tab=$(tui tab.create "$(jq -nc --arg w "$ws" '{workspace_id:$w,label:"extra",focus:false}')")
extra=$(jq -er .root_pane.tab_id <<<"$tab")
pid=$(jq -er .root_pane.pane_id <<<"$tab")
tui pane.split "$(jq -nc --arg p "$pid" '{target_pane_id:$p,direction:"down",ratio:0.42,focus:false}')" >/dev/null
extra_ready() {
    herdr-app ls | jq -e 'any(.spaces[].tabs[];.name=="extra" and (.terminals|length)==2)' &&
        rpc doc.get '{"name":"herdr-app"}' | jq -e 'any(.value.spaces[].tabs[];.name=="extra" and .root.type=="column" and (.root.children[0].size.weight*100|round)==42)'
}
eventually extra_ready
eventually split
tui tab.close "$(jq -nc --arg t "$extra" '{tab_id:$t}')" >/dev/null
eventually count 4
eventually split
herdr-app do app.quit >/dev/null
wait "$app"
app=
hc server restart >/dev/null
kill "$daemon"; wait "$daemon" || true
"$hf" daemon >>daemon.log 2>&1 &
daemon=$!
xvfb-run -a herdr-app >>app.log 2>&1 &
app=$!
eventually herdr-app ls
eventually split
eventually both
count 4
test "$before" = "$(rpc terminal.list '{}' | jq -c '[.terminals[]|select(.state=="live")|[.address,.pid]]|sort')"
tui workspace.close "$(jq -nc --arg w "$ws" '{workspace_id:$w}')" >/dev/null
eventually count 3
herdr-app do space.close --id "$(board | jq -er '.value.rows[]|select(.name=="test")|.id')" --confirmed true >/dev/null
eventually count 0
empty() { tui session.snapshot '{}'|jq -e '.snapshot.panes==[]'; }
eventually empty
echo '双向镜像隔离验收通过'
