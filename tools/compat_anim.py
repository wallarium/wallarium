"""Animation placement checks for compat_run: where a scene animates, against where it should.

A still frame hides misplaced or reversed motion (Winter Comfy 2282120494: the
water ripple animated the cabin wall instead of the pond, snow rose). Two pairs
of neighbouring captures are compared:

* the effect pair (t, t+dt, default 10 and 10.5 s): a per-pixel difference map,
  median-filtered so particle dots drop out, gives the animated area (bounding
  box, centre of mass, share of the frame). Each `waterripple`/`godrays` effect
  with a readable mask is projected onto the output (layer rectangle, cover
  fit) and its animated coverage is measured. A ripple whose mask area stays
  static is ANIM-MISMATCH; godrays coverage is reported only (rays extend past
  their source mask by design).
* the particle pair (t, t+pdt, default 0.1 s): moving dots are matched to their
  nearest successor; the median vertical step is compared with the direction
  the scene authors (velocityrandom + movement gravity, Wallpaper Engine Y-up:
  negative Y falls). Opposite motion is ANIM-MISMATCH. Systems whose direction
  is not predictable from the preset alone (turbulence, vortex, attractors,
  control points, children, rotated placement) disable the verdict.

The difference map is saved next to the frames and a coarse grid of it is kept
in the record, so `compat_run.py report --baseline OTHER_RUN` can list scenes
whose animated area moved between runs (r7 -> r8).

Requires Pillow (like frame statistics); without it the check is skipped.
"""
import math
from pathlib import Path
import struct

GRID = (32, 18)                 # coarse diff grid kept per record (columns, rows)
ANALYSIS_WIDTH = 320            # effect analysis resolution (output scaled down)
ANIMATED_LEVEL = 4              # luma diff (0..255) of a median-filtered pixel that counts as animated
RIPPLE_MIN_COVERAGE = 0.05      # share of a ripple mask that must animate
MASK_LEVEL = 0.15               # mask red (0..1) inside the effect area
MAX_TEX_BYTES = 64 * 1024 * 1024
MAX_DOT_PIXELS = 200_000        # changed high-pass pixels; above it the scene is not dot-like
DOT_MAX_AREA = 400
MATCH_RADIUS = 24.0             # output pixels per particle step (at 1280 wide, dt 0.1 s)
MIN_MATCHES = 20
MIN_STEP = 0.75                 # |median dy| in output pixels that counts as motion
MIN_AGREEMENT = 0.6
UNPREDICTABLE_OPERATORS = {'turbulence', 'vortex', 'vortex_v2', 'controlpointattract',
                           'controlpointforce', 'boids', 'reducemovementnearcontrolpoint'}


# ---------------------------------------------------------------- TEX masks

