set -euo pipefail
umask 077
target="${CARGO_TARGET_DIR:-target}"
musl="$target/x86_64-unknown-linux-musl/release"
version=$("$musl/com-forward" --version | cut -d ' ' -f2)
name="com-forward-$version-linux-x64"
stage=$(mktemp -d "$target/package.XXXXXXXX")
trap 'rm -rf "$stage"' EXIT
root="$stage/$name"
linux="$root/workers/linux-x64/com-forward-worker"
windows="$root/workers/windows-x64/com-forward-worker.exe"
install -Dm700 "$musl/com-forward" "$root/com-forward"
install -Dm600 "$musl/com-forward-worker" "$linux"
install -Dm600 "$target/x86_64-pc-windows-gnu/release/com-forward-worker.exe" "$windows"
export LC_ALL=C
# 服务程序随插件分发到各发行版，与 Linux Worker 一样不能依赖本机 glibc 版本。
for program in "$root/com-forward" "$linux"; do
    readelf -l -d "$program" > "$stage/elf"
    if grep -E 'INTERP|NEEDED' "$stage/elf"; then
        echo "$(basename "$program") 必须静态链接" >&2
        exit 1
    fi
done
objdump -p "$windows" > "$stage/pe"
grep -q 'file format pei-x86-64' "$stage/pe"
awk '/DLL Name:/ { print tolower($3) }' "$stage/pe" > "$stage/dll"
test -s "$stage/dll"
if grep -Ev '^(advapi32|api-ms-win-core-synch-l1-2-0|cfgmgr32|kernel32|ntdll|setupapi|userenv|ws2_32|bcryptprimitives|msvcrt)\.dll$' "$stage/dll"; then
    echo 'Windows Worker 出现未经核验的依赖' >&2
    exit 1
fi
cat > "$root/manifest.json" <<EOF
{
  "version": "$version",
  "protocol": 1,
  "workers": {
    "linux-x64": "$(sha256sum "$linux" | cut -d ' ' -f1)",
    "windows-x64": "$(sha256sum "$windows" | cut -d ' ' -f1)"
  }
}
EOF
tar -C "$stage" -czf "$stage/$name.tar.gz" "$name"
mkdir "$stage/unpack"
tar -C "$stage/unpack" -xzf "$stage/$name.tar.gz"
diff -r "$root" "$stage/unpack/$name"
python3 -B tests/package.py "$stage/unpack/$name"
mkdir -p "$target/dist"
mv "$stage/$name.tar.gz" "$target/dist/"
cd "$target/dist"
sha256sum "$name.tar.gz" > "$name.tar.gz.sha256"
sha256sum -c "$name.tar.gz.sha256"
