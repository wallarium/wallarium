"""Synthetic ELF64 executables for packaging tests: a header, one PT_LOAD over the whole file and a
PT_DYNAMIC whose DT_NEEDED names and required symbol versions come from a string table, as
`readelf -dV` reads them."""

import struct

PT_LOAD, PT_DYNAMIC = 1, 2
DT_NULL, DT_NEEDED, DT_STRTAB, DT_STRSZ, DT_VERNEED, DT_VERNEEDNUM = 0, 1, 5, 10, 0x6FFFFFFE, 0x6FFFFFFF
# Virtual address of file offset 0, so the loader view and the file view differ.
BASE = 0x400000


def elf_with_needed(needed=(), machine=62, payload=b"", versions=None):
    """A little-endian x86_64 (by default) ELF64 executable needing the libraries in `needed` and, of
    each library in `versions`, the symbol versions listed there."""
    versions = versions or {}
    strtab = b"\0"

    def string(text):
        nonlocal strtab
        strtab += text.encode() + b"\0"
        return len(strtab) - len(text) - 1

    offsets = [string(name) for name in needed]
    verneed = b""
    for index, (library, names) in enumerate(versions.items()):
        last = index == len(versions) - 1
        verneed += struct.pack("<HHIII", 1, len(names), string(library), 16, 0 if last else 16 * (len(names) + 1))
        for position, name in enumerate(names):
            verneed += struct.pack("<IHHII", 0, 0, 2, string(name), 0 if position == len(names) - 1 else 16)
    header_size, entry_size, count = 64, 56, 2
    strtab_at = header_size + entry_size * count
    verneed_at = strtab_at + len(strtab)
    dynamic_at = verneed_at + len(verneed)
    dynamic = b"".join(struct.pack("<qQ", DT_NEEDED, offset) for offset in offsets)
    dynamic += struct.pack("<qQ", DT_STRTAB, BASE + strtab_at) + struct.pack("<qQ", DT_STRSZ, len(strtab))
    if versions:
        dynamic += struct.pack("<qQ", DT_VERNEED, BASE + verneed_at)
        dynamic += struct.pack("<qQ", DT_VERNEEDNUM, len(versions))
    dynamic += struct.pack("<qQ", DT_NULL, 0)
    size = dynamic_at + len(dynamic) + len(payload)
    header = b"\x7fELF" + bytes([2, 1, 1]) + bytes(9)
    header += struct.pack("<HHIQQQIHHHHHH", 2, machine, 1, BASE, header_size, 0, 0, header_size,
                          entry_size, count, 64, 0, 0)
    load = struct.pack("<IIQQQQQQ", PT_LOAD, 5, 0, BASE, BASE, size, size, 0x1000)
    dyn = struct.pack("<IIQQQQQQ", PT_DYNAMIC, 6, dynamic_at, BASE + dynamic_at, BASE + dynamic_at,
                      len(dynamic), len(dynamic), 8)
    return header + load + dyn + strtab + verneed + dynamic + payload
