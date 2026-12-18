import hashlib
import json
from pathlib import Path
import subprocess
import sys
import tempfile


def verify(root):
    manifest = json.loads((root / "manifest.json").read_text())
    if manifest["protocol"] != 2 or set(manifest["workers"]) != {"windows-x64", "linux-x64"}:
        raise ValueError("manifest")
    for platform, digest in manifest["workers"].items():
        name = "com-forward-worker" + (".exe" if platform == "windows-x64" else "")
        worker = root / "workers" / platform / name
        with worker.open("rb") as stream:
            if hashlib.file_digest(stream, "sha256").hexdigest() != digest:
                raise ValueError(platform)
        if platform == "linux-x64":
            worker.chmod(0o700)
            result = subprocess.run([worker], input=b"", capture_output=True, timeout=5)
            if result.stdout != b"CFW\0\n\r\x1a\xff\0\x02" + bytes.fromhex(digest):
                raise ValueError("Hello")
    with tempfile.TemporaryDirectory() as home:
        config = Path(home) / ".config/com-forward"
        config.mkdir(mode=0o700, parents=True)
        hosts = config / "hosts.json"
        hosts.write_text('{"schema":1,"hosts":{}}')
        hosts.chmod(0o600)
        env = {"HOME": home, "XDG_RUNTIME_DIR": home}
        cli = root / "com-forward"
        version = subprocess.check_output([cli, "--version"], env=env, text=True).strip()
        if version != "com-forward " + manifest["version"]:
            raise ValueError("version")
        if subprocess.check_output([cli, "host", "list"], env=env):
            raise ValueError("hosts")


if __name__ == "__main__":
    verify(Path(sys.argv[1]).resolve())
