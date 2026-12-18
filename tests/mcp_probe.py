# 从标准输入读取 com-forward mcp-headers 输出的认证头，按客户端的方式初始化 MCP 并列出工具。
# 认证头只在内存中使用，不打印。
import json
import sys
import urllib.request

URL = "http://127.0.0.1:17836/mcp"


def call(headers, body, session=None):
    request = urllib.request.Request(URL, data=json.dumps(body).encode(), method="POST")
    for key, value in headers.items():
        request.add_header(key, value)
    request.add_header("Content-Type", "application/json")
    request.add_header("Accept", "application/json, text/event-stream")
    request.add_header("MCP-Protocol-Version", "2025-06-18")
    if session:
        request.add_header("Mcp-Session-Id", session)
    # 本机服务禁止经代理访问。
    opener = urllib.request.build_opener(urllib.request.ProxyHandler({}))
    with opener.open(request, timeout=10) as response:
        data = response.read()
        return response.headers.get("Mcp-Session-Id"), json.loads(data) if data else {}


def main():
    headers = json.loads(sys.stdin.read())
    session, init = call(headers, {
        "jsonrpc": "2.0", "id": 1, "method": "initialize",
        "params": {"protocolVersion": "2025-06-18", "capabilities": {},
                   "clientInfo": {"name": "com-forward-probe", "version": "0"}},
    })
    if "result" not in init:
        raise SystemExit(f"initialize 失败 {init}")
    call(headers, {"jsonrpc": "2.0", "method": "notifications/initialized"}, session)
    _, listed = call(headers, {"jsonrpc": "2.0", "id": 2, "method": "tools/list"}, session)
    names = sorted(tool["name"] for tool in listed["result"]["tools"])
    print(init["result"]["serverInfo"]["version"], " ".join(names))


if __name__ == "__main__":
    main()
