# 用法：bash packaging/marketplace.sh <发布包 tar.gz> <空目录>
# 生成 dist 分支内容：两个客户端的市场清单、插件文件，以及解压到 plugin/service 的服务发布包。
set -euo pipefail
if [ "$#" -ne 2 ]; then
    echo '用法 bash packaging/marketplace.sh <发布包 tar.gz> <空目录>' >&2
    exit 2
fi
archive=$1
dest=$2
if [ -L "$dest" ] || { [ -e "$dest" ] && [ ! -d "$dest" ]; }; then
    echo "暂存路径须为实际目录 $dest" >&2
    exit 1
fi
if [ -d "$dest" ] && [ -n "$(ls -A "$dest")" ]; then
    echo "暂存目录必须为空，未覆盖 $dest" >&2
    exit 1
fi
version=$(bash packaging/check-version.sh)
name="com-forward-$version-linux-x64"
if [ "$(basename "$archive")" != "$name.tar.gz" ]; then
    echo "发布包应为 $name.tar.gz" >&2
    exit 1
fi
stage=$(mktemp -d)
trap 'rm -rf "$stage"' EXIT
tar -C "$stage" -xzf "$archive"
if [ "$(ls -A "$stage")" != "$name" ]; then
    echo "发布包只能包含 $name 目录" >&2
    exit 1
fi
python3 -B tests/package.py "$stage/$name"
mkdir -p "$dest"
cp -R packaging/marketplace/. "$dest/"
cp -R plugin "$dest/plugin"
mv "$stage/$name" "$dest/plugin/service"
# 发布包按 umask 077 打包，对插件缓存过严。统一为常规权限，只有服务程序可执行。
find "$dest" -type d -exec chmod 755 {} +
find "$dest" -type f -exec chmod 644 {} +
chmod 755 "$dest/plugin/service/com-forward"
