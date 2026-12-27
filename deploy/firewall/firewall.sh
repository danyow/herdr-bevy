# 防火墙扩展点，供各部署脚本用 . 引入（POSIX sh，兼容 set -eu）。
#
# 开关端口由声明了设备端命令 firewall 的扩展执行，核心不实现。先在改动任何东西之前调用 hf_firewall_probe，
# 需要开关端口时再调用 hf_firewall。控制端按自己的扩展登记传入下列变量，手工部署时可以不设：
# - HF_FIREWALL_NAMES：依次尝试的命令名。第一个是 firewall，其余是扩展清单里的旧名字，供尚未升级的设备使用。
# - HF_FIREWALL_EXT：提供它的扩展，只用于报错。
# - HF_FIREWALL_REQUIRED=1：按登记这台设备应当安装该扩展，找不到时不部署。
hf_firewall_bin=
hf_firewall_name=

# 本机有没有 hb 受管的防火墙文件。
hf_firewall_managed() {
    for hf_firewall_file in /opt/hf-*/firewall.nft; do
        if [ -f "$hf_firewall_file" ]; then return 0; fi
    done
    return 1
}

hf_firewall_stop() {
    echo "$1；没有做任何改动" >&2
    echo "hf-ext-unavailable ${HF_FIREWALL_EXT:-（提供 firewall 的扩展）}" >&2
    exit 96
}

# hf_firewall_probe <hb 的绝对路径，可为空>：确定由谁开关端口。扩展不可用时直接退出，不继续部署。
hf_firewall_probe() {
    hf_firewall_bin=$1
    hf_firewall_name=
    if [ -n "$hf_firewall_bin" ]; then
        for hf_firewall_try in ${HF_FIREWALL_NAMES:-firewall}; do
            hf_firewall_code=0
            "$hf_firewall_bin" internal --has "$hf_firewall_try" || hf_firewall_code=$?
            case $hf_firewall_code in
                0) hf_firewall_name=$hf_firewall_try; return 0 ;;
                1) ;;
                *) hf_firewall_stop "维护防火墙的扩展在本机不可用（$hf_firewall_try 探测返回 ${hf_firewall_code}）" ;;
            esac
        done
    fi
    if [ "${HF_FIREWALL_REQUIRED:-}" = 1 ]; then
        hf_firewall_stop "这台设备应当安装维护防火墙的扩展，但没有找到"
    fi
    # 受管防火墙默认丢弃未放行的连接，没有扩展就无法放行，不能当作由人工维护。
    if hf_firewall_managed; then
        hf_firewall_stop "本机有 hb 受管防火墙，但没有能维护它的扩展"
    fi
}

# hf_firewall_manual <端口说明> on|off
hf_firewall_manual() {
    if [ "$2" = on ]; then
        echo "防火墙由人工维护，请确认已放行 $1"
    else
        echo "防火墙由人工维护，可以收回 $1 的放行"
    fi
}

# hf_firewall <端口说明> <组件> on|off <参数…>
hf_firewall() {
    hf_firewall_ports=$1
    shift
    hf_firewall_action=$2
    if [ "$hf_firewall_name" = firewall ]; then
        hf_firewall_code=0
        "$hf_firewall_bin" internal firewall "$@" || hf_firewall_code=$?
        # 3 表示扩展可用，但这台设备的防火墙不归它管。
        if [ "$hf_firewall_code" != 3 ]; then return "$hf_firewall_code"; fi
    elif [ -n "$hf_firewall_name" ] && hf_firewall_managed; then
        "$hf_firewall_bin" internal "$hf_firewall_name" "$@"
        return
    fi
    hf_firewall_manual "$hf_firewall_ports" "$hf_firewall_action"
}
