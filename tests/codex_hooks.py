# 通过 Codex app-server 列出 hooks 和 skills，确认插件的会话启动钩子已被识别且插件根目录已替换，附带的 skill 已加载。
# 用法：python3 -I tests/codex_hooks.py <插件安装目录>，需设置独立的 CODEX_HOME。
import json
import os
import subprocess
import sys
import tempfile


def main():
    root = sys.argv[1]
    cwd = tempfile.mkdtemp()
    proc = subprocess.Popen(["codex", "app-server"], stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                            stderr=subprocess.DEVNULL, text=True, cwd=cwd)

    def request(id_, method, params):
        proc.stdin.write(json.dumps({"id": id_, "method": method, "params": params}) + "\n")
        proc.stdin.flush()
        for line in proc.stdout:
            message = json.loads(line)
            if message.get("id") == id_:
                return message

    try:
        request(1, "initialize", {"clientInfo": {"name": "com-forward-check", "version": "0"}})
        proc.stdin.write(json.dumps({"method": "initialized"}) + "\n")
        proc.stdin.flush()
        listed = request(2, "hooks/list", {"cwds": [cwd]})
        skills = request(3, "skills/list", {"cwds": [cwd]})
    finally:
        proc.terminate()
    # 插件清单的 skills 字段生效时，Codex 以插件名为前缀列出附带的 skill
    found = [s for s in skills["result"]["data"][0]["skills"]
             if s.get("pluginId") == "com-forward@com-forward"]
    path = os.path.join(root, "skills/serial-automation/SKILL.md")
    if [(s["name"], s["path"]) for s in found] != [("com-forward:serial-automation", path)]:
        raise SystemExit(f"Codex 插件 skill 不符 {found}")
    entry = listed["result"]["data"][0]
    if entry["errors"]:
        raise SystemExit(f"Codex 读取 hooks 出错 {entry['errors']}")
    hooks = [h for h in entry["hooks"] if h.get("pluginId") == "com-forward@com-forward"]
    expected = f'sh "{os.path.join(root, "hooks/session-start.sh")}"'
    if [(h["eventName"], h["command"]) for h in hooks] != [("sessionStart", expected)]:
        raise SystemExit(f"Codex 插件钩子不符 {hooks}")
    print(f"Codex 会话启动钩子 {hooks[0]['trustStatus']}")


if __name__ == "__main__":
    main()
