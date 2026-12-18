import argparse
import asyncio
import hashlib
import os
from pathlib import Path
import secrets
import subprocess
import sys

PREFIX = bytes.fromhex("00 0a 0d 1a ff 7e 2e 0a 7e 2e")
HELLO = bytes.fromhex("43 46 57 00 0a 0d 1a ff 00 02")
SIZE = len(PREFIX) + 65536


def reverse_vector(index):
    seed = b"com-forward/B1" + bytes([index])
    return PREFIX + b"".join(
        hashlib.sha256(seed + i.to_bytes(4, "big")).digest() for i in range(2048)
    )


async def expect(reader, expected, stage):
    offset = 0
    while offset < len(expected):
        try:
            block = await asyncio.wait_for(reader.read(len(expected) - offset), 5)
        except TimeoutError as exc:
            raise ValueError(f"{stage} timeout offset={offset}") from exc
        if not block:
            raise ValueError(f"{stage} EOF offset={offset}")
        part = expected[offset:offset + len(block)]
        if block != part:
            first = next(i for i, (a, b) in enumerate(zip(block, part)) if a != b)
            raise ValueError(f"{stage} mismatch offset={offset + first}")
        offset += len(block)


async def send(writer, data, index):
    # 第二轮恰好在 LF 和 ~. 之间拆分，分段推进。
    offset = 0
    while offset < len(data):
        size = len(data) if index == 0 else (8 if offset == 0 else 257)
        block = data[offset:offset + size]
        try:
            writer.write(block)
            await asyncio.wait_for(writer.drain(), 5)
        except (OSError, TimeoutError) as exc:
            raise ValueError(f"stdin write offset={offset}") from exc
        offset += len(block)
    if index == 1:
        writer.close()


async def exchange(proc, digest):
    await expect(proc.stdout, HELLO + digest, "hello")
    for index, mode in enumerate(("continuous", "fragmented")):
        data = PREFIX + os.urandom(65536)
        ack = SIZE.to_bytes(4, "big") + hashlib.sha256(data).digest()
        tasks = [
            asyncio.create_task(send(proc.stdin, data, index)),
            asyncio.create_task(expect(proc.stdout, ack, f"{mode} stdin length/SHA-256")),
        ]
        try:
            await asyncio.gather(*tasks)
        finally:
            for task in tasks:
                if not task.done():
                    task.cancel()
            await asyncio.gather(*tasks, return_exceptions=True)
        await expect(proc.stdout, reverse_vector(index), f"{mode} stdout")
    if await proc.stdout.read(1):
        raise ValueError(f"stdout trailing data offset={SIZE}")
    if await proc.wait():
        raise ValueError("probe exited unsuccessfully")


async def run(command, digest):
    proc = await asyncio.create_subprocess_exec(
        *command, stdin=asyncio.subprocess.PIPE, stdout=asyncio.subprocess.PIPE,
        stderr=asyncio.subprocess.DEVNULL, env={**os.environ, "LC_ALL": "C"}
    )
    try:
        await asyncio.wait_for(exchange(proc, digest), 30)
    except (ValueError, OSError, TimeoutError) as exc:
        if proc.returncode is None:
            try:
                proc.kill()
            except ProcessLookupError:
                # 子进程可能已经退出，仍需等待实际退出状态。
                await proc.wait()
        # 失败时仍排空剩余管道，避免因背压无法回收子进程。
        while await proc.stdout.read(65536):
            pass
        status = await proc.wait()
        raise ValueError(f"{exc or 'exchange timeout'} exit={status}") from exc


def remote(args, digest):
    # 只复用调用者指定的测试连接，失效时禁止重新认证。
    socket = str(args.socket.resolve(strict=True))
    if not args.socket.is_socket() or any(c in socket for c in '%"\r\n\\'):
        raise ValueError("invalid control socket")
    if not args.address or args.address.startswith("-") or any(
        c not in "abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789.-_:" for c in args.address
    ):
        raise ValueError("invalid address")
    if not args.user or any(c in args.user for c in '"%\\\r\n'):
        raise ValueError("invalid user")
    options = ["-F", "/dev/null"]
    for opt in ("ControlMaster=no", "ProxyCommand=false", "BatchMode=yes",
                "StrictHostKeyChecking=yes", "UpdateHostKeys=no", "ForwardAgent=no",
                "ForwardX11=no", "ClearAllForwardings=yes"):
        options.extend(["-o", opt])
    ssh = ["/usr/bin/ssh", *options, "-T", "-e", "none", "-S", socket,
           "-l", args.user, "-p", str(args.port), args.address]
    host = f"[{args.address}]" if ":" in args.address else args.address
    sftp = ["/usr/bin/sftp", *options, "-S", "/usr/bin/ssh", "-b", "-",
            "-o", f'ControlPath="{socket}"', "-o", f'User="{args.user}"',
            "-P", str(args.port), host]
    name = f"b1-{digest.hex()}-{secrets.token_hex(8)}.exe"

    def batch(action):
        stage = action.split()[0]
        try:
            subprocess.run(sftp, input=(action + "\n").encode(), check=True, timeout=30,
                           cwd=args.probe.parent, stdout=subprocess.DEVNULL,
                           stderr=subprocess.DEVNULL, env={**os.environ, "LC_ALL": "C"})
        except subprocess.CalledProcessError as exc:
            raise ValueError(f"sftp {stage} exit={exc.returncode}") from exc
        except subprocess.TimeoutExpired as exc:
            raise ValueError(f"sftp {stage} timeout") from exc

    if args.probe.name != "b1-probe.exe":
        raise ValueError("expected b1-probe.exe")
    try:
        batch(f"put b1-probe.exe {name}")
        asyncio.run(run([*ssh, ".\\" + name], digest))
    finally:
        failed = sys.exception() is not None
        try:
            batch(f"rm {name}")
        except (OSError, ValueError) as exc:
            if not failed:
                raise
            print(f"cleanup failed for {name}: {exc}", file=sys.stderr)


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("probe", type=Path)
    parser.add_argument("--socket", type=Path)
    parser.add_argument("--address")
    parser.add_argument("--user")
    parser.add_argument("--port", type=int, default=22)
    args = parser.parse_args()
    if any((args.socket, args.address, args.user)) and not all((args.socket, args.address, args.user)):
        parser.error("remote runs require --socket, --address and --user")
    args.probe = args.probe.resolve(strict=True)
    with args.probe.open("rb") as source:
        digest = hashlib.file_digest(source, "sha256").digest()
    if args.socket:
        remote(args, digest)
    else:
        asyncio.run(run([str(args.probe)], digest))
    print(f"B1 {'SSH' if args.socket else 'local'} ok, continuous + fragmented, {SIZE} bytes each way per round")


if __name__ == "__main__":
    try:
        main()
    except (OSError, ValueError, subprocess.SubprocessError) as error:
        sys.exit(f"B1 failed: {error}")
