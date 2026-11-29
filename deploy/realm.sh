#!/bin/bash
# realm 管理脚本

red='\033[0;31m'
green='\033[0;32m'
yellow='\033[0;33m'
plain='\033[0m'

REPO="aicn2026/realm"
BRANCH="sni-reload"
INSTALL_URLS=(
    "https://raw.githubusercontent.com/${REPO}/${BRANCH}/deploy/install.sh"
    "https://gh-proxy.org/https://raw.githubusercontent.com/${REPO}/${BRANCH}/deploy/install.sh"
    "https://cdn.jsdmirror.com/gh/${REPO}@${BRANCH}/deploy/install.sh"
)
SHELL_URLS=(
    "https://raw.githubusercontent.com/${REPO}/${BRANCH}/deploy/realm.sh"
    "https://gh-proxy.org/https://raw.githubusercontent.com/${REPO}/${BRANCH}/deploy/realm.sh"
    "https://cdn.jsdmirror.com/gh/${REPO}@${BRANCH}/deploy/realm.sh"
)

BIN="/usr/local/realm/realm"
CONF="/etc/realm/config.toml"
CHANGE_LOG="/etc/realm/rule_change.log"
DDNS_LOG="/etc/realm/ddns_change.log"

[[ $EUID -ne 0 ]] && echo -e "${red}错误: 必须使用 root 用户运行此脚本${plain}" && exit 1

