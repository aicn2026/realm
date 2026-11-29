#!/bin/bash
# realm 一键安装 / 更新
# 国内机器建议:
#   bash <(curl -Ls https://gh-proxy.org/https://raw.githubusercontent.com/aicn2026/realm/sni-reload/deploy/install.sh) [版本号]
# 国外机器:
#   bash <(curl -Ls https://raw.githubusercontent.com/aicn2026/realm/sni-reload/deploy/install.sh) [版本号]

red='\033[0;31m'
green='\033[0;32m'
yellow='\033[0;33m'
plain='\033[0m'

REPO="aicn2026/realm"
BRANCH="sni-reload"
RAW=""
RELEASE_BASE=""
API_URL=""

BIN_DIR="/usr/local/realm"
BIN="${BIN_DIR}/realm"
CONF="/etc/realm/config.toml"
SERVICE="/etc/systemd/system/realm.service"

[[ $EUID -ne 0 ]] && echo -e "${red}错误: 必须使用 root 用户运行此脚本${plain}" && exit 1
command -v systemctl >/dev/null 2>&1 || { echo -e "${red}错误: 只支持使用 systemd 的系统${plain}"; exit 1; }

case "$(uname -m)" in
    x86_64 | x64 | amd64) arch="amd64" ;;
    aarch64 | arm64) arch="arm64" ;;
    *) echo -e "${red}不支持的架构: $(uname -m)${plain}"; exit 1 ;;
esac

install_base() {
    command -v curl >/dev/null 2>&1 && return
    echo "安装 curl ..."
    if command -v apt-get >/dev/null 2>&1; then
        apt-get update -y >/dev/null 2>&1
        DEBIAN_FRONTEND=noninteractive apt-get install -y curl ca-certificates >/dev/null 2>&1
    elif command -v yum >/dev/null 2>&1; then
        yum install -y curl ca-certificates >/dev/null 2>&1
    fi
    command -v curl >/dev/null 2>&1 || { echo -e "${red}安装 curl 失败${plain}"; exit 1; }
}

detect_cn_network() {
    local c
    for u in \
        "https://ipinfo.io/country" \
        "https://myip.ipip.net" \
        "https://ifconfig.co/country-iso"
    do
        c=$(curl -fsL --connect-timeout 3 --max-time 6 "$u" 2>/dev/null | tr -d '\r' | tr '[:lower:]' '[:upper:]')
        [[ "$c" == "CN" || "$c" == *"中国"* ]] && return 0
    done
    return 1
}

first_ok() {
    # usage: first_ok PATH URL1 URL2 ...
    local path="$1"
    shift
    local u
    for u in "$@"; do
        if curl -fsI --connect-timeout 4 --max-time 8 "${u}${path}" >/dev/null 2>&1; then
            echo "$u"
            return 0
        fi
    done
    return 1
}

fetch_to_file() {
    # usage: fetch_to_file OUT PATH URL1 URL2 ...
    local out="$1"
    local path="$2"
    shift 2
    local u
    for u in "$@"; do
        if curl -fsL --connect-timeout 6 --max-time 30 -o "$out" "${u}${path}"; then
            return 0
        fi
    done
    return 1
}

