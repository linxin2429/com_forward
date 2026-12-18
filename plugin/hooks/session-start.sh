# 客户端会话启动时调用插件附带的服务程序，按需安装本机服务，或在没有打开的会话时升级。
# 源码仓库中的插件目录不含服务程序，服务也只支持 Linux x64，这两种情况直接跳过。
set -eu
service="$(dirname "$0")/../service/com-forward"
if [ "$(uname -sm)" != "Linux x86_64" ] || [ ! -f "$service" ]; then
    exit 0
fi
# systemctl --user 和服务路径都依赖运行目录，客户端未传递时使用登录会话的默认位置。
XDG_RUNTIME_DIR="${XDG_RUNTIME_DIR:-/run/user/$(id -u)}"
export XDG_RUNTIME_DIR
exec "$service" install --auto </dev/null
