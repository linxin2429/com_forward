import json
import sys
import time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

# 最小 Streamable HTTP MCP 服务，只提供 sleep 工具，用于测量客户端工具调用超时，
# 以及等待期间的进度通知能否让客户端延长超时。
# 用法：python3 -I tests/client_timeout.py <端口> <事件日志.jsonl>
PORT = int(sys.argv[1])
EVENTS = open(sys.argv[2], "a", buffering=1)
TOOL = {
    "name": "sleep",
    "description": "等待指定秒数后返回实际耗时，用于测量客户端工具调用超时。",
    "inputSchema": {
        "type": "object",
        "properties": {
            "seconds": {"type": "integer", "minimum": 1, "maximum": 900},
            "progress_every": {"type": "integer", "minimum": 0, "maximum": 60},
        },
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

    def stream(self, rid, seconds, every, token):
        # 以 SSE 响应，每 every 秒发一次进度通知，最后发结果。连接按关闭定界。
        self.send_response(200)
        self.send_header("Content-Type", "text/event-stream")
        self.send_header("Cache-Control", "no-cache")
        self.send_header("Connection", "close")
        self.end_headers()
        self.close_connection = True
        start = time.monotonic()

        def send(message):
            self.wfile.write(b"event: message\ndata: " + json.dumps(message).encode() + b"\n\n")
            self.wfile.flush()

        try:
            while (elapsed := time.monotonic() - start) < seconds:
                time.sleep(min(every, seconds - elapsed))
                done = round(time.monotonic() - start, 1)
                if done < seconds:
                    send({"jsonrpc": "2.0", "method": "notifications/progress",
                          "params": {"progressToken": token, "progress": done, "total": seconds,
                                     "message": f"已等待 {done} 秒"}})
            text = json.dumps({"slept_seconds": round(time.monotonic() - start, 3)})
            send({"jsonrpc": "2.0", "id": rid,
                  "result": {"content": [{"type": "text", "text": text}], "isError": False}})
            record(event="call_end", id=rid, seconds=seconds, delivered=True)
        except OSError as e:
            # 写失败的时刻即客户端放弃等待的上界
            record(event="call_end", id=rid, seconds=seconds, delivered=False,
                   after=round(time.monotonic() - start, 1), error=type(e).__name__)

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
            every = msg["params"]["arguments"].get("progress_every", 0)
            token = msg["params"].get("_meta", {}).get("progressToken")
            record(event="call_start", id=rid, seconds=seconds, every=every, token=token, agent=agent)
            if every and token is not None and "text/event-stream" in self.headers.get("Accept", ""):
                return self.stream(rid, seconds, every, token)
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