pick_sources() {
    local raw_github="https://raw.githubusercontent.com/${REPO}/${BRANCH}/deploy"
    local raw_ghproxy="https://gh-proxy.org/https://raw.githubusercontent.com/${REPO}/${BRANCH}/deploy"
    local raw_jsd="https://cdn.jsdmirror.com/gh/${REPO}@${BRANCH}/deploy"

    local release_github="https://github.com/${REPO}/releases/download"
    local release_ghproxy="https://gh-proxy.org/https://github.com/${REPO}/releases/download"

    local api_github="https://api.github.com/repos/${REPO}/releases/latest"
    local api_ghproxy="https://gh-proxy.org/https://api.github.com/repos/${REPO}/releases/latest"

    local preferred_raw preferred_release preferred_api
    if detect_cn_network; then
        preferred_raw=("$raw_ghproxy" "$raw_jsd" "$raw_github")
        preferred_release=("$release_ghproxy" "$release_github")
        preferred_api=("$api_ghproxy" "$api_github")
        echo -e "${yellow}检测到中国网络, 优先使用加速源下载${plain}"
    else
        preferred_raw=("$raw_github" "$raw_ghproxy" "$raw_jsd")
        preferred_release=("$release_github" "$release_ghproxy")
        preferred_api=("$api_github" "$api_ghproxy")
        echo -e "${green}检测到非中国网络, 优先直连 GitHub${plain}"
    fi

    RAW=$(first_ok "/config.toml" "${preferred_raw[@]}") || RAW="$raw_github"
    RELEASE_BASE=$(first_ok "/v2.9.6-sni.1/realm-linux-amd64" "${preferred_release[@]}") || RELEASE_BASE="$release_github"
    API_URL=""
    local x
    for x in "${preferred_api[@]}"; do
        if curl -fsL --connect-timeout 5 --max-time 10 "$x" | grep -q '"tag_name"'; then
            API_URL="$x"
            break
        fi
    done
    [[ -z "$API_URL" ]] && API_URL="$api_github"

    echo "配置源: ${RAW}"
    echo "发布源: ${RELEASE_BASE}"
}

latest_version() {
    local x
    x=$(curl -fsL --connect-timeout 6 --max-time 15 "$API_URL" | grep '"tag_name":' | sed -E 's/.*"([^"]+)".*/\1/')
    [[ -n "$x" ]] && { echo "$x"; return 0; }
    return 1
}

download_bin() {
    local version="$1"
    if [[ -z "$version" ]]; then
        version=$(latest_version)
        [[ -z "$version" ]] && echo -e "${red}检测 realm 版本失败, 可能是超出 Github API 限制, 请稍后再试或手动指定版本${plain}" && exit 1
        echo -e "${green}检测到最新版本: ${version}, 开始安装...${plain}"
    else
        version="v${version#v}"
        echo -e "${green}开始安装 ${version} ...${plain}"
    fi

    mkdir -p "$BIN_DIR"
    local url="${RELEASE_BASE}/${version}/realm-linux-${arch}"
    if ! curl -fL --progress-bar -o "${BIN}.new" "$url"; then
        if [[ "$RELEASE_BASE" != "https://github.com/${REPO}/releases/download" ]]; then
            url="https://github.com/${REPO}/releases/download/${version}/realm-linux-${arch}"
            curl -fL --progress-bar -o "${BIN}.new" "$url" || true
        fi
    fi
    if [[ ! -s "${BIN}.new" ]]; then
        rm -f "${BIN}.new"
        echo -e "${red}下载 realm ${version} 失败, 请确认版本存在且服务器能访问 Github${plain}"
        exit 1
    fi
    chmod +x "${BIN}.new"
    if ! "${BIN}.new" --version >/dev/null 2>&1; then
        rm -f "${BIN}.new"
        echo -e "${red}下载的文件无法运行, 请重试${plain}"
        exit 1
    fi
    mv -f "${BIN}.new" "$BIN"
    installed_version="$version"
}

install_conf() {
    if [[ -f "$CONF" ]]; then
        echo -e "${green}保留现有配置 ${CONF}${plain}"
        return
    fi
    mkdir -p /etc/realm
    if ! fetch_to_file "$CONF" "/config.toml" "$RAW" "https://raw.githubusercontent.com/${REPO}/${BRANCH}/deploy" "https://gh-proxy.org/https://raw.githubusercontent.com/${REPO}/${BRANCH}/deploy" "https://cdn.jsdmirror.com/gh/${REPO}@${BRANCH}/deploy"; then
        rm -f "$CONF"
        echo -e "${red}下载配置模板失败${plain}"
        exit 1
    fi
    # 换成本机的出网网卡
    local dev
    dev=$(ip route get 1.1.1.1 2>/dev/null | grep -oP 'dev \K\S+')
    if [[ -n "$dev" ]]; then
        sed -i "s/^listen_interface = \"eth0\"/listen_interface = \"${dev}\"/" "$CONF"
    else
        sed -i '/^listen_interface = /d' "$CONF"
    fi
    echo -e "${green}已生成配置 ${CONF}${plain}"
    echo -e "${yellow}默认配置里转发规则是注释占位, 请先编辑 ${CONF} 填入规则, 再执行: realm reload${plain}"
}

