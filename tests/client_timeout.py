import json
import sys
import time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

# 最小 Streamable HTTP MCP 服务，只提供 sleep 工具，用于测量客户端工具调用超时。
# 用法：python3 -I tests/client_timeout.py <端口> <事件日志.jsonl>
PORT = int(sys.argv[1])
EVENTS = open(sys.argv[2], "a", buffering=1)
TOOL = {
    "name": "sleep",
    "description": "等待指定秒数后返回实际耗时，用于测量客户端工具调用超时。",
    "inputSchema": {
        "type": "object",
        "properties": {"seconds": {"type": "integer", "minimum": 1, "maximum": 900}},
        "required": ["seconds"],
        "additionalProperties": False,
    },
}


def record(**event):
    event["t"] = round(time.time(), 3)
    EVENTS.write(json.dumps(event, ensure_ascii=False) + "\n")


class Handler(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def log_message(self, format, *args):
        del format, args

    def reply(self, status, body=None):
        data = b"" if body is None else json.dumps(body).encode()
        self.send_response(status)
        if body is not None:
            self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(data)))
        self.end_headers()
        self.wfile.write(data)
        self.wfile.flush()

    def do_GET(self):
        self.reply(405)

    def do_DELETE(self):
        self.reply(405)

    def do_POST(self):
        msg = json.loads(self.rfile.read(int(self.headers.get("Content-Length", 0))))
        agent = self.headers.get("User-Agent", "")
        if "id" not in msg:
            record(event="notify", method=msg.get("method"), params=msg.get("params"), agent=agent)
            return self.reply(202)
        method, rid = msg.get("method"), msg["id"]
        if method == "initialize":
            version = msg.get("params", {}).get("protocolVersion", "2025-06-18")
            result = {
                "protocolVersion": version,
                "capabilities": {"tools": {}},
                "serverInfo": {"name": "timeout-probe", "version": "1"},
            }
            record(event="initialize", version=version, agent=agent)
        elif method == "tools/list":
            result = {"tools": [TOOL]}
        elif method == "ping":
            result = {}
        elif method == "tools/call":
            seconds = msg["params"]["arguments"]["seconds"]
            record(event="call_start", id=rid, seconds=seconds, agent=agent)
            start = time.monotonic()
            time.sleep(seconds)
            elapsed = round(time.monotonic() - start, 3)
            text = json.dumps({"slept_seconds": elapsed})
            result = {"content": [{"type": "text", "text": text}], "isError": False}
            # 客户端超时后通常已断开连接，写回失败即说明结果未被接收
            try:
                self.reply(200, {"jsonrpc": "2.0", "id": rid, "result": result})
                record(event="call_end", id=rid, seconds=seconds, delivered=True)
            except OSError as e:
                record(event="call_end", id=rid, seconds=seconds, delivered=False, error=type(e).__name__)
            return
        else:
            return self.reply(200, {"jsonrpc": "2.0", "id": rid, "error": {"code": -32601, "message": "未知方法"}})
        self.reply(200, {"jsonrpc": "2.0", "id": rid, "result": result})


ThreadingHTTPServer(("127.0.0.1", PORT), Handler).serve_forever()
