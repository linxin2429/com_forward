# 检查 Cargo 工作区、Cargo.lock 和两份插件清单的版本一致，并输出版本号。
# 传入 Git 标签（如 v0.1.2）时还要求标签与版本一致。客户端按版本号判断插件是否有更新。
set -euo pipefail
cargo=$(sed -n 's/^version = "\(.*\)"$/\1/p' Cargo.toml | head -n 1)
fail=0
for name in com-forward com-forward-worker com-forward-protocol; do
    lock=$(awk -v name="$name" '$0 == "name = \"" name "\"" { getline; gsub(/version = |"/, ""); print }' Cargo.lock)
    if [ "$lock" != "$cargo" ]; then
        echo "Cargo.lock 中 $name 为 $lock，Cargo.toml 为 $cargo" >&2
        fail=1
    fi
done
for manifest in plugin/.claude-plugin/plugin.json plugin/.codex-plugin/plugin.json; do
    plugin=$(python3 -I -c 'import json, sys; print(json.load(open(sys.argv[1]))["version"])' "$manifest")
    if [ "$plugin" != "$cargo" ]; then
        echo "$manifest 为 $plugin，Cargo.toml 为 $cargo" >&2
        fail=1
    fi
done
if [ "$#" -gt 0 ] && [ "$1" != "v$cargo" ]; then
    echo "标签 $1 与版本 $cargo 不一致" >&2
    fail=1
fi
[ "$fail" -eq 0 ]
echo "$cargo"
