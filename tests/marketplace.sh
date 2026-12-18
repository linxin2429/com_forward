# 用法：bash tests/marketplace.sh <插件目录> [旧版本发布包 tar.gz]
# 在没有安装过 com-forward 的用户环境中，按客户端会话钩子的方式安装服务，可选先安装旧版本以验证升级。
# 会真实启用当前用户的 systemd 服务，只能在 CI 主机或一次性容器中运行。
set -euo pipefail
plugin=$(cd "$1" && pwd)
previous=${2:-}
probe="$(cd "$(dirname "$0")" && pwd)/mcp_probe.py"
version=$(python3 -I -c 'import json, sys; print(json.load(open(sys.argv[1]))["version"])' "$plugin/.claude-plugin/plugin.json")
data="${XDG_DATA_HOME:-$HOME/.local/share}/com-forward"
unit="${XDG_CONFIG_HOME:-$HOME/.config}/systemd/user/com-forward.service"
if [ -e "$data" ] || [ -e "$unit" ]; then
    echo "当前用户已安装过 com-forward，拒绝在此环境测试" >&2
    exit 1
fi
cli="$HOME/.local/bin/com-forward"
running() {
    "$cli" status | python3 -I -c 'import json, sys; print(json.load(sys.stdin)["version"])'
}
hook() {
    sh "$plugin/hooks/session-start.sh" </dev/null
}

if [ -n "$previous" ]; then
    old=$(mktemp -d)
    tar -C "$old" -xzf "$previous"
    "$old"/com-forward-*/com-forward install
    from=$(running)
    echo "已安装旧版本 $from"
    output=$(hook)
    test "$output" = "com-forward 服务已从 $from 升级到 $version"
else
    output=$(hook)
    case "$output" in
        "已安装 com-forward 服务 $version。"*) ;;
        *) echo "首次安装输出异常：$output" >&2; exit 1 ;;
    esac
fi
echo "$output"
test "$(running)" = "$version"
# 版本一致时钩子不输出任何内容，避免每次会话都向上下文追加说明。
test -z "$(hook)"
result=$("$cli" mcp-headers | python3 -I "$probe")
echo "MCP $result"
test "$result" = "$version serial_close serial_hosts serial_list serial_open serial_read serial_sessions serial_write"