confirm() {
    if [[ $# > 1 ]]; then
        echo && read -rp "$1 [默认$2]: " temp
        [[ -z "${temp}" ]] && temp=$2
    else
        read -rp "$1 [y/n]: " temp
    fi
    [[ "${temp}" == "y" || "${temp}" == "Y" ]]
}

before_show_menu() {
    echo && echo -n -e "${yellow}按回车返回主菜单: ${plain}" && read temp
    show_menu
}

# 0: 运行中, 1: 未运行, 2: 未安装
check_status() {
    [[ ! -f "$BIN" ]] && return 2
    systemctl is-active --quiet realm && return 0
    return 1
}

check_install() {
    check_status
    if [[ $? == 2 ]]; then
        echo -e "${red}请先安装 realm${plain}"
        [[ $# == 0 ]] && before_show_menu
        return 1
    fi
}

check_uninstall() {
    check_status
    if [[ $? != 2 ]]; then
        echo -e "${red}realm 已安装, 请不要重复安装${plain}"
        [[ $# == 0 ]] && before_show_menu
        return 1
    fi
}

log_size() { stat -c%s "$CHANGE_LOG" 2>/dev/null || echo 0; }

download_text() {
    # usage: download_text OUT URL1 URL2 ...
    local out="$1"
    shift
    local u
    for u in "$@"; do
        if curl -fsL --connect-timeout 6 --max-time 30 -o "$out" "$u"; then
            return 0
        fi
    done
    return 1
}

run_remote_install() {
    local tmp="/tmp/realm.install.$$"
    if download_text "$tmp" "${INSTALL_URLS[@]}"; then
        bash "$tmp" "$@"
        rm -f "$tmp"
        return 0
    fi
    rm -f "$tmp"
    echo -e "${red}下载安装脚本失败, 请检查网络 (已尝试 GitHub / gh-proxy / jsdmirror)${plain}"
    return 1
}

# 显示 $1 字节之后新增的修改日志
show_new_log() {
    local before=$1
    if [[ "$(log_size)" -gt "$before" ]]; then
        tail -c +$((before + 1)) "$CHANGE_LOG"
    else
        echo -e "${yellow}暂未看到生效记录, 稍后可执行 realm changelog 查看${plain}"
    fi
}

install() {
    run_remote_install
    [[ $# == 0 ]] && before_show_menu
}

update() {
    local version="$2"
    if [[ $# == 0 ]]; then
        echo && echo -n -e "输入指定版本(默认最新版): " && read version
    fi
    echo -e "${yellow}更新需要重启 realm, 所有连接会断开一次${plain}"
    run_remote_install "$version"
    [[ $# == 0 ]] && before_show_menu
}

config() {
    if [[ ! -f "$CONF" ]]; then
        echo -e "${red}配置文件不存在: ${CONF}${plain}"
        [[ $# == 0 ]] && before_show_menu
        return 1
    fi
    local before_hash after_hash before
    before_hash=$(sha256sum "$CONF" | awk '{print $1}')
    before=$(log_size)
    echo "提示: 保存后自动热重载, 没改动的规则不会断线"
    ${EDITOR:-vi} "$CONF"
    after_hash=$(sha256sum "$CONF" | awk '{print $1}')

    if [[ "$before_hash" == "$after_hash" ]]; then
        echo -e "${green}配置未修改${plain}"
    elif check_status; then
        sleep 4
        show_new_log "$before"
    else
        echo -e "${yellow}realm 未运行, 配置会在启动时生效${plain}"
    fi
    [[ $# == 0 ]] && before_show_menu
}

reload() {
    if ! check_status; then
        echo -e "${red}realm 未运行${plain}"
    else
        local before
        before=$(log_size)
        systemctl reload realm
        sleep 2
        show_new_log "$before"
    fi
    [[ $# == 0 ]] && before_show_menu
}

uninstall() {
    if ! confirm "确定要卸载 realm 吗? 配置和日志也会删除" "n"; then
        [[ $# == 0 ]] && show_menu
        return 0
    fi
    systemctl stop realm
    systemctl disable realm >/dev/null 2>&1
    rm -f /etc/systemd/system/realm.service
    systemctl daemon-reload
    systemctl reset-failed
    rm -rf /etc/realm /usr/local/realm
    echo ""
    echo -e "卸载成功, 如果你想删除此脚本, 则退出脚本后运行 ${green}rm /usr/bin/realm -f${plain} 进行删除"
    echo ""
    [[ $# == 0 ]] && before_show_menu
}

start() {
    check_status
    if [[ $? == 0 ]]; then
        echo -e "${green}realm 已运行, 无需再次启动, 如需重启请选择重启${plain}"
    else
        systemctl start realm
        sleep 2
        if check_status; then
            echo -e "${green}realm 启动成功, 请使用 realm log 查看运行日志${plain}"
        else
            echo -e "${red}realm 可能启动失败, 请使用 realm log 查看日志信息${plain}"
        fi
    fi
    [[ $# == 0 ]] && before_show_menu
}

stop() {
    systemctl stop realm
    sleep 2
    check_status
    if [[ $? == 1 ]]; then
        echo -e "${green}realm 停止成功${plain}"
    else
        echo -e "${red}realm 停止失败, 请稍后查看日志信息${plain}"
    fi
    [[ $# == 0 ]] && before_show_menu
}

restart() {
    systemctl restart realm
    sleep 2
    if check_status; then
        echo -e "${green}realm 重启成功, 请使用 realm log 查看运行日志${plain}"
    else
        echo -e "${red}realm 可能启动失败, 请使用 realm log 查看日志信息${plain}"
    fi
    [[ $# == 0 ]] && before_show_menu
}

confirm_restart() {
    if confirm "重启会让所有用户断线一次, 只改规则请用热重载. 确定重启吗?" "n"; then
        restart
    else
        show_menu
    fi
}

status() {
    systemctl status realm --no-pager -l
    [[ $# == 0 ]] && before_show_menu
}

enable() {
    if systemctl enable realm; then
        echo -e "${green}realm 设置开机自启成功${plain}"
    else
        echo -e "${red}realm 设置开机自启失败${plain}"
    fi
    [[ $# == 0 ]] && before_show_menu
}

disable() {
    if systemctl disable realm; then
        echo -e "${green}realm 取消开机自启成功${plain}"
    else
        echo -e "${red}realm 取消开机自启失败${plain}"
    fi
    [[ $# == 0 ]] && before_show_menu
}

show_log() {
    journalctl -u realm.service -e --no-pager -f
    [[ $# == 0 ]] && before_show_menu
}

show_changelog() {
    if [[ -f "$CHANGE_LOG" ]]; then
        tail -n 50 "$CHANGE_LOG"
    else
        echo "暂无规则修改日志"
    fi
    [[ $# == 0 ]] && before_show_menu
}

show_ddnslog() {
    if [[ -f "$DDNS_LOG" ]]; then
        tail -n 50 "$DDNS_LOG"
    else
        echo "暂无 DDNS 变动记录"
    fi
    [[ $# == 0 ]] && before_show_menu
}

show_version() {
    echo -n "realm 版本: "
    "$BIN" --version
    echo ""
    [[ $# == 0 ]] && before_show_menu
}

update_shell() {
    if download_text /usr/bin/realm.new "${SHELL_URLS[@]}"; then
        mv -f /usr/bin/realm.new /usr/bin/realm && chmod +x /usr/bin/realm
        echo -e "${green}升级脚本成功, 请重新运行脚本${plain}" && exit 0
    else
        rm -f /usr/bin/realm.new
        echo -e "${red}下载脚本失败, 请检查本机能否连接 Github${plain}"
        before_show_menu
    fi
}

show_status() {
    check_status
    case $? in
        0) echo -e "realm 状态: ${green}已运行${plain}" ;;
        1) echo -e "realm 状态: ${yellow}未运行${plain}" ;;
        2) echo -e "realm 状态: ${red}未安装${plain}"; return ;;
    esac
    if systemctl is-enabled --quiet realm; then
        echo -e "是否开机自启: ${green}是${plain}"
    else
        echo -e "是否开机自启: ${red}否${plain}"
    fi
}

show_usage() {
    echo "realm 管理脚本使用方法: "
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

show_menu() {
    echo -e "
  ${green}realm 转发管理脚本${plain}
--- https://github.com/${REPO} ---
  ${green}0.${plain} 修改配置 (保存后自动热重载)
————————————————
  ${green}1.${plain} 安装 realm
  ${green}2.${plain} 更新 realm
  ${green}3.${plain} 卸载 realm
————————————————
  ${green}4.${plain} 启动 realm
  ${green}5.${plain} 停止 realm
  ${green}6.${plain} 重启 realm
  ${green}7.${plain} 热重载配置
  ${green}8.${plain} 查看 realm 状态
————————————————
  ${green}9.${plain} 查看运行日志
  ${green}10.${plain} 查看规则修改日志
  ${green}11.${plain} 查看 DDNS 日志
————————————————
  ${green}12.${plain} 设置开机自启
  ${green}13.${plain} 取消开机自启
————————————————
  ${green}14.${plain} 查看 realm 版本
  ${green}15.${plain} 升级维护脚本
  ${green}16.${plain} 退出脚本
 "
    show_status
    echo && read -rp "请输入选择 [0-16]: " num

    case "${num}" in
        0) check_install && config ;;
        1) check_uninstall && install ;;
        2) check_install && update ;;
        3) check_install && uninstall ;;
        4) check_install && start ;;
        5) check_install && stop ;;
        6) check_install && confirm_restart ;;
        7) check_install && reload ;;
        8) check_install && status ;;
        9) check_install && show_log ;;
        10) show_changelog ;;
        11) show_ddnslog ;;
        12) check_install && enable ;;
        13) check_install && disable ;;
        14) check_install && show_version ;;
        15) update_shell ;;
        16) exit ;;
        *) echo -e "${red}请输入正确的数字 [0-16]${plain}" ;;
    esac
}

if [[ $# > 0 ]]; then
    case $1 in
        "start") check_install 0 && start 0 ;;
        "stop") check_install 0 && stop 0 ;;
        "restart") check_install 0 && restart 0 ;;
        "reload") check_install 0 && reload 0 ;;
        "status") check_install 0 && status 0 ;;
        "enable") check_install 0 && enable 0 ;;
        "disable") check_install 0 && disable 0 ;;
        "config") check_install 0 && config 0 ;;
        "log") check_install 0 && show_log 0 ;;
        "changelog") show_changelog 0 ;;
        "ddnslog") show_ddnslog 0 ;;
        "update") check_install 0 && update 0 $2 ;;
        "install") check_uninstall 0 && install 0 ;;
        "uninstall") check_install 0 && uninstall 0 ;;
        "version") check_install 0 && show_version 0 ;;
        "update_shell") update_shell ;;
        *) show_usage ;;
    esac
else
    show_menu
fi