install_service() {
    cat > "$SERVICE" << EOF
[Unit]
Description=realm relay
After=network-online.target
Wants=network-online.target

[Service]
Type=simple
ExecStart=${BIN} -c ${CONF}
ExecReload=/bin/kill -HUP \$MAINPID
Restart=always
RestartSec=2
LimitNOFILE=1048576

[Install]
WantedBy=multi-user.target
EOF
    systemctl daemon-reload
    systemctl enable realm >/dev/null 2>&1
}

check_port() {
    # 443 被其它程序占用时 realm 会启动失败
    command -v ss >/dev/null 2>&1 || return
    local used
    used=$(ss -lntupH 'sport = :443' 2>/dev/null | grep -v '"realm"')
    if [[ -n "$used" ]]; then
        echo -e "${yellow}注意: 443 端口已被其它程序占用, 请先停掉它:${plain}"
        echo "$used"
    fi
}

install_shell() {
    if [[ -f /usr/bin/realm ]] && ! head -c 2 /usr/bin/realm | grep -q '#!'; then
        echo -e "${yellow}发现旧的 /usr/bin/realm 程序, 已改名为 /usr/bin/realm.old${plain}"
        mv -f /usr/bin/realm /usr/bin/realm.old
    fi
    if fetch_to_file /usr/bin/realm.new "/realm.sh" "$RAW" "https://raw.githubusercontent.com/${REPO}/${BRANCH}/deploy" "https://gh-proxy.org/https://raw.githubusercontent.com/${REPO}/${BRANCH}/deploy" "https://cdn.jsdmirror.com/gh/${REPO}@${BRANCH}/deploy"; then
        mv -f /usr/bin/realm.new /usr/bin/realm
        chmod +x /usr/bin/realm
    else
        rm -f /usr/bin/realm.new
        echo -e "${red}下载管理脚本失败${plain}"
        exit 1
    fi
}

show_usage() {
    echo "------------------------------------------"
    echo "管理脚本使用方法: "
    echo "------------------------------------------"
    echo "realm              - 显示管理菜单 (功能更多)"
    echo "realm start        - 启动 realm"
    echo "realm stop         - 停止 realm"
    echo "realm restart      - 重启 realm (所有连接会断开一次)"
    echo "realm reload       - 热重载配置 (没改动的规则不断线)"
    echo "realm status       - 查看 realm 状态"
    echo "realm enable       - 设置 realm 开机自启"
    echo "realm disable      - 取消 realm 开机自启"
    echo "realm config       - 修改配置文件"
    echo "realm log          - 查看 realm 运行日志"
    echo "realm changelog    - 查看规则修改日志"
    echo "realm ddnslog      - 查看 DDNS 日志"
    echo "realm update       - 更新 realm"
    echo "realm update x.x.x - 更新 realm 指定版本"
    echo "realm install      - 安装 realm"
    echo "realm uninstall    - 卸载 realm"
    echo "realm version      - 查看 realm 版本"
    echo "------------------------------------------"
}

install_base
pick_sources
download_bin "$1"
install_conf
install_service
install_shell
check_port

systemctl restart realm
sleep 2
if systemctl is-active --quiet realm; then
    echo -e "${green}realm ${installed_version} 安装完成并已启动, 已设置开机自启${plain}"
    [[ -f /etc/realm/rule_change.log ]] && tail -n 5 /etc/realm/rule_change.log
else
    echo -e "${red}realm 启动失败, 查看原因: journalctl -u realm -n 30 --no-pager${plain}"
fi
show_usage
