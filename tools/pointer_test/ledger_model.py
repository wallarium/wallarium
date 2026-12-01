"""Independent literal screenshot ledger and last-observed geometry controls; no I/O."""
import math

MAX_RGBA = 64 * 1024 * 1024
CELL = 4
COLUMNS = 64
ROWS = 48
WORDS = COLUMNS * ROWS // 16
BACKGROUND = bytes((19, 79, 157, 255))


def finite(value):
    return type(value) in (int, float) and math.isfinite(value)


def content_geometry(window, output, pid):
    """This first native recipe admits only full-output, scale1 content, not guessed decorations."""
    logical = output.get("logical") or {}
    if (window.get("pid") != pid or not finite(logical.get("scale")) or logical.get("scale") != 1.0 or
            (logical.get("x"), logical.get("y")) != (0, 0)):
        raise ValueError("owned scale1 origin0 output/window required")
    size = logical.get("width"), logical.get("height")
    if any(type(n) is not int or not 384 <= n <= 16384 for n in size):
        raise ValueError("logical output extent outside recipe")
    layout = window["layout"]
    tile, offset = layout["tile_pos_in_workspace_view"], layout["window_offset_in_tile"]
    actual = layout["window_size"]
    if (len(tile) != 2 or len(offset) != 2 or len(actual) != 2 or
            not all(finite(n) for n in (*tile, *offset, *actual)) or
            tuple(tile[i] + offset[i] for i in range(2)) != (0, 0) or tuple(actual) != size):
        raise ValueError("actual content is not exactly full logical output")
    return size


def decode(rgba, size):
    width, height = size
    if (type(width) is not int or type(height) is not int or width < 256 or height < 192 or
            width * height * 4 > MAX_RGBA or len(rgba) != width * height * 4):
        raise ValueError("RGBA extent/byte bound mismatch")
    words = [0] * WORDS
    for bit in range(COLUMNS * ROWS):
        x, y = bit % COLUMNS * CELL, bit // COLUMNS * CELL
        pixel = rgba[(y * width + x) * 4:(y * width + x) * 4 + 4]
        if pixel not in (b"\0\0\0\xff", b"\xff\xff\xff\xff"):
            raise ValueError("nonliteral/fault ledger cell")
        row = pixel * CELL
        for dy in range(CELL):
            at = ((y + dy) * width + x) * 4
            if rgba[at:at + CELL * 4] != row:
                raise ValueError("partial/interpolated ledger cell")
        words[bit // 16] |= (pixel[0] == 255) << (15 - bit % 16)
    magic, version, total, count, domw, domh, dpr, scroll = words[:8]
    if (magic != 0x5054 or version != 1 or count != min(total, 16) or total > 64 or
            (domw, domh) != size or dpr != 120 or scroll != 0):
        raise ValueError("ledger envelope, geometry or fault mismatch")
    end = 8 + count * 11
    if any(words[end:]):
        raise ValueError("nonzero unused ledger words")
    events = [words[8 + i * 11:8 + (i + 1) * 11] for i in range(count)]
    for row in events:
        if row[0] not in (1, 2, 3, 4, 5) or row[1] not in (0, 1, 2, 3) or row[2] != 1 or row[9] != 1:
            raise ValueError("untrusted/unsupported native DOM record")
    # Verify the full surface, not just cell-center samples. No cursor/decorations exclusion by mask.
    for y in range(height):
        at = y * width * 4
        start = 256 if y < 192 else 0
        if rgba[at + start * 4:at + width * 4] != BACKGROUND * (width - start):
            raise ValueError("nonliteral surface pixels outside ledger")
    return {"total": total, "events": events, "size": list(size), "dpr120": dpr, "scroll": scroll}


def suffix(before, after):
    if before["size"] != after["size"] or after["total"] < before["total"] or after["total"] > 16:
        raise ValueError("ledger changed context or lost bounded prefix")
    if any(len(row["events"]) != min(row["total"], 16) for row in (before, after)):
        raise ValueError("truncated native event ledger")
    if after["events"][:len(before["events"])] != before["events"]:
        raise ValueError("prior native ledger prefix changed")
    return after["events"][len(before["events"]):]


def click(before, after):
    rows = suffix(before, after)
    expected = [[kind, 1, 1, 32, 48, 32, 48, 16, 16, 1, buttons]
                for kind, buttons in ((1, 0), (2, 1), (3, 0), (4, 0))]
    if rows != expected:
        raise ValueError("trusted move/down/up/click coordinates/buttons/order mismatch")
    return rows


def no_click_edges(before, after):
    rows = suffix(before, after)
    leave = [5, 0, 1, 32, 48, 32, 48, 32, 48, 1, 0]
    enter_move = [1, 1, 1, 32, 48, 32, 48, 16, 16, 1, 0]
    if rows not in ([], [leave], [enter_move], [leave, enter_move]):
        raise ValueError("occluded background received a button/click edge")
    return rows  # Retained explicitly as map/unmap hover observations, never silently discarded.
