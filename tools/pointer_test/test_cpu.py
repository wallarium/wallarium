#!/usr/bin/python3
"""Fake private Unix server only: no Wayland compositor, GPU or real input."""
import argparse
import hashlib
import json
import os
from pathlib import Path
import socket
import struct
import subprocess
import sys
import tempfile
import threading
import time


def starttime(pid):
    return Path(f"/proc/{pid}/stat").read_text().rsplit(")", 1)[1].split()[19]


def identity(path):
    return {"path": str(path), "sha256": hashlib.sha256(path.read_bytes()).hexdigest(),
            "size": path.stat().st_size}


class FakeServer:
    def __init__(self, directory):
        self.path = str(Path(directory) / "wayland-private")
        self.listener = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        self.listener.bind(self.path)
        self.listener.listen(8)
        self.listener.settimeout(0.03)
        self.connections = 0
        self.received = bytearray()
        self.error = None
        self.stopped = threading.Event()
        self.ready = threading.Event()
        self.drain_requested = threading.Event()
        self.drained = threading.Event()
        self.thread = threading.Thread(target=self.serve)
        self.thread.start()
        if not self.ready.wait(timeout=1):
            self.close()
            raise RuntimeError("fake server did not become ready")

    def serve(self):
        try:
            self.ready.set()
            while not self.stopped.is_set():
                try:
                    client, _ = self.listener.accept()
                except TimeoutError:
                    # An empty accept queue AFTER client exit rules out a hidden late connect.
                    if self.drain_requested.is_set():
                        self.drained.set()
                    continue
                self.connections += 1
                with client:
                    client.settimeout(0.03)
                    while not self.stopped.is_set():
                        try:
                            data = client.recv(4096)
                        except TimeoutError:
                            continue
                        if not data:
                            break
                        self.received.extend(data)
                        if len(self.received) > 4096:
                            raise RuntimeError("fake server receive cap exceeded")
                # Deliberately never sends registry/global/sync replies.
        except BaseException as error:
            self.error = repr(error)

    def close(self):
        # A client can exit before the server thread has accepted its queued connection.
        # Drain it through EOF, then observe a bounded empty-listener timeout first.
        self.drain_requested.set()
        drained = self.drained.wait(timeout=1)
        self.stopped.set()
        self.thread.join(timeout=1)
        self.listener.close()
        if self.thread.is_alive() or self.error or not drained:
            raise RuntimeError(f"fake server did not stop cleanly: {self.error}")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--client", type=Path, required=True)
    parser.add_argument("--receipt", type=Path, required=True)
    args = parser.parse_args()
    client = args.client.resolve(strict=True)
    if not args.client.is_absolute() or not args.receipt.is_absolute() or args.receipt.exists():
        parser.error("explicit absolute client and fresh receipt required")
    build_receipt = client.parent / "build-receipt.json"
    build_before = identity(build_receipt)
    build = json.loads(build_receipt.read_text())
    client_before = identity(client)
    test_path = Path(__file__).resolve()
    test_before = identity(test_path)
    if build.get("status") != "BUILD_PASS_NATIVE_NOT_RUN" or not any(
            item.get("path") == str(client) and item.get("sha256") == client_before["sha256"]
            for item in build.get("outputs", [])):
        parser.error("client ELF is not bound to the adjacent successful build receipt")
    source_before = [identity(test_path.parent / name) for name in ("client.c", "build.py", "test_cpu.py", "README.md")]
    for source in source_before:
        if not any(item.get("path") == source["path"] and item.get("sha256") == source["sha256"]
                   for item in build.get("inputs", [])):
            parser.error("CPU source does not match build receipt input")
    bindings = {"client": client_before, "test_cpu": test_before, "build_receipt": build_before,
                "source": source_before, "python": str(Path(sys.executable).resolve())}
    results = []
    failure = None
    # Expected wrong peer remains live with a distinct PID and the exact same Python executable.
    other = subprocess.Popen([sys.executable, "-I", "-c", "import sys; sys.stdin.buffer.read(1)"], stdin=subprocess.PIPE)
    try:
        for case in ("invalid_batch", "outside", "small_extent", "unbalanced", "too_many", "numeric_overflow",
                     "missing_explicit_socket", "no_environment_fallback", "wrong_peer", "wrong_start", "wrong_exe", "registry_stall"):
            with tempfile.TemporaryDirectory(prefix="wlr-pointer-cpu-") as directory:
                os.chmod(directory, 0o700)
                server = FakeServer(directory)
                argv = [str(client), "--socket", server.path, "--pid", str(os.getpid()),
                        "--start", starttime(os.getpid()), "--exe", str(Path(sys.executable).resolve()),
                        "--width", "1280", "--height", "800", "--deadline-ms", "250",
                        "--events", "move:32:48,down,up"]
                if case == "invalid_batch": argv[-1] = "move:32:48,keyboard"
                elif case == "outside": argv[-1] = "move:1280:48"
                elif case == "small_extent": argv[10], argv[12], argv[-1] = "2", "2", "move:9:1"
                elif case == "unbalanced": argv[-1] = "move:32:48,down"
                elif case == "too_many": argv[-1] = ",".join(["move:32:48"] * 65)
                elif case == "numeric_overflow": argv[10] = "18446744073709551616"
                elif case == "missing_explicit_socket": del argv[1:3]
                elif case == "no_environment_fallback": argv[2] = str(Path(directory) / "missing")
                elif case == "wrong_peer": argv[4], argv[6] = str(other.pid), starttime(other.pid)
                elif case == "wrong_start": argv[6] = str(int(argv[6]) + 1)
                elif case == "wrong_exe": argv[8] = "/usr/bin/false"
                env = dict(os.environ, WAYLAND_DISPLAY=Path(server.path).name, XDG_RUNTIME_DIR=directory,
                           WAYLAND_SOCKET="999", DISPLAY=":0")
                started = time.monotonic()
                try:
                    run = subprocess.run(argv, stdin=subprocess.DEVNULL, capture_output=True,
                                         env=env, timeout=2, check=False)
                    elapsed = time.monotonic() - started
                finally:
                    server.close()
                parse_cases = {"invalid_batch", "outside", "small_extent", "unbalanced", "too_many",
                               "numeric_overflow", "missing_explicit_socket"}
                expected = {2} if case in parse_cases else ({1, 124} if case == "registry_stall" else {1})
                if run.returncode not in expected or elapsed > 1.25:
                    raise AssertionError(f"{case}: accepted or missed deadline: {run.returncode}/{elapsed}")
                if len(run.stdout) + len(run.stderr) > 8192:
                    raise AssertionError("unexpected diagnostic volume")
                if case == "registry_stall":
                    if server.connections != 1 or not server.received:
                        raise AssertionError("stall did not exercise verified same-FD display connection")
                    wire = bytes(server.received)
                    while wire:
                        if len(wire) < 8:
                            raise AssertionError("truncated display request")
                        object_id, word = struct.unpack("=II", wire[:8])
                        size, opcode = word >> 16, word & 0xffff
                        if object_id != 1 or opcode not in (0, 1) or size != 12 or len(wire) < size:
                            raise AssertionError("unexpected input/bind request to fake server")
                        wire = wire[size:]
                elif case == "wrong_peer":
                    if server.connections != 1 or server.received:
                        raise AssertionError("wrong peer got Wayland requests")
                    if b"connected peer/socket identity mismatch" not in run.stderr:
                        raise AssertionError("wrong peer did not reach intended identity gate")
                elif server.connections or server.received:
                    raise AssertionError(f"{case}: rejection opened a connection")
                if run.returncode == 1:
                    output = json.loads(run.stdout)
                    if output["actions_marshaled"] != 0 or output["actions_sync_completed"] != 0 or output["completed_sync"]:
                        raise AssertionError(f"{case}: negative case marshaled input")
                elif run.returncode == 2 and run.stdout:
                    raise AssertionError("parse rejection emitted success-like output")
                results.append({"case": case, "exit": run.returncode, "elapsed_seconds": elapsed,
                                "connections": server.connections, "received_bytes": len(server.received),
                                "input_requests": 0, "stdout": run.stdout.decode(errors="replace"),
                                "stderr": run.stderr.decode(errors="replace")})
        for before in (client_before, test_before, build_before, *source_before):
            if identity(Path(before["path"])) != before:
                raise AssertionError("tested ELF/source/build receipt changed")
    except BaseException as error:
        failure = repr(error)
        raise
    finally:
        try:
            if other.stdin:
                other.stdin.close()
            other.wait(timeout=2)
        finally:
            args.receipt.write_text(json.dumps({"status": "CPU_FAILED" if failure else "FAKE_SERVER_CPU_PASS",
                                               "error": failure, "native": "NOT_RUN",
                                               "real_input": "NOT_RUN", "bindings": bindings,
                                               "cases": results}, indent=2) + "\n")
    print(args.receipt)


if __name__ == "__main__":
    main()
