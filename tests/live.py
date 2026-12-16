import http.client
import json
import os
from pathlib import Path
import re
import subprocess
import sys
import termios
import time


CLI = Path.home() / ".local/bin/com-forward"
HOST = os.environ.get("HOST", "")


def require(ok, stage):
    if not ok:
        raise RuntimeError(stage)


def protected_input(label):
    with open("/dev/tty", "r", encoding="utf8") as tty:
        settings = termios.tcgetattr(tty)
        hidden = settings.copy()
        hidden[3] &= ~termios.ECHO
        termios.tcsetattr(tty, termios.TCSAFLUSH, hidden)
        try:
            print(label, file=sys.stderr, end="", flush=True)
            return tty.readline().rstrip("\r\n")
        finally:
            termios.tcsetattr(tty, termios.TCSAFLUSH, settings)
            print(file=sys.stderr)


def cli(*args):
    proc = subprocess.run([CLI, *args], capture_output=True, timeout=100, check=False)
    require(proc.returncode == 0, args[0])
    if args[0] in {"status", "session"}:
        return json.loads(proc.stdout)
    return proc.stdout.decode()


def call(name, **args):
    cli("status")
    config = Path(os.environ.get("XDG_CONFIG_HOME") or Path.home() / ".config")
    token = (config / "com-forward/token").read_text().removesuffix("\n")
    require(re.fullmatch("[a-f0-9]{64}", token), "token")
    client = http.client.HTTPConnection("127.0.0.1", 17836, timeout=60)
    try:
        client.request("POST", "/mcp", json.dumps({
            "jsonrpc": "2.0", "id": 1, "method": "tools/call",
            "params": {"name": name, "arguments": args}
        }), {
            "Authorization": "Bearer " + token,
            "Content-Type": "application/json",
            "Accept": "application/json, text/event-stream"
        })
        response = client.getresponse()
        require(response.status == 200, name)
        result = json.load(response)["result"]
        if result["isError"]:
            code = json.loads(result["content"][0]["text"])["code"]
            require(re.fullmatch("[A-Z_]+", code), name)
            raise RuntimeError(name + " " + code)
        return result["structuredContent"]
    finally:
        client.close()


def opened():
    result = call("serial_open", host=HOST, port="COM4", baud_rate=115200,
                  data_bits=8, parity="none", stop_bits=1, log_mode="off")
    session = result["session_id"]
    if result["log_path"] is not None:
        call("serial_close", session_id=session)
        raise RuntimeError("log_mode")
    return session


def main():
    require(re.fullmatch("[a-zA-Z0-9][a-zA-Z0-9_-]{0,62}", HOST), "HOST")
    require(any(line.startswith(HOST + "\twindows-x64\t")
                for line in cli("host", "list").splitlines()), "windows-x64")
    require(sys.stdin.isatty() and sys.stderr.isatty(), "需要控制终端")
    with open("/dev/tty", "r", encoding="utf8") as tty:
        print(f"仅操作 {HOST} COM4，发送一次指令并停启共享服务。输入别名确认授权", file=sys.stderr)
        require(tty.readline().strip() == HOST, "取消")
    require(not cli("session", "list")["sessions"], "已有共享会话")
    ports = call("serial_list", host=HOST)["ports"]
    require({"COM1", "COM3", "COM4"} <= {p["port"] for p in ports}, "serial_list")
    secret = protected_input("登录指令（自动追加 CRLF） ")
    marker = protected_input("设备回复应包含的特征（排除指令回显和背景输出） ")
    require(secret and marker and marker not in secret and len(marker.encode()) <= 8192
            and len(secret.encode()) <= 65534, "输入无效")
    session = opened()
    try:
        start = time.monotonic()
        result = call("serial_write", session_id=session, data=secret,
                      line_ending="crlf", wait={"until": [marker]})
        require(result["matched"] == marker, "未确认设备回复，禁止自动重试")
        print(f"COM4 回复已确认，用时 {time.monotonic() - start:.3f} 秒")
    finally:
        call("serial_close", session_id=session)
    call("serial_close", session_id=opened())
    session = opened()
    sessions = cli("session", "list")["sessions"]
    if [s["session_id"] for s in sessions] != [session]:
        call("serial_close", session_id=session)
        raise RuntimeError("有其他会话，取消停机")
    cli("stop")
    cli("restart")
    call("serial_close", session_id=opened())
    print("COM4 关闭、重开及服务停启后重开通过。请另行核对目标机进程退出和默认 shell。")


if __name__ == "__main__":
    try:
        main()
    except RuntimeError as error:
        sys.exit(str(error))
    except (Exception, KeyboardInterrupt):
        sys.exit("实机验收中断，请检查服务及会话状态，禁止自动重发")
