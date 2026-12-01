#!/usr/bin/python3
"""CPU build only. This tool neither runs a client nor queries a compositor."""
import argparse
import hashlib
import json
import os
from pathlib import Path
import shlex
import signal
import stat
import subprocess
import time

XML_INPUTS = {
    "virtual-pointer": (
        Path.home() / ".cargo/registry/src/index.crates.io-1949cf8c6b5b557f/wayland-protocols-wlr-0.3.12/wlr-protocols/unstable/wlr-virtual-pointer-unstable-v1.xml",
        "3ff6d540be0bc5228195bf072bde42117ea17945a5c2061add5d3cf97d6bb524",
    ),
    "xdg-output": (
        Path("/usr/share/wayland-protocols/unstable/xdg-output/xdg-output-unstable-v1.xml"),
        "363d547c3eefe8959160cac903ff90b311d4b183005557d73640d9df2cfd7f79",
    ),
}


def identity(path):
    path = Path(path)
    data = path.read_bytes()
    return {"path": str(path), "realpath": str(path.resolve(strict=True)),
            "sha256": hashlib.sha256(data).hexdigest(), "size": len(data),
            "mode": oct(stat.S_IMODE(path.stat().st_mode))}


def command(argv, output, records):
    """Bounded diagnostics and owned process group, including compiler/scanner children."""
    index = len(records)
    stdout = output / f"command-{index}.stdout"
    stderr = output / f"command-{index}.stderr"
    started = time.monotonic()
    with stdout.open("xb") as out, stderr.open("xb") as err:
        process = subprocess.Popen(argv, stdin=subprocess.DEVNULL, stdout=out, stderr=err,
                                   start_new_session=True, env={"PATH": "/usr/bin:/bin", "LC_ALL": "C"})
        reason = None
        try:
            while process.poll() is None:
                if time.monotonic() - started > 30:
                    reason = "command deadline"
                    break
                if stdout.stat().st_size + stderr.stat().st_size > 2 * 1024 * 1024:
                    reason = "diagnostic cap"
                    break
                time.sleep(0.01)
        finally:
            if process.poll() is None:
                os.killpg(process.pid, signal.SIGKILL)
            status = process.wait(timeout=2)
    records.append({"argv": argv, "exit": status, "error": reason,
                    "elapsed_seconds": time.monotonic() - started,
                    "stdout": identity(stdout), "stderr": identity(stderr)})
    if reason or status:
        raise RuntimeError(f"build command {index} failed; see preserved logs")
    return stdout.read_text()


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--output", required=True, type=Path, help="new absolute private output directory")
    args = parser.parse_args()
    output = args.output
    if not output.is_absolute() or output.exists():
        parser.error("--output must be a new absolute path")
    output.mkdir(mode=0o700, parents=True)
    source = Path(__file__).resolve().parent
    receipt = {"status": "BUILD_FAILED", "native_run": False, "commands": [], "inputs": []}
    try:
        # Pin generated inputs; generated C/header files remain private build products.
        for tool in ("/usr/bin/cc", "/usr/bin/wayland-scanner", "/usr/bin/pkg-config"):
            receipt["inputs"].append(identity(tool))
        for name in ("client.c", "build.py", "test_cpu.py", "README.md"):
            receipt["inputs"].append(identity(source / name))
        for name in ("wayland-client.h", "wayland-client-core.h", "wayland-client-protocol.h", "wayland-util.h", "wayland-version.h"):
            receipt["inputs"].append(identity(Path("/usr/include") / name))
        for name, (xml, expected) in XML_INPUTS.items():
            item = identity(xml)
            if item["sha256"] != expected:
                raise RuntimeError(f"pinned {name} XML checksum mismatch")
            receipt["inputs"].append(item)
            copied = output / f"{name}.xml"
            copied.write_bytes(xml.read_bytes())
            for mode, suffix in (("client-header", "client.h"), ("private-code", "protocol.c")):
                command(["/usr/bin/wayland-scanner", mode, str(copied), str(output / f"{name}-{suffix}")], output, receipt["commands"])
        flags = shlex.split(command(["/usr/bin/pkg-config", "--cflags", "--libs", "wayland-client"], output, receipt["commands"]))
        libdir = command(["/usr/bin/pkg-config", "--variable=libdir", "wayland-client"], output, receipt["commands"]).strip()
        receipt["inputs"].append(identity(Path(libdir) / "libwayland-client.so"))
        command(["/usr/bin/cc", "-std=c11", "-O2", "-Wall", "-Wextra", "-Werror", "-Wformat=2",
                 "-I", str(output), str(source / "client.c"), str(output / "virtual-pointer-protocol.c"),
                 str(output / "xdg-output-protocol.c"), "-o", str(output / "pointer-client"), *flags], output, receipt["commands"])
        # All source/tool/header/XML inputs must still match their recorded bytes.
        for before in receipt["inputs"]:
            if identity(before["path"]) != before:
                raise RuntimeError("build input changed")
        receipt["outputs"] = [identity(path) for path in sorted(output.iterdir()) if path.is_file() and not path.name.startswith("command-")]
        receipt["status"] = "BUILD_PASS_NATIVE_NOT_RUN"
    finally:
        (output / "build-receipt.json").write_text(json.dumps(receipt, indent=2) + "\n")
    print(output / "build-receipt.json")


if __name__ == "__main__":
    main()
