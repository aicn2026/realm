#!/bin/bash
# realm 一键安装 / 更新
#   bash <(curl -Ls https://raw.githubusercontent.com/mouren1988/realm/sni-reload/deploy/install.sh) [版本号]

red='\033[0;31m'
green='\033[0;32m'
yellow='\033[0;33m'
plain='\033[0m'

REPO="mouren1988/realm"
BRANCH="sni-reload"
RAW="https://raw.githubusercontent.com/${REPO}/${BRANCH}/deploy"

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

download_bin() {
    local version="$1"
    if [[ -z "$version" ]]; then
        version=$(curl -Ls "https://api.github.com/repos/${REPO}/releases/latest" | grep '"tag_name":' | sed -E 's/.*"([^"]+)".*/\1/')
        [[ -z "$version" ]] && echo -e "${red}检测 realm 版本失败, 可能是超出 Github API 限制, 请稍后再试或手动指定版本${plain}" && exit 1
        echo -e "${green}检测到最新版本: ${version}, 开始安装...${plain}"
    else
        version="v${version#v}"
        echo -e "${green}开始安装 ${version} ...${plain}"
    fi

    mkdir -p "$BIN_DIR"
    local url="https://github.com/${REPO}/releases/download/${version}/realm-linux-${arch}"
    if ! curl -fL --progress-bar -o "${BIN}.new" "$url"; then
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
    if ! curl -fsL -o "$CONF" "${RAW}/config.toml"; then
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
    curl -fsL -o /usr/bin/realm.new "${RAW}/realm.sh" && mv -f /usr/bin/realm.new /usr/bin/realm && chmod +x /usr/bin/realm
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