def lz4_block(data, size):
    """Decode one LZ4 block of known decompressed `size` (bounded, pure Python)."""
    out = bytearray()
    pos, end = 0, len(data)
    while pos < end:
        token = data[pos]
        pos += 1
        length = token >> 4
        if length == 15:
            while True:
                if pos >= end:
                    raise ValueError('truncated lz4 literal length')
                extra = data[pos]
                pos += 1
                length += extra
                if extra != 255:
                    break
        if pos + length > end or len(out) + length > size:
            raise ValueError('lz4 literal outside bounds')
        out += data[pos:pos + length]
        pos += length
        if pos >= end:
            break
        if pos + 2 > end:
            raise ValueError('truncated lz4 offset')
        offset = data[pos] | data[pos + 1] << 8
        pos += 2
        if offset == 0 or offset > len(out):
            raise ValueError('bad lz4 offset')
        length = token & 15
        if length == 15:
            while True:
                if pos >= end:
                    raise ValueError('truncated lz4 match length')
                extra = data[pos]
                pos += 1
                length += extra
                if extra != 255:
                    break
        length += 4
        if len(out) + length > size:
            raise ValueError('lz4 match outside bounds')
        start = len(out) - offset
        if length <= offset:
            out += out[start:start + length]
        else:
            pattern = bytes(out[start:])
            out += (pattern * (length // offset + 1))[:length]
    if len(out) != size:
        raise ValueError('lz4 size mismatch')
    return bytes(out)


def decode_tex_mask(data):
    """First mip of a TEX as a PIL 'L' red-channel image cropped to the authored extent.

    Supports raw RGBA8/RG88/R8 (optionally LZ4) and embedded PNG/JPEG; returns
    None for block-compressed or unknown layouts (the check is then skipped).
    """
    from PIL import Image
    import io
    if len(data) > MAX_TEX_BYTES or not data.startswith(b'TEXV0005\0TEXI0001\0'):
        return None
    pos = 18
    fmt, _flags, tex_w, tex_h, img_w, img_h, _ = struct.unpack_from('<7I', data, pos)
    pos += 28
    container = data[pos:pos + 9]
    pos += 9
    if container not in (b'TEXB0001\0', b'TEXB0002\0', b'TEXB0003\0', b'TEXB0004\0'):
        return None
    images = struct.unpack_from('<I', data, pos)[0]
    pos += 4
    embedded = 0xFFFFFFFF
    if container in (b'TEXB0003\0', b'TEXB0004\0'):
        embedded = struct.unpack_from('<I', data, pos)[0]
        pos += 4
    if container == b'TEXB0004\0':
        pos += 4
    if images < 1:
        return None
    mips = struct.unpack_from('<I', data, pos)[0]
    pos += 4
    if mips < 1:
        return None
    width, height = struct.unpack_from('<II', data, pos)
    pos += 8
    if container == b'TEXB0001\0':
        compressed, raw_size = 0, None
    else:
        compressed, raw_size = struct.unpack_from('<II', data, pos)
        pos += 8
    length = struct.unpack_from('<I', data, pos)[0]
    pos += 4
    payload = data[pos:pos + length]
    if len(payload) != length or width * height > 16384 * 16384:
        return None
    if compressed:
        payload = lz4_block(payload, raw_size)
    if embedded != 0xFFFFFFFF:
        image = Image.open(io.BytesIO(payload))
        image.load()
        red = image.convert('RGBA').getchannel('R')
    else:
        channels = {0: 4, 8: 2, 9: 1}.get(fmt)
        if channels is None or len(payload) < width * height * channels:
            return None
        if channels == 4:
            red = Image.frombytes('RGBA', (width, height), payload[:width * height * 4]).getchannel('R')
        elif channels == 2:
            red = Image.frombytes('LA', (width, height), payload[:width * height * 2]).getchannel('L')
        else:
            red = Image.frombytes('L', (width, height), payload[:width * height])
    if 0 < img_w <= red.width and 0 < img_h <= red.height and (img_w, img_h) != red.size:
        red = red.crop((0, 0, img_w, img_h))
    return red


# ---------------------------------------------------------------- scene geometry

def vec(value, default):
    if isinstance(value, dict):
        value = value.get('value')
    if isinstance(value, str):
        try:
            parts = [float(v) for v in value.split()]
        except ValueError:
            return list(default)
    elif isinstance(value, (list, tuple)):
        parts = [float(v) for v in value if isinstance(v, (int, float))]
    elif isinstance(value, (int, float)):
        parts = [float(value)]
    else:
        return list(default)
    return (parts + list(default)[len(parts):])[:len(default)]


def scene_size(scene):
    general = scene.get('general') if isinstance(scene.get('general'), dict) else {}
    ortho = general.get('orthogonalprojection')
    if isinstance(ortho, dict) and ortho.get('width') and ortho.get('height'):
        return float(ortho['width']), float(ortho['height'])
    return None


def cover(scene_wh, out_wh):
    """Scene-to-output mapping (scale, offset x, offset y) of the centred fill."""
    scale = max(out_wh[0] / scene_wh[0], out_wh[1] / scene_wh[1])
    return scale, (out_wh[0] - scene_wh[0] * scale) / 2, (out_wh[1] - scene_wh[1] * scale) / 2


def layer_rect(obj, scene_wh):
    """Output-independent raster rectangle (left, top, width, height; top-down) of an image layer."""
    origin = vec(obj.get('origin'), [scene_wh[0] / 2, scene_wh[1] / 2, 0])
    size = vec(obj.get('size'), [0, 0])
    scale = vec(obj.get('scale'), [1, 1, 1])
    angles = vec(obj.get('angles'), [0, 0, 0])
    if size[0] <= 0 or size[1] <= 0 or abs(angles[2]) > 1e-3:
        return None
    width, height = size[0] * abs(scale[0]), size[1] * abs(scale[1])
    return origin[0] - width / 2, (scene_wh[1] - origin[1]) - height / 2, width, height


def effect_masks(files, scene):
    """[{'effect', 'object', 'rect', 'mask'}] for visible ripple/godrays effects with a mask."""
    found = []
    wh = scene_size(scene)
    if wh is None:
        return found
    for obj in scene.get('objects', []) or []:
        if not isinstance(obj, dict) or 'image' not in obj:
            continue
        visible = obj.get('visible', True)
        if isinstance(visible, dict):
            visible = visible.get('value', True)
        if visible is False:
            continue
        for effect in obj.get('effects', []) or []:
            if not isinstance(effect, dict):
                continue
            name = {'effects/waterripple/effect.json': 'waterripple',
                    'effects/godrays/effect.json': 'godrays'}.get(effect.get('file'))
            if not name or effect.get('visible') is False:
                continue
            passes = effect.get('passes') or []
            textures = (passes[0].get('textures') if passes and isinstance(passes[0], dict) else None) or []
            mask_name = textures[1] if len(textures) > 1 and isinstance(textures[1], str) else None
            model = files.json(obj['image']) if isinstance(obj.get('image'), str) else None
            fullscreen = isinstance(model, dict) and bool(model.get('fullscreen'))
            rect = (0.0, 0.0, wh[0], wh[1]) if fullscreen else layer_rect(obj, wh)
            if not mask_name or rect is None:
                continue
            raw = files.read(f'materials/{mask_name}.tex')
            try:
                mask = decode_tex_mask(raw) if raw else None
            except (ValueError, struct.error, OSError):
                mask = None
            if mask is not None:
                found.append({'effect': name, 'object': obj.get('id'), 'rect': rect, 'mask': mask})
    return found


def particle_expectation(files, scene):
    """Expected screen vertical direction of particle motion: +1 down, -1 up, 0 unknown.

    Returns (direction, notes). Wallpaper Engine scenes are Y-up: an authored
    negative Y velocity or gravity moves down the raster.
    """
    directions, notes = set(), []
    for obj in scene.get('objects', []) or []:
        if not isinstance(obj, dict) or 'particle' not in obj:
            continue
        visible = obj.get('visible', True)
        if isinstance(visible, dict):
            visible = visible.get('value', True)
        if visible is False:
            continue
        system = files.json(obj['particle']) if isinstance(obj.get('particle'), str) else None
        if not isinstance(system, dict):
            return 0, ['particle preset unreadable']
        name = obj.get('name') or obj.get('particle')
        operators = {str(op.get('name')) for op in system.get('operator', []) or [] if isinstance(op, dict)}
        if operators & UNPREDICTABLE_OPERATORS or system.get('children') or system.get('controlpoint'):
            return 0, [f'{name}: direction not predictable from preset']
        velocity = [0.0, 0.0]
        for init in system.get('initializer', []) or []:
            if isinstance(init, dict) and init.get('name') == 'velocityrandom':
                low = vec(init.get('min'), [0, 0, 0])
                high = vec(init.get('max'), [0, 0, 0])
                velocity = [(low[0] + high[0]) / 2, (low[1] + high[1]) / 2]
        gravity = [0.0, 0.0]
        lifetime = 1.0
        for init in system.get('initializer', []) or []:
            if isinstance(init, dict) and init.get('name') == 'lifetimerandom':
                lifetime = (float(init.get('min', 1)) + float(init.get('max', 1))) / 2
        for op in system.get('operator', []) or []:
            if isinstance(op, dict) and op.get('name') == 'movement':
                gravity = vec(op.get('gravity'), [0, 0, 0])[:2]
        vy = velocity[1] + gravity[1] * lifetime / 2
        vx = velocity[0] + gravity[0] * lifetime / 2
        if math.hypot(vx, vy) < 15:
            notes.append(f'{name}: slow')
            continue
        if abs(vec(obj.get('angles'), [0, 0, 0])[2]) > 0.35:
            return 0, [f'{name}: rotated placement']
        if abs(vy) < 2 * abs(vx):
            notes.append(f'{name}: mostly horizontal')
            if math.hypot(vx, vy) >= 15:
                directions.add(0)
            continue
        directions.add(1 if vy < 0 else -1)
        notes.append(f"{name}: {'down' if vy < 0 else 'up'} ({vy:.0f}/s)")
    if len(directions) == 1 and 0 not in directions:
        return directions.pop(), notes
    return 0, notes


# ---------------------------------------------------------------- frame analysis

def animated_map(frame_a, frame_b):
    """Median-filtered luma difference of two equal-size frames (PIL 'L')."""
    from PIL import Image, ImageChops, ImageFilter
    with Image.open(frame_a) as a, Image.open(frame_b) as b:
        if a.size != b.size:
            return None
        diff = ImageChops.difference(a.convert('L'), b.convert('L'))
    return diff.filter(ImageFilter.MedianFilter(7))


def region_stats(binary):
    """Bounding box, centre of mass and share of nonzero pixels of a PIL '1'/'L' image."""
    box = binary.getbbox()
    if box is None:
        return None
    width, height = binary.size
    data = binary.load()
    total = sx = sy = 0
    for y in range(box[1], box[3]):
        for x in range(box[0], box[2]):
            if data[x, y]:
                total += 1
                sx += x
                sy += y
    return {'bbox': [round(box[0] / width, 3), round(box[1] / height, 3),
                     round(box[2] / width, 3), round(box[3] / height, 3)],
            'centroid': [round((sx / total + 0.5) / width, 3), round((sy / total + 0.5) / height, 3)],
            'share': round(total / (width * height), 4)}


def grid(diff):
    from PIL import Image
    small = diff.resize(GRID, Image.Resampling.BOX)
    return list(small.tobytes())


def mask_on_output(entry, scene_wh, out_wh):
    """The effect mask placed on the analysis raster (PIL 'L', 0..255)."""
    from PIL import Image
    scale, ox, oy = cover(scene_wh, out_wh)
    canvas = Image.new('L', out_wh, 0)
    left, top, width, height = entry['rect']
    box = (round(left * scale + ox), round(top * scale + oy),
           round((left + width) * scale + ox), round((top + height) * scale + oy))
    size = (box[2] - box[0], box[3] - box[1])
    if size[0] <= 0 or size[1] <= 0:
        return None
    canvas.paste(entry['mask'].resize(size, Image.Resampling.BILINEAR), box[:2])
    return canvas


def effect_report(diff, masks, scene_wh):
    """Animated area and per-effect mask coverage on the analysis raster."""
    from PIL import Image
    height = max(1, round(diff.height * ANALYSIS_WIDTH / diff.width))
    small = diff.resize((ANALYSIS_WIDTH, height), Image.Resampling.BOX)
    animated = small.point(lambda v: 255 if v >= ANIMATED_LEVEL else 0)
    report = {'area': region_stats(animated), 'effects': [], 'mismatch': []}
    animated_data = animated.load()
    for entry in masks:
        placed = mask_on_output(entry, scene_wh, small.size)
        if placed is None:
            continue
        inside = placed.point(lambda v: 255 if v >= MASK_LEVEL * 255 else 0)
        stats = region_stats(inside)
        if stats is None:
            continue
        data = inside.load()
        cells = moving = 0
        for y in range(inside.height):
            for x in range(inside.width):
                if data[x, y]:
                    cells += 1
                    moving += animated_data[x, y] > 0
        coverage = round(moving / cells, 3)
        item = {'effect': entry['effect'], 'object': entry['object'], 'mask_bbox': stats['bbox'],
                'mask_centroid': stats['centroid'], 'coverage': coverage}
        report['effects'].append(item)
        if entry['effect'] == 'waterripple' and coverage < RIPPLE_MIN_COVERAGE:
            report['mismatch'].append(
                f"waterripple #{entry['object']}: mask area static (coverage {coverage:.2f}, "
                f"mask centre y {stats['centroid'][1]:.2f}, animation centre y "
                f"{(report['area'] or {}).get('centroid', [0, 0])[1]:.2f})")
    return report


def moving_dots(frame_a, frame_b):
    """Centroids of small bright features in each frame that changed between them."""
    from PIL import Image, ImageChops, ImageFilter
    with Image.open(frame_a) as a, Image.open(frame_b) as b:
        la, lb = a.convert('L'), b.convert('L')
    if la.size != lb.size:
        return None
    changed = ImageChops.difference(la, lb).point(lambda v: 255 if v > 12 else 0)
    changed = changed.filter(ImageFilter.MaxFilter(3))
    result = []
    for image in (la, lb):
        high = ImageChops.subtract(image, image.filter(ImageFilter.BoxBlur(4)))
        dots = ImageChops.multiply(high.point(lambda v: 255 if v > 20 else 0), changed)
        width = dots.width
        on = [i for i, v in enumerate(dots.tobytes()) if v]
        if len(on) > MAX_DOT_PIXELS:
            return None
        result.append(blob_centroids(on, width))
    return result


def blob_centroids(on, width):
    """Centroids (x, y) of 8-connected components of pixel indices `on`."""
    parent = {i: i for i in on}

    def find(i):
        while parent[i] != i:
            parent[i] = parent[parent[i]]
            i = parent[i]
        return i

    for i in on:
        x = i % width
        for j in (i - 1 if x else None, i - width, i - width - 1 if x else None,
                  i - width + 1 if x + 1 < width else None):
            if j is not None and j in parent:
                ri, rj = find(i), find(j)
                if ri != rj:
                    parent[ri] = rj
    blobs = {}
    for i in on:
        root = find(i)
        count, sx, sy = blobs.get(root, (0, 0, 0))
        blobs[root] = (count + 1, sx + i % width, sy + i // width)
    return [(sx / n, sy / n) for n, sx, sy in blobs.values() if n <= DOT_MAX_AREA]


def particle_motion(points_a, points_b, radius):
    """Median step (dx, dy) of nearest-successor matches; None without enough matches."""
    cell = radius
    buckets = {}
    for x, y in points_b:
        buckets.setdefault((int(x // cell), int(y // cell)), []).append((x, y))
    steps = []
    for x, y in points_a:
        best = None
        cx, cy = int(x // cell), int(y // cell)
        for gx in (cx - 1, cx, cx + 1):
            for gy in (cy - 1, cy, cy + 1):
                for bx, by in buckets.get((gx, gy), ()):
                    d = (bx - x) ** 2 + (by - y) ** 2
                    if 0.25 < d <= radius * radius and (best is None or d < best[0]):
                        best = (d, bx - x, by - y)
        if best:
            steps.append(best[1:])
    if len(steps) < MIN_MATCHES:
        return None
    dxs = sorted(s[0] for s in steps)
    dys = sorted(s[1] for s in steps)
    median_dy = dys[len(dys) // 2]
    down = sum(1 for d in dys if d > 0) / len(dys)
    return {'matches': len(steps), 'median_dx': round(dxs[len(dxs) // 2], 2),
            'median_dy': round(median_dy, 2), 'down_share': round(down, 2)}


def particle_verdict(expected, motion):
    """Mismatch text when measured vertical motion clearly opposes the authored one."""
    if not expected or not motion or abs(motion['median_dy']) < MIN_STEP:
        return None
    measured = 1 if motion['median_dy'] > 0 else -1
    agreement = motion['down_share'] if measured > 0 else 1 - motion['down_share']
    if measured != expected and agreement >= MIN_AGREEMENT:
        word = {1: 'down', -1: 'up'}
        return (f"particles move {word[measured]} (median dy {motion['median_dy']:+.1f}px, "
                f"{motion['matches']} dots), scene authors {word[expected]}")
    return None


def analyse(files, scene, effect_pair, particle_pair, diff_path, out_size):
    """Full animation record for one scene; `*_pair` are (frame_a, frame_b) paths or None."""
    record = {}
    wh = scene_size(scene) if isinstance(scene, dict) else None
    mismatch = []
    if effect_pair:
        diff = animated_map(*effect_pair)
        if diff is not None:
            diff.point(lambda v: min(255, v * 8)).save(diff_path)
            record['diff_map'] = Path(diff_path).name
            record['diff_grid'] = grid(diff)
            masks = effect_masks(files, scene) if wh else []
            report = effect_report(diff, masks, wh) if wh else {'area': None, 'effects': [], 'mismatch': []}
            record['area'] = report['area']
            record['effects'] = report['effects']
            mismatch += report['mismatch']
    if particle_pair and isinstance(scene, dict):
        expected, notes = particle_expectation(files, scene)
        record['particles_expected'] = {1: 'down', -1: 'up', 0: None}[expected]
        record['particle_notes'] = notes[:8]
        dots = moving_dots(*particle_pair)
        if dots:
            radius = MATCH_RADIUS * out_size[0] / 1280
            motion = particle_motion(dots[0], dots[1], radius)
            record['particle_motion'] = motion
            verdict = particle_verdict(expected, motion)
            if verdict:
                mismatch.append(verdict)
    record['mismatch'] = mismatch
    return record


def baseline_shift(current, baseline):
    """Mean absolute grid change and centroid shift between two runs' records of one scene."""
    a, b = current.get('diff_grid'), baseline.get('diff_grid')
    if not a or not b or len(a) != len(b):
        return None
    change = sum(abs(x - y) for x, y in zip(a, b)) / len(a)
    ca = ((current.get('area') or {}).get('centroid'))
    cb = ((baseline.get('area') or {}).get('centroid'))
    shift = round(math.hypot(ca[0] - cb[0], ca[1] - cb[1]), 3) if ca and cb else None
    return {'grid_change': round(change, 2), 'centroid_shift': shift}
