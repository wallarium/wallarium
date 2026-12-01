#!/usr/bin/env python3
"""Create a first-party scene fixture, verifying external shader identities before use."""
import argparse
import json
import math
import os
from pathlib import Path
import struct
import stat
import wave

MAX_PACKAGE = 256 << 20
MAX_ASSET = 64 << 20
SHADER_HASHES = {
    "shaders/effects/pulse.vert": 0x5E61BA3A38C31FB5,
    "shaders/effects/pulse.frag": 0x80934515DFD86A1D,
    "shaders/common_blending.h": 0xAEBB3AD5D452CB7B,
}


def bounded_file(path, limit):
    descriptor = os.open(path, os.O_RDONLY | os.O_CLOEXEC | os.O_NONBLOCK | os.O_NOFOLLOW)
    with os.fdopen(descriptor, "rb") as stream:
        metadata = os.fstat(stream.fileno())
        if not stat.S_ISREG(metadata.st_mode) or metadata.st_size > limit:
            raise ValueError("input is not a regular file within byte budget")
        data = stream.read(limit + 1)
    if len(data) > limit:
        raise ValueError("input grew beyond byte budget")
    return data


def package_entries(path):
    data = bounded_file(path, MAX_PACKAGE)
    position = 0

    def integer():
        nonlocal position
        if position + 4 > len(data):
            raise ValueError("truncated package integer")
        value = struct.unpack_from("<I", data, position)[0]
        position += 4
        return value

    def string():
        nonlocal position
        length = integer()
        if length > 1024 or position + length > len(data):
            raise ValueError("invalid bounded package string")
        value = data[position:position + length].decode("utf-8")
        position += length
        return value

    if string() != "PKGV0013":
        raise ValueError("fixture shader source expects the verified PKGV0013 table")
    count = integer()
    if count > 16384:
        raise ValueError("package entry count exceeds budget")
    entries = {}
    for _ in range(count):
        name, offset, length = string(), integer(), integer()
        if name in entries or not name or "\\" in name or "\0" in name or any(p in ("", ".", "..") for p in name.split("/")):
            raise ValueError("invalid or duplicate package asset name")
        if length > MAX_ASSET:
            raise ValueError("package entry exceeds asset budget")
        entries[name] = (offset, length)
    base = position
    for name, (offset, length) in entries.items():
        if base + offset + length > len(data):
            raise ValueError("package entry outside payload")
    return {name: data[base + offset:base + offset + length]
            for name, (offset, length) in entries.items() if name in SHADER_HASHES}


def fingerprint(data):
    result = 0xCBF29CE484222325
    for byte in data.replace(b"\r\n", b"\n"):
        result = ((result ^ byte) * 0x100000001B3) & ((1 << 64) - 1)
    return result


def texture(width, height, pixels):
    if len(pixels) != width * height * 4:
        raise ValueError("incorrect first-party texture size")
    return (b"TEXV0005\0TEXI0001\0" + struct.pack("<7I", 0, 2, width, height, width, height, 0)
            + b"TEXB0002\0" + struct.pack("<7I", 1, 1, width, height, 0, 0, len(pixels)) + pixels)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--shader-project", required=True, type=Path)
    parser.add_argument("--shared-assets", required=True, type=Path)
    parser.add_argument("--output", required=True, type=Path)
    args = parser.parse_args()
    repository = Path(__file__).resolve().parents[2]
    output = args.output.resolve()
    if not output.is_relative_to(repository / "artifacts"):
        parser.error("generated external shaders must stay inside ignored repository artifacts/")
    if output.exists():
        parser.error("output must not already exist")
    entries = package_entries(args.shader_project / "scene.pkg")
    verified = {}
    for name, expected in SHADER_HASHES.items():
        loose = args.shader_project / name
        if loose.is_file():
            data = bounded_file(loose, MAX_ASSET)
        elif name in entries:
            data = entries[name]
        else:
            data = bounded_file(args.shared_assets / name, MAX_ASSET)
        if fingerprint(data) != expected:
            raise ValueError(f"unimplemented external shader identity: {name}")
        verified[name] = data
    output.mkdir(parents=True)

    def write(name, data):
        destination = output / name
        destination.parent.mkdir(parents=True, exist_ok=True)
        with destination.open("xb") as stream:
            stream.write(data)

    for name, data in verified.items():
        write(name, data)
    fixture = Path(__file__).resolve().parent
    for name in ("project.json", "scene.json"):
        write(name, bounded_file(fixture / name, 4 << 20))
    for extension in ("vert", "frag"):
        write(f"shaders/genericimage2.{extension}", bounded_file(repository / f"crates/wlr-content/tests/fixtures/genericimage2.{extension}", 4 << 20))
    for name, value in {
        "models/panel.json": {"material": "materials/panel.json"},
        "materials/panel.json": {"passes": [{"shader": "genericimage2", "blending": "normal", "textures": ["fixture/panel"]}]},
        "effects/pulse/effect.json": {"passes": [{"material": "materials/effects/pulse.json"}]},
        "materials/effects/pulse.json": {"passes": [{"shader": "effects/pulse", "blending": "normal", "depthtest": "disabled", "depthwrite": "disabled", "cullmode": "nocull"}]},
    }.items():
        write(name, json.dumps(value).encode())
    write("materials/fixture/panel.tex", texture(64, 32, bytes([64, 32, 16, 255]) * (64 * 32)))
    mask = bytes(channel for _y in range(32) for x in range(64) for channel in ([255, 0, 0, 255] if x < 32 else [0, 0, 0, 255]))
    write("materials/fixture/mask.tex", texture(64, 32, mask))
    for name, channel, frequency, begin, end in [("left", 0, 187.5, 0.2, 0.6), ("right", 1, 3000, 0.7, 1.1)]:
        destination = output / f"sounds/{name}.wav"
        destination.parent.mkdir(exist_ok=True)
        pcm = bytearray()
        for frame in range(57600):
            t = frame / 48000
            value = round(0.2 * 32767 * math.sin(2 * math.pi * frequency * t)) if begin <= t < end else 0
            pcm.extend(struct.pack("<hh", value if channel == 0 else 0, value if channel == 1 else 0))
        with wave.open(str(destination), "wb") as stream:
            stream.setparams((2, 2, 48000, 0, "NONE", "not compressed"))
            stream.writeframes(pcm)
    print(f"generated first-party scene fixture with three verified external shader sources: {output}")


if __name__ == "__main__":
    main()
