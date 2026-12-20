"""Synthetic ELF64 executables for packaging tests: a header, one PT_LOAD over the whole file and a
PT_DYNAMIC whose DT_NEEDED names come from a string table, as `readelf -d` reads them."""

import struct

PT_LOAD, PT_DYNAMIC = 1, 2
DT_NULL, DT_NEEDED, DT_STRTAB, DT_STRSZ = 0, 1, 5, 10
# Virtual address of file offset 0, so the loader view and the file view differ.
BASE = 0x400000


def elf_with_needed(needed=(), machine=62, payload=b""):
    """A little-endian x86_64 (by default) ELF64 executable needing the libraries in `needed`."""
    strtab = b"\0"
    offsets = []
    for name in needed:
        offsets.append(len(strtab))
        strtab += name.encode() + b"\0"
    header_size, entry_size, count = 64, 56, 2
    strtab_at = header_size + entry_size * count
    dynamic_at = strtab_at + len(strtab)
    dynamic = b"".join(struct.pack("<qQ", DT_NEEDED, offset) for offset in offsets)
    dynamic += struct.pack("<qQ", DT_STRTAB, BASE + strtab_at) + struct.pack("<qQ", DT_STRSZ, len(strtab))
    dynamic += struct.pack("<qQ", DT_NULL, 0)
    size = dynamic_at + len(dynamic) + len(payload)
    header = b"\x7fELF" + bytes([2, 1, 1]) + bytes(9)
    header += struct.pack("<HHIQQQIHHHHHH", 2, machine, 1, BASE, header_size, 0, 0, header_size,
                          entry_size, count, 64, 0, 0)
    load = struct.pack("<IIQQQQQQ", PT_LOAD, 5, 0, BASE, BASE, size, size, 0x1000)
    dyn = struct.pack("<IIQQQQQQ", PT_DYNAMIC, 6, dynamic_at, BASE + dynamic_at, BASE + dynamic_at,
                      len(dynamic), len(dynamic), 8)
    return header + load + dyn + strtab + dynamic + payload
