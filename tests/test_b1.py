import asyncio
import hashlib
from pathlib import Path
import socket
import subprocess
import tempfile
from types import SimpleNamespace
import unittest
from unittest.mock import patch

import b1


class Probe(unittest.IsolatedAsyncioTestCase):
    async def test_corrupt_stream(self):
        for stage, original, actual, error in [
            ("hello", b1.HELLO, b"noise" + b1.HELLO, "mismatch offset=0"),
            ("hello", b1.HELLO, b1.HELLO[:3], "EOF offset=3"),
            ("stdout", b1.PREFIX, b1.PREFIX.replace(b"\n", b"\r\n"), "mismatch offset=1"),
            ("stdin digest", hashlib.sha256(b"x").digest(), bytes(32), "mismatch offset=0"),
        ]:
            stream = asyncio.StreamReader()
            stream.feed_data(actual)
            stream.feed_eof()
            with self.assertRaisesRegex(ValueError, f"{stage} {error}"):
                await b1.expect(stream, original, stage)

    async def test_noise_after_second_round(self):
        data = b1.PREFIX + bytes(65536)
        ack = b1.SIZE.to_bytes(4, "big") + hashlib.sha256(data).digest()
        stream = asyncio.StreamReader()
        stream.feed_data(b1.HELLO + bytes(32))
        for i in range(2):
            stream.feed_data(ack + b1.reverse_vector(i))
        stream.feed_data(b"!")
        stream.feed_eof()
        proc = SimpleNamespace(stdout=stream, stdin=None)
        with patch("b1.os.urandom", return_value=bytes(65536)), patch("b1.send"):
            with self.assertRaisesRegex(ValueError, "trailing data"):
                await b1.exchange(proc, bytes(32))


class SSH(unittest.TestCase):
    def test_only_shared_channels_and_cleanup_on_failure(self):
        with tempfile.TemporaryDirectory() as root, socket.socket(socket.AF_UNIX) as sock:
            args = SimpleNamespace(
                probe=Path(root) / "b1-probe.exe", socket=Path(root) / "control",
                address="192.0.2.1", user="test user", port=2222
            )
            sock.bind(str(args.socket))
            with patch.object(subprocess, "run") as sftp, patch("b1.run", side_effect=ValueError("bad hello")) as run:
                with self.assertRaisesRegex(ValueError, "bad hello"):
                    b1.remote(args, bytes(32))
            put, remove = sftp.call_args_list
            name = put.kwargs["input"].split()[-1].decode()
            self.assertEqual(remove.kwargs["input"], f"rm {name}\n".encode())
            command = run.call_args.args[0]
            self.assertEqual(command[-1], ".\\" + name)
            self.assertNotIn(args.user, name)
            self.assertIn("-T", command)
            self.assertEqual(command[command.index("-e") + 1], "none")
            for argv in (command, put.args[0], remove.args[0]):
                self.assertIn("ControlMaster=no", argv)
                self.assertIn("ProxyCommand=false", argv)
                self.assertIn("BatchMode=yes", argv)


if __name__ == "__main__":
    unittest.main()
