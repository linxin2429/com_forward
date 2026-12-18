# 用法：bash tests/clients.sh <市场目录或 owner/repo> <期望版本>
# 在独立的 CLAUDE_CONFIG_DIR 和 CODEX_HOME 中按用户的方式添加市场并安装插件，核对两端缓存内容。
# GitHub 来源使用 dist 分支。最后一行输出 Claude Code 的插件安装目录。
set -euo pipefail
source=$1
expected=$2
: "${CLAUDE_CONFIG_DIR:?需要设置 CLAUDE_CONFIG_DIR，避免改动当前用户的配置}"
: "${CODEX_HOME:?需要设置 CODEX_HOME，避免改动当前用户的配置}"
for dir in "$CLAUDE_CONFIG_DIR" "$CODEX_HOME"; do
    if [ -e "$dir" ] && [ -n "$(ls -A "$dir")" ]; then
        echo "需要空配置目录，未更改 $dir" >&2
        exit 1
    fi
    mkdir -p "$dir"
done
checks="$(cd "$(dirname "$0")" && pwd)"
if [ -d "$source" ]; then
    claude plugin marketplace add "$(cd "$source" && pwd)" >&2
    codex plugin marketplace add "$(cd "$source" && pwd)" >&2
else
    claude plugin marketplace add "$source#dist" >&2
    codex plugin marketplace add "$source" --ref dist >&2
fi
claude plugin install com-forward@com-forward >&2
codex plugin add com-forward@com-forward >&2

claude_root=$(claude plugin list --json | python3 -I -c '
import json, sys
plugins = [p for p in json.load(sys.stdin) if p["id"] == "com-forward@com-forward"]
assert len(plugins) == 1 and plugins[0]["version"] == sys.argv[1], plugins
print(plugins[0]["installPath"])' "$expected")
codex_root="$CODEX_HOME/plugins/cache/com-forward/com-forward/$expected"
for root in "$claude_root" "$codex_root"; do
    for manifest in .claude-plugin/plugin.json .codex-plugin/plugin.json service/manifest.json; do
        python3 -I -c 'import json, sys; assert json.load(open(sys.argv[1]))["version"] == sys.argv[2]' \
            "$root/$manifest" "$expected"
    done
    # 会话钩子直接执行附带的服务程序，缓存必须保留可执行位。
    test -x "$root/service/com-forward"
    test "$("$root/service/com-forward" --version)" = "com-forward $expected"
done
python3 -I "$checks/codex_hooks.py" "$codex_root" >&2
echo "$claude_root"
