#!/usr/bin/env python3
"""Compatibility run over a local Wallpaper Engine Workshop library.

For every project: read project.json, collect static features (scene objects,
effects, particles, scripts; video codec; web runtime hints), run
`wallarium inspect` and offscreen `capture` with a timeout and a memory
limit, compute simple frame statistics and assign an automatic class.
Never presents to a monitor and never touches the installed service.

    /usr/bin/python3 tools/compat_run.py run --out artifacts/compatibility-YYYY-MM-DD
    /usr/bin/python3 tools/compat_run.py report --out artifacts/compatibility-YYYY-MM-DD \
        [--review artifacts/compatibility-YYYY-MM-DD/review.json]

Scenes and Web are captured on a timeline (default 0,2.5,10,30 s; `--timeline off`
keeps 0 and 2.5 for Scene, 0 for Web; Web time is wall-clock settle after the first
authored paint) and suspicious dynamics are flagged: a frame turned uniform, strong
luma drift, or static frames despite animation hints; `report` lists them.

Scenes are also checked for misplaced or reversed animation (compat_anim.py):
neighbouring captures at --anim-time (+--anim-dt for effects, +--anim-particle-dt for
particles) give a difference map, saved as frames/<id>_anim_diff.png; a water ripple
whose mask area stays static or particles moving against the authored direction are
class ANIM-MISMATCH. `report --baseline OTHER_OUT` lists scenes whose animated area
changed against another run.

`run` resumes: projects already present in results.jsonl are skipped unless --force.
Before each project it waits while the pause flag file exists.

`--total-timeout` (default 3600 s; a full run takes ~15 min) bounds the whole run,
pause waits included. When it expires, or on SIGTERM/SIGINT, the current
inspect/capture child is terminated (SIGTERM, SIGKILL after 10 s) through its
pidfd and its own process group, the unfinished project is not recorded,
run-status.json is written with complete=false, `report` marks the table as
incomplete, and `run` exits with code 3. A finished run writes complete=true.
"""
import argparse
from collections import Counter
import json
import os
from pathlib import Path
import re
import shutil
import signal
import struct
import subprocess
import sys
import time

ROOT = Path(__file__).resolve().parents[1]
HOME = Path.home()
DEFAULT_WORKSHOP = HOME / '.local/share/Steam/steamapps/workshop/content/431960'
DEFAULT_ASSETS = HOME / '.local/share/Steam/steamapps/common/wallpaper_engine/assets'
DEFAULT_CEF = HOME / '.local/share/wallarium/runtime/cef135-135.0.17'
PAUSE_FLAG_NAME = 'artifacts/PAUSE-HEAVY'
DEFAULT_TOTAL_TIMEOUT = 3600
EXIT_INCOMPLETE = 3
STATUS_FILE = 'run-status.json'
MAX_JSON_BYTES = 32 * 1024 * 1024
MAX_PKG_BYTES = 1024 * 1024 * 1024
CAPTURE_TIMES = {'scene': ['0', '2.5'], 'video': ['0', '1'], 'web': ['0']}
# --timeline applies to Scene and Web. A scene capture costs the same at any time
# (~0.3-0.5 s); Web --time is wall-clock settle after the first authored paint
# (at most WEB_MAX_SECONDS), so a Web point costs its time plus browser startup.
# Video capture decodes sequentially under a 5 s budget and fails beyond a few
# seconds of 4K: fixed pair only.
TIMELINE_KINDS = ('scene', 'web')
WEB_MAX_SECONDS = 120
DEFAULT_TIMELINE = '0,2.5,10,30'
MAX_TIMELINE_POINTS = 8
MAX_TIMELINE_SECONDS = 600
# Suspicious-dynamics thresholds (8-bit luma, frames at --size).
LUMA_DRIFT_ABS = 16.0       # mean luma change against the first frame ...
LUMA_DRIFT_REL = 0.35       # ... that is also this share of the brighter frame
STATIC_DIFF = 0.3           # mean abs RGB difference below this between every pair
BLANK_STD = 1.5             # stddev (8-bit) below which luma and RGB channels are uniform
CLASSES = ('OK', 'ANIM-MISMATCH', 'PARTIAL', 'BLANK', 'REFUSED', 'ERROR', 'CRASH', 'TIMEOUT')
BASELINE_GRID_CHANGE = 6.0  # mean coarse-grid diff change that marks a moved animation
BASELINE_CENTROID_SHIFT = 0.08


# ---------------------------------------------------------------- project files

def load_json_bytes(data):
    if len(data) > MAX_JSON_BYTES:
        raise ValueError('json too large')
    return json.loads(data.decode('utf-8-sig', 'replace'))


def parse_pkg_index(data):
    """Return {name: (offset, size)} for a PKGV container held in `data`."""
    pos = 0

    def u32():
        nonlocal pos
        if pos + 4 > len(data):
            raise ValueError('truncated pkg')
        value = struct.unpack_from('<I', data, pos)[0]
        pos += 4
        return value

    magic_len = u32()
    if magic_len > 64:
        raise ValueError('bad pkg magic')
    magic = data[pos:pos + magic_len]
    pos += magic_len
    if not magic.startswith(b'PKGV'):
        raise ValueError('bad pkg magic')
    count = u32()
    if count > 100000:
        raise ValueError('too many pkg entries')
    entries = []
    for _ in range(count):
        name_len = u32()
        if name_len > 4096:
            raise ValueError('bad pkg name')
        name = data[pos:pos + name_len].decode('utf-8', 'replace')
        pos += name_len
        entries.append((name, u32(), u32()))
    base = pos
    index = {}
    for name, offset, size in entries:
        if base + offset + size > len(data):
            raise ValueError('pkg entry outside container')
        index[name] = (base + offset, size)
    return index


class ProjectFiles:
    """Lookup order: project directory, scene.pkg, shared assets."""

    def __init__(self, project, assets, scene_file='scene.json'):
        self.project = Path(project)
        self.assets = Path(assets) if assets else None
        self.pkg = None
        self.pkg_index = {}
        pkg = self.project / (Path(scene_file).stem + '.pkg')
        if not pkg.is_file():
            pkg = self.project / 'scene.pkg'
        if pkg.is_file() and pkg.stat().st_size <= MAX_PKG_BYTES:
            data = pkg.read_bytes()
            try:
                self.pkg_index = parse_pkg_index(data)
                self.pkg = data
            except ValueError:
                pass

    def read(self, name):
        name = name.replace('\\', '/').lstrip('/')
        if '..' in Path(name).parts:
            return None
        direct = self.project / name
        if direct.is_file():
            return direct.read_bytes()
        if name in self.pkg_index:
            offset, size = self.pkg_index[name]
            return self.pkg[offset:offset + size]
        if self.assets and (self.assets / name).is_file():
            return (self.assets / name).read_bytes()
        return None

    def json(self, name):
        data = self.read(name)
        if data is None:
            return None
        try:
            return load_json_bytes(data)
        except (ValueError, UnicodeDecodeError):
            return None

    def is_custom(self, name):
        """True when the file is shipped by the project and absent from shared assets."""
        name = name.replace('\\', '/').lstrip('/')
        shared = self.assets is not None and (self.assets / name).is_file()
        return not shared and ((self.project / name).is_file() or name in self.pkg_index)


def has_key(value, key, depth=0):
    if depth > 64:
        return False
    if isinstance(value, dict):
        return key in value or any(has_key(v, key, depth + 1) for v in value.values())
    if isinstance(value, list):
        return any(has_key(v, key, depth + 1) for v in value)
    return False


def truthy(value):
    if isinstance(value, dict):
        value = value.get('value')
    return bool(value) and value not in ('0', 'false')


def effect_name(path):
    match = re.match(r'effects/(.+)/effect\.json$', path or '')
    return match.group(1) if match else (path or '?')


def material_shaders(files, material_path):
    material = files.json(material_path) if material_path else None
    shaders = []
    if isinstance(material, dict):
        for p in material.get('passes', []) or []:
            if isinstance(p, dict) and p.get('shader'):
                shaders.append(str(p['shader']))
    return shaders


def first_existing_json(files, names):
    for name in names:
        value = files.json(name)
        if value is not None:
            return value
    return None


def shader_uses_time(files, shader, base=''):
    """True when the shader source (effect-local first, then global) reads g_Time."""
    for prefix in ([base + '/'] if base else []) + ['']:
        for suffix in ('.frag', '.vert'):
            data = files.read(f'{prefix}shaders/{shader}{suffix}')
            if data is not None and b'g_Time' in data:
                return True
    return False


def effect_shaders(files, effect_path):
    """(shader, effect directory) pairs of an effect; materials resolve effect-locally first."""
    base = str(Path(effect_path).parent) if effect_path else ''
    effect = files.json(effect_path) if effect_path else None
    pairs = []
    if isinstance(effect, dict):
        for p in effect.get('passes', []) or []:
            material_path = p.get('material') if isinstance(p, dict) else None
            if not isinstance(material_path, str):
                continue
            material = first_existing_json(files, [f'{base}/{material_path}', material_path])
            if isinstance(material, dict):
                for mp in material.get('passes', []) or []:
                    if isinstance(mp, dict) and mp.get('shader'):
                        pairs.append((str(mp['shader']), base))
    return pairs


def scene_features(project, assets, scene_file='scene.json'):
    files = ProjectFiles(project, assets, scene_file)
    scene = files.json(scene_file)
    if not isinstance(scene, dict):
        return {'error': 'scene.json unreadable'}
    general = scene.get('general', {}) if isinstance(scene.get('general'), dict) else {}
    kinds = Counter()
    effects = Counter()
    custom_effects = set()
    shaders = Counter()
    custom_shaders = set()
    time_shaders = set()
    particle = Counter()
    puppet = 0
    perspective = 0
    for obj in scene.get('objects', []) or []:
        if not isinstance(obj, dict):
            continue
        if 'image' in obj:
            kinds['image'] += 1
            model = files.json(obj['image']) if isinstance(obj.get('image'), str) else None
            if isinstance(model, dict):
                if model.get('puppet'):
                    puppet += 1
                for shader in material_shaders(files, model.get('material')):
                    shaders[shader] += 1
                    if files.is_custom('shaders/' + shader + '.frag'):
                        custom_shaders.add(shader)
                    if shader_uses_time(files, shader):
                        time_shaders.add(shader)
                if model.get('fullscreen'):
                    kinds['fullscreen-layer'] += 1
                if model.get('autosize') is False and model.get('solidlayer'):
                    kinds['solidlayer'] += 1
            if truthy(obj.get('perspective')):
                perspective += 1
            for effect in obj.get('effects', []) or []:
                if isinstance(effect, dict):
                    name = effect_name(effect.get('file'))
                    effects[name] += 1
                    if files.is_custom(effect.get('file') or ''):
                        custom_effects.add(name)
                    if isinstance(effect.get('file'), str):
                        for shader, base in effect_shaders(files, effect['file']):
                            if shader_uses_time(files, shader, base):
                                time_shaders.add(shader)
        elif 'particle' in obj:
            kinds['particle'] += 1
            system = files.json(obj['particle']) if isinstance(obj.get('particle'), str) else None
            if isinstance(system, dict):
                for section in ('emitter', 'initializer', 'operator', 'renderer'):
                    for item in system.get(section, []) or []:
                        if isinstance(item, dict) and item.get('name'):
                            particle[section + ':' + str(item['name'])] += 1
                if system.get('children'):
                    particle['children'] += 1
                if system.get('controlpoint'):
                    particle['controlpoint'] += 1
        elif 'text' in obj:
            kinds['text'] += 1
        elif 'sound' in obj:
            kinds['sound'] += 1
        elif 'model' in obj:
            kinds['model3d'] += 1
        elif 'light' in obj:
            kinds['light'] += 1
        else:
            kinds['other'] += 1
    scripts = len(re.findall(r'"script"\s*:', json.dumps(scene)))
    return {
        'objects': dict(kinds),
        'effects': dict(effects),
        'custom_effects': sorted(custom_effects),
        'shaders': dict(shaders),
        'custom_shaders': sorted(custom_shaders),
        'time_shaders': sorted(time_shaders),
        'particle': dict(particle),
        'puppet': puppet,
        'perspective_objects': perspective,
        'scripts': scripts,
        'bloom': truthy(general.get('bloom')),
        'parallax': truthy(general.get('cameraparallax')),
        'shake': truthy(general.get('camerashake')),
        'perspective_camera': general.get('orthogonalprojection') is None,
        'user_properties': bool(has_key(scene, 'user')),
    }


def video_features(project, file_name):
    path = Path(project) / (file_name or '')
    if not file_name or not path.is_file() or not shutil.which('ffprobe'):
        return {'error': 'video file missing' if file_name else 'no file'}
    try:
        out = subprocess.run(
            ['ffprobe', '-v', 'error', '-select_streams', 'v:0', '-show_entries',
             'stream=codec_name,profile,pix_fmt,width,height,r_frame_rate,color_transfer,field_order',
             '-show_entries', 'format=duration', '-of', 'json', str(path)],
            capture_output=True, timeout=30, check=False).stdout
        data = json.loads(out or b'{}')
    except (subprocess.TimeoutExpired, ValueError):
        return {'error': 'ffprobe failed'}
    stream = (data.get('streams') or [{}])[0]
    stream['duration'] = (data.get('format') or {}).get('duration')
    stream['container'] = path.suffix.lower().lstrip('.')
    return stream


WEB_HINTS = {
    'unity': re.compile(r'UnityLoader|unityweb|createUnityInstance', re.I),
    'webgl': re.compile(r'getContext\(\s*["\'](?:webgl2?|experimental-webgl)', re.I),
    'three.js': re.compile(r'THREE\.WebGLRenderer|three(?:\.min)?\.js', re.I),
    'audio_listener': re.compile(r'wallpaperRegisterAudioListener'),
    'user_properties': re.compile(r'applyUserProperties'),
    'media_integration': re.compile(r'wallpaperRegisterMedia\w*Listener'),
    'video_tag': re.compile(r'<video\b', re.I),
}


def web_features(project, file_name):
    root = Path(project)
    hints = Counter()
    total = 0
    for path in sorted(root.rglob('*')):
        if total > 64 * 1024 * 1024:
            break
        if path.suffix.lower() in ('.html', '.htm', '.js') and path.is_file():
            text = path.read_bytes()[:8 * 1024 * 1024].decode('utf-8', 'replace')
            total += len(text)
            for name, pattern in WEB_HINTS.items():
                if pattern.search(text):
                    hints[name] += 1
        if path.suffix.lower() in ('.unityweb', '.wasm'):
            hints['unity' if 'unity' in path.name.lower() or path.suffix == '.unityweb' else 'wasm'] += 1
    return {'entry': file_name, 'hints': sorted(hints)}


def discover(workshop):
    projects = []
    for path in sorted(Path(workshop).iterdir()):
        manifest = path / 'project.json'
        if not path.is_dir() or not manifest.is_file():
            continue
        try:
            data = load_json_bytes(manifest.read_bytes())
        except ValueError:
            projects.append({'id': path.name, 'path': str(path), 'type': 'invalid', 'title': ''})
            continue
        kind = str(data.get('type') or '').lower()
        if not kind and data.get('dependency'):
            kind = 'preset'
        projects.append({
            'id': path.name, 'path': str(path), 'type': kind or 'unknown',
            'title': str(data.get('title') or '')[:60], 'file': data.get('file'),
            'dependency': str(data['dependency']) if data.get('dependency') else None,
        })
    return projects


def effective_type(project, by_id):
    if project['type'] == 'preset' and project.get('dependency') in by_id:
        return by_id[project['dependency']]['type']
    return project['type']


# ---------------------------------------------------------------- engine runs

def build_args(binary, command, project, kind, opts, time_value=None, output=None, by_id=None):
    args = [str(binary), command, project['path']]
    if opts.assets:
        args += ['--assets', str(opts.assets)]
    if kind == 'scene':
        args += ['--shader-worker', str(opts.release / 'wlr-shader-worker')]
        if command == 'capture':
            args += ['--script-worker', str(opts.release / 'wlr-script-worker')]
    if command == 'capture':
        args += ['--output', str(output), '--time', str(time_value), '--size', opts.size]
        if kind == 'web':
            args += ['--web-helper', str(opts.release / 'wlr-cef-helper'), '--web-runtime', str(opts.cef)]
    dep = project.get('dependency')
    if dep and by_id and dep in by_id:
        args += ['--dependency', f"{dep}={by_id[dep]['path']}"]
    return args


class RunAborted(Exception):
    """The whole run must stop: total timeout expired or a stop signal arrived."""


def remaining(deadline):
    return None if deadline is None else deadline - time.monotonic()


def terminate_child(proc, pidfd, grace=10):
    """Stop our own child and its process group; the PID is pinned by the pidfd
    (and by not being reaped yet), never looked up by name."""
    def send(sig):
        try:
            if pidfd is not None:
                signal.pidfd_send_signal(pidfd, sig)
        except ProcessLookupError:
            pass
        try:
            os.killpg(proc.pid, sig)  # pgid == child pid: start_new_session=True
        except ProcessLookupError:
            pass
    send(signal.SIGTERM)
    try:
        proc.wait(timeout=grace)
    except subprocess.TimeoutExpired:
        send(signal.SIGKILL)
        proc.wait()


def run_limited(args, timeout, mem_mib, log_path, deadline=None):
    """Run in its own session under a memory-limited transient scope.

    Raises RunAborted (after stopping the child) when `deadline` passes first
    or when a stop signal interrupts the wait."""
    wrapped = args
    if mem_mib and shutil.which('systemd-run'):
        wrapped = ['systemd-run', '--user', '--scope', '--quiet', '--collect',
                   '-p', f'MemoryMax={mem_mib}M', '-p', 'MemorySwapMax=0', '--'] + args
    start = time.monotonic()
    with open(log_path, 'ab') as log:
        log.write(('$ ' + ' '.join(args) + '\n').encode())
        log.flush()
        proc = subprocess.Popen(wrapped, stdout=log, stderr=subprocess.STDOUT,
                                stdin=subprocess.DEVNULL, start_new_session=True)
        pidfd = os.pidfd_open(proc.pid) if hasattr(os, 'pidfd_open') else None
        timed_out = False
        try:
            left = remaining(deadline)
            limit = timeout if left is None else max(0.0, min(timeout, left))
            try:
                proc.wait(timeout=limit)
            except subprocess.TimeoutExpired:
                terminate_child(proc, pidfd)
                if left is not None and left <= timeout:
                    log.write(b'# aborted: total timeout\n')
                    raise RunAborted('total timeout') from None
                timed_out = True
        except BaseException:
            if proc.returncode is None:
                terminate_child(proc, pidfd)
            raise
        finally:
            if pidfd is not None:
                os.close(pidfd)
        rc = proc.returncode
        log.write(f'# exit={rc} timeout={timed_out} wall={time.monotonic() - start:.2f}s\n'.encode())
    return {'rc': rc, 'timeout': timed_out, 'wall_s': round(time.monotonic() - start, 2)}


def tail_text(path, start, limit=4000):
    with open(path, 'rb') as f:
        f.seek(start)
        text = f.read().decode('utf-8', 'replace')
    return text[-limit:]


def error_reason(text):
    """Innermost 'Caused by' line, or the Error: line, or a panic line."""
    lines = [l.strip() for l in text.splitlines() if l.strip() and not l.startswith(('$ ', '# exit'))]
    panic = next((l for l in lines if 'panicked at' in l), None)
    if panic:
        idx = lines.index(panic)
        return ('panic: ' + ' '.join(lines[idx:idx + 2]))[:300]
    caused = [l for l in lines if not l.startswith(('Error:', 'Caused by:', 'adapter:', 'scene ', 'web presentation'))]
    if any(l.startswith('Error:') for l in lines):
        tail = caused[-1] if caused else next(l for l in lines if l.startswith('Error:'))
        return tail[:300]
    return (lines[-1] if lines else '')[:300]


def classify_exit(result, text):
    if result['timeout']:
        return 'TIMEOUT'
    rc = result['rc']
    if rc == 0:
        return None
    if rc < 0 or rc >= 128 or 'panicked at' in text or 'SIGSEGV' in text:
        return 'CRASH'
    if re.search(r'unsupported (?:web |video )?capability|unsupported capability', text):
        return 'REFUSED'
    return 'ERROR'


def frame_stats(path):
    try:
        from PIL import Image, ImageStat
    except ImportError:
        return None
    with Image.open(path) as image:
        rgb = image.convert('RGB')
        small = rgb.resize((160, 90))
        stat = ImageStat.Stat(rgb)
        luma = rgb.convert('L')
        lstat = ImageStat.Stat(luma)
        hist = luma.histogram()
        total = sum(hist) or 1
        alpha_mean = None
        if image.mode in ('RGBA', 'LA'):
            alpha_mean = round(ImageStat.Stat(image.getchannel('A')).mean[0], 1)
        return {
            'mean': [round(v, 1) for v in stat.mean],
            'luma_std': round(lstat.stddev[0], 2),
            'channel_std': [round(v, 2) for v in stat.stddev],
            'dark_fraction': round(sum(hist[:8]) / total, 3),
            'colors': len(small.getcolors(160 * 90) or []),
            'alpha_mean': alpha_mean,
        }


def frame_diff(a, b):
    try:
        from PIL import Image, ImageChops, ImageStat
    except ImportError:
        return None
    with Image.open(a) as ia, Image.open(b) as ib:
        if ia.size != ib.size:
            return None
        diff = ImageChops.difference(ia.convert('RGB'), ib.convert('RGB'))
        return round(sum(ImageStat.Stat(diff).mean) / 3, 2)


def is_blank(stats):
    """Uniform frame: at most two colors, or low spread in luma and every RGB channel.

    Luma alone misses thin saturated lines (pure blue weighs 0.114 in luma).
    """
    if stats is None:
        return False
    if stats['colors'] <= 2:
        return True
    return stats['luma_std'] < BLANK_STD and max(stats['channel_std']) < BLANK_STD


def parse_timeline(text):
    """'0,2.5,10' -> ['0', '2.5', '10']: sorted, unique, bounded; values keep CLI spelling.

    'off' returns None: scene captures fall back to the default pair.
    """
    if text.strip().lower() == 'off':
        return None
    values = {}
    for item in text.split(','):
        item = item.strip()
        if not item:
            continue
        try:
            number = float(item)
        except ValueError:
            raise argparse.ArgumentTypeError(f'timeline point {item!r} is not a number') from None
        if not 0 <= number <= MAX_TIMELINE_SECONDS:
            raise argparse.ArgumentTypeError(f'timeline point {item!r} outside 0..{MAX_TIMELINE_SECONDS} s')
        values.setdefault(number, item)
    if len(values) < 2:
        raise argparse.ArgumentTypeError('timeline needs at least two distinct points')
    if len(values) > MAX_TIMELINE_POINTS:
        raise argparse.ArgumentTypeError(f'timeline allows at most {MAX_TIMELINE_POINTS} points')
    return [values[number] for number in sorted(values)]


def capture_times(kind, timeline):
    """Capture points for one project: the timeline for Scene/Web, the fixed set otherwise."""
    if not timeline or kind not in TIMELINE_KINDS:
        return CAPTURE_TIMES[kind]
    if kind == 'web':
        return [t for t in timeline if float(t) <= WEB_MAX_SECONDS]
    return timeline


def animation_hints(kind, features):
    """Static reasons to expect motion: the frames must not all be identical."""
    features = features or {}
    if kind == 'video':
        try:
            return ['video'] if float(features.get('duration')) > 0.5 else []
        except (TypeError, ValueError):
            return []
    if kind != 'scene':
        return []
    hints = []
    if (features.get('objects') or {}).get('particle'):
        hints.append('particles')
    if features.get('time_shaders'):
        hints.append('g_Time shaders: ' + ', '.join(features['time_shaders'][:4]))
    if features.get('scripts'):
        hints.append('scripts')
    if features.get('shake'):
        hints.append('camera shake')
    return hints


def luma(stats):
    r, g, b = stats['mean'][:3]
    return 0.299 * r + 0.587 * g + 0.114 * b


def timeline_flags(frames, hints):
    """Flag suspicious dynamics over time-ordered frames.

    `frames` holds dicts with 'time', 'stats' and 'diff_prev' (mean abs difference to
    the previous frame, None for the first). Returns a list of short flag strings.
    """
    frames = [f for f in frames if f.get('stats')]
    if len(frames) < 2:
        return []
    flags = []
    first = frames[0]
    if not is_blank(first['stats']):
        for frame in frames[1:]:
            if is_blank(frame['stats']):
                flags.append(f"became uniform at t={frame['time']}")
                break
    base = luma(first['stats'])
    for frame in frames[1:]:
        value = luma(frame['stats'])
        drift = value - base
        if abs(drift) >= LUMA_DRIFT_ABS and abs(drift) >= LUMA_DRIFT_REL * max(base, value):
            word = 'darker' if drift < 0 else 'brighter'
            flags.append(f"luma {base:.0f}->{value:.0f} ({word}) by t={frame['time']}")
            break
    diffs = [f['diff_prev'] for f in frames[1:]]
    if hints and all(d is not None and d < STATIC_DIFF for d in diffs):
        flags.append('static although animated (' + '; '.join(hints) + ')')
    return flags


# Engine warnings that mark a temporary stand-in for a missing subsystem
# (a compatibility debt, not a pass): listed in the report, never silent.
DEGRADATION_MARKERS = ('media integration unavailable',)
MAX_DEGRADATIONS = 8


def degradations(text):
    """Unique log lines that announce a stand-in, in first-seen order."""
    found = []
    for line in text.splitlines():
        line = line.strip()
        if any(marker in line for marker in DEGRADATION_MARKERS):
            line = line.removeprefix('content warning: ')[:200]
            if line not in found:
                found.append(line)
                if len(found) == MAX_DEGRADATIONS:
                    break
    return found


def auto_class(record):
    inspect = record.get('inspect') or {}
    captures = record.get('captures') or []
    for stage in [inspect] + captures:
        if stage.get('class') in ('CRASH', 'TIMEOUT'):
            return stage['class'], stage.get('reason', '')
    if inspect.get('class') in ('REFUSED', 'ERROR'):
        return inspect['class'], inspect.get('reason', '')
    first = captures[0] if captures else {}
    if not first:
        return 'ERROR', 'no capture'
    if first.get('class') in ('REFUSED', 'ERROR'):
        return first['class'], first.get('reason', '')
    if all(is_blank(c.get('stats')) for c in captures if c.get('stats')):
        return 'BLANK', 'uniform frame'
    later = [c for c in captures[1:] if c.get('class')]
    if later:
        return 'RENDERED', 'later capture: ' + later[0].get('reason', '')
    mismatch = (record.get('animation') or {}).get('mismatch')
    if mismatch:
        return 'ANIM-MISMATCH', '; '.join(mismatch)
    flags = (record.get('timeline') or {}).get('flags')
    if flags:
        return 'RENDERED', 'timeline: ' + '; '.join(flags)
    return 'RENDERED', ''


def main_checkout(repo):
    """Root of the main checkout that owns `repo`; `repo` itself outside git.

    A linked worktree shares `.git` with the main checkout (`--git-common-dir`),
    while `artifacts/` (heavy lock and pause flag) exists only in the main one.
    """
    try:
        result = subprocess.run(['git', 'rev-parse', '--path-format=absolute', '--git-common-dir'],
                                cwd=repo, capture_output=True, text=True, timeout=10, check=False)
    except (OSError, subprocess.SubprocessError):
        return Path(repo)
    common = result.stdout.strip()
    if result.returncode != 0 or not common:
        return Path(repo)
    common = Path(common)
    # A bare or separate git dir has no checkout next to it.
    return common.parent if common.name == '.git' else Path(repo)


def default_pause_flag(repo=ROOT):
    return main_checkout(repo) / PAUSE_FLAG_NAME


def wait_if_paused(flag, interval=45, deadline=None):
    announced = False
    while flag and Path(flag).exists():
        if not announced:
            print(f'paused: {flag} exists', flush=True)
            announced = True
        left = remaining(deadline)
        if left is not None and left <= 0:
            raise RunAborted('total timeout')
        time.sleep(interval if left is None else min(interval, left))


def run_project(project, by_id, opts):
    kind = effective_type(project, by_id)
    pid = project['id']
    logs = opts.out / 'logs'
    frames = opts.out / 'frames'
    logs.mkdir(parents=True, exist_ok=True)
    frames.mkdir(parents=True, exist_ok=True)
    log_path = logs / f'{pid}.log'
    log_path.write_bytes(b'')
    record = {'id': pid, 'title': project['title'], 'type': project['type'], 'kind': kind,
              'dependency': project.get('dependency')}
    try:
        if kind == 'scene':
            src = project if project['type'] != 'preset' else by_id[project['dependency']]
            record['features'] = scene_features(src['path'], opts.assets, src.get('file') or 'scene.json')
        elif kind == 'video':
            src = project if project['type'] != 'preset' else by_id[project['dependency']]
            record['features'] = video_features(src['path'], src.get('file'))
        elif kind == 'web':
            src = project if project['type'] != 'preset' else by_id[project['dependency']]
            record['features'] = web_features(src['path'], src.get('file'))
    except (OSError, ValueError, KeyError) as error:
        record['features'] = {'error': str(error)[:200]}
    if kind not in CAPTURE_TIMES:
        record.update({'class': 'REFUSED', 'reason': f'project type {kind!r} not handled by runner'})
        return record

    start = log_path.stat().st_size
    result = run_limited(build_args(opts.binary, 'inspect', project, kind, opts, by_id=by_id),
                         opts.inspect_timeout, opts.mem_mib, log_path, opts.deadline)
    text = tail_text(log_path, start)
    result['class'] = classify_exit(result, text)
    result['reason'] = error_reason(text) if result['class'] else text.strip().splitlines()[-1][:200] if text.strip() else ''
    record['inspect'] = result
    record['captures'] = []
    if result['class'] in (None,) or opts.capture_refused:
        times = capture_times(kind, opts.timeline)
        for t in times:
            output = frames / f'{pid}_t{t}.png'
            if output.exists():
                output.unlink()
            start = log_path.stat().st_size
            cap = run_limited(build_args(opts.binary, 'capture', project, kind, opts, t, output, by_id),
                              opts.timeout, opts.mem_mib, log_path, opts.deadline)
            text = tail_text(log_path, start)
            cap['time'] = t
            cap['class'] = classify_exit(cap, text)
            cap['reason'] = error_reason(text) if cap['class'] else ''
            if cap['rc'] == 0 and output.is_file():
                cap['frame'] = str(output.relative_to(opts.out))
                cap['stats'] = frame_stats(output)
            elif cap['rc'] == 0:
                cap['class'], cap['reason'] = 'ERROR', 'exit 0 without frame'
            record['captures'].append(cap)
            if cap['class'] in ('CRASH', 'TIMEOUT') and t == times[0]:
                break
        frames_ok = [c for c in record['captures'] if c.get('frame')]
        if len(frames_ok) >= 2:
            record['animation_diff'] = frame_diff(opts.out / frames_ok[0]['frame'], opts.out / frames_ok[-1]['frame'])
        if opts.timeline and kind in TIMELINE_KINDS:
            previous = None
            for cap in frames_ok:
                cap['diff_prev'] = frame_diff(opts.out / previous['frame'], opts.out / cap['frame']) if previous else None
                previous = cap
            hints = animation_hints(kind, record.get('features'))
            record['timeline'] = {'times': times, 'hints': hints,
                                  'flags': timeline_flags(frames_ok, hints)}
        if kind == 'scene' and opts.anim and frames_ok and frames_ok[0] is record['captures'][0]:
            record['animation'] = animation_check(project, by_id, opts, log_path, record)
    record['degraded'] = degradations(log_path.read_text(errors='replace'))
    record['class'], record['reason'] = auto_class(record)
    # Keep the RGB spread internal to classification and out of results.jsonl.
    for cap in record['captures']:
        if cap.get('stats') is not None:
            del cap['stats']['channel_std']
    return record


def anim_capture(project, kind, opts, by_id, log_path, t, record):
    """One extra capture for the animation check; returns its frame path or None."""
    frames = opts.out / 'frames'
    for cap in record['captures']:
        if cap.get('frame') and float(cap['time']) == float(t):
            return opts.out / cap['frame']
    output = frames / f"{project['id']}_anim_t{t}.png"
    if output.exists():
        output.unlink()
    result = run_limited(build_args(opts.binary, 'capture', project, kind, opts, t, output, by_id),
                         opts.timeout, opts.mem_mib, log_path, opts.deadline)
    return output if result['rc'] == 0 and output.is_file() else None


def animation_check(project, by_id, opts, log_path, record):
    try:
        import compat_anim
        import PIL  # noqa: F401  (frame analysis needs Pillow)
    except ImportError:
        return {'skipped': 'Pillow unavailable'}
    src = project if project['type'] != 'preset' else by_id[project['dependency']]
    base = opts.anim_time
    times = {'base': base, 'effect': f'{float(base) + opts.anim_dt:g}',
             'particle': f'{float(base) + opts.anim_particle_dt:g}'}
    paths = {key: anim_capture(project, 'scene', opts, by_id, log_path, t, record) for key, t in times.items()}
    if paths['base'] is None:
        return {'skipped': 'no frame at --anim-time'}
    files = ProjectFiles(src['path'], opts.assets, src.get('file') or 'scene.json')
    scene = files.json(src.get('file') or 'scene.json')
    if not isinstance(scene, dict):
        return {'skipped': 'scene.json unreadable'}
    size = tuple(int(v) for v in opts.size.split('x'))
    try:
        result = compat_anim.analyse(
            files, scene,
            (paths['base'], paths['effect']) if paths['effect'] else None,
            (paths['base'], paths['particle']) if paths['particle'] else None,
            opts.out / 'frames' / f"{project['id']}_anim_diff.png", size)
    except (OSError, ValueError) as error:
        return {'skipped': f'analysis failed: {error}'[:200]}
    result['times'] = times
    return result


def load_results(path):
    records = {}
    if path.is_file():
        for line in path.read_text().splitlines():
            if line.strip():
                record = json.loads(line)
                records[record['id']] = record
    return records


def write_status(out, **status):
    path = out / STATUS_FILE
    tmp = path.with_suffix('.tmp')
    tmp.write_text(json.dumps(status, ensure_ascii=False, indent=2) + '\n')
    tmp.replace(path)


def stop_on_signal(signum, _frame):
    raise RunAborted(signal.Signals(signum).name)


def command_run(opts):
    opts.out.mkdir(parents=True, exist_ok=True)
    started = time.time()
    if opts.deadline is None:
        opts.deadline = time.monotonic() + opts.total_timeout
    previous = {sig: signal.signal(sig, stop_on_signal) for sig in (signal.SIGTERM, signal.SIGINT)}
    try:
        return run_all(opts, started)
    finally:
        for sig, handler in previous.items():
            signal.signal(sig, handler)


def run_all(opts, started):
    projects = discover(opts.workshop)
    by_id = {p['id']: p for p in projects}
    if opts.ids:
        wanted = set(opts.ids.split(','))
        projects = [p for p in projects if p['id'] in wanted]
    if opts.types:
        wanted = set(opts.types.split(','))
        projects = [p for p in projects if effective_type(p, by_id) in wanted]
    results_path = opts.out / 'results.jsonl'
    done = load_results(results_path)
    status = {'complete': False, 'reason': 'running', 'started': started,
              'total_timeout_s': opts.total_timeout, 'selected': len(projects)}
    write_status(opts.out, **status)
    current = None
    try:
        for index, project in enumerate(projects, 1):
            if project['id'] in done and not opts.force:
                continue
            current = project['id']
            left = remaining(opts.deadline)
            if left is not None and left <= 0:
                raise RunAborted('total timeout')
            wait_if_paused(opts.pause_flag, deadline=opts.deadline)
            record = run_project(project, by_id, opts)
            done[project['id']] = record
            with open(results_path, 'w') as f:
                for value in done.values():
                    f.write(json.dumps(value, ensure_ascii=False) + '\n')
            print(f"[{index}/{len(projects)}] {project['id']} {record['kind']}: {record['class']} {record['reason'][:120]}", flush=True)
            current = None
    except RunAborted as error:
        recorded = sum(1 for p in projects if p['id'] in done)
        write_status(opts.out, **{**status, 'reason': str(error)}, interrupted=current,
                     recorded=recorded, finished=time.time())
        print(f'INCOMPLETE: {error}; {recorded}/{len(projects)} recorded, '
              f'interrupted at {current}; rerun resumes', file=sys.stderr, flush=True)
        return EXIT_INCOMPLETE
    write_status(opts.out, **{**status, 'complete': True, 'reason': 'done'},
                 recorded=len(projects), finished=time.time())
    return 0


# ---------------------------------------------------------------- report

def merged(records, review):
    rows = []
    for record in records.values():
        item = review.get(record['id'], {})
        cls = item.get('class') or (('OK (авто)' if record['class'] == 'RENDERED' else record['class']))
        reason = item.get('reason') or record.get('reason') or ''
        rows.append({**record, 'final_class': cls, 'final_reason': reason})
    return sorted(rows, key=lambda r: (r['kind'], r['final_class'], r['id']))


def base_class(value):
    return value.split()[0]


def command_report(opts):
    records = load_results(opts.out / 'results.jsonl')
    review = json.loads(Path(opts.review).read_text()) if opts.review else {}
    rows = merged(records, review)
    total = len(rows)
    lines = []
    status_path = opts.out / STATUS_FILE
    if status_path.is_file():
        status = json.loads(status_path.read_text())
        if not status.get('complete'):
            lines += [f"**НЕПОЛНЫЙ ПРОГОН** ({status.get('reason')}): записано {status.get('recorded', total)}"
                      f" из {status.get('selected', '?')}, прервано на {status.get('interrupted')}.", '']
    lines += ['| Тип | Всего | ' + ' | '.join(CLASSES) + ' |',
             '|---|---|' + '---|' * len(CLASSES)]
    by_kind = {}
    for row in rows:
        by_kind.setdefault(row['kind'], Counter())[base_class(row['final_class'])] += 1
    all_counts = Counter()
    for kind, counts in sorted(by_kind.items()):
        n = sum(counts.values())
        all_counts.update(counts)
        cells = [f"{counts.get(c, 0)} ({100 * counts.get(c, 0) / n:.0f}%)" if counts.get(c) else '0'
                 for c in CLASSES]
        lines.append(f'| {kind} | {n} | ' + ' | '.join(cells) + ' |')
    cells = [f"{all_counts.get(c, 0)} ({100 * all_counts.get(c, 0) / total:.0f}%)" if all_counts.get(c) else '0'
             for c in CLASSES]
    lines.append(f'| **всего** | {total} | ' + ' | '.join(cells) + ' |')
    lines += ['', '| Workshop id | Название | Тип | Класс | Причина |', '|---|---|---|---|---|']
    for row in rows:
        title = re.sub(r'[|\n\r]', ' ', row['title'] or '')[:32]
        reason = re.sub(r'unsupported (?:web )?capability: ', '', row['final_reason'])
        reason = re.sub(r'[|\n\r]', ' ', reason)[:150]
        kind = row['kind'] + (' (preset)' if row['type'] == 'preset' else '')
        lines.append(f"| {row['id']} | {title} | {kind} | {row['final_class']} | {reason} |")
    flagged = [row for row in rows if (row.get('timeline') or {}).get('flags')]
    if flagged:
        lines += ['', '### Подозрительная динамика (--timeline)', '',
                  '| Workshop id | Класс | Кадры, с | Признаки | Отметки |', '|---|---|---|---|---|']
        for row in flagged:
            timeline = row['timeline']
            hints = re.sub(r'[|\n\r]', ' ', '; '.join(timeline.get('hints') or []))[:80]
            marks = re.sub(r'[|\n\r]', ' ', '; '.join(timeline['flags']))[:200]
            lines.append(f"| {row['id']} | {row['final_class']} | {', '.join(timeline['times'])} | {hints} | {marks} |")
    lines += animation_section(rows, opts)
    degraded = [row for row in rows if row.get('degraded')]
    if degraded:
        lines += ['', '### Временные замены (долг совместимости)', '',
                  '| Workshop id | Класс | Замена |', '|---|---|---|']
        for row in degraded:
            marks = re.sub(r'[|\n\r]', ' ', '; '.join(row['degraded']))[:300]
            lines.append(f"| {row['id']} | {row['final_class']} | {marks} |")
    print('\n'.join(lines))
    return 0


def clean(text, limit):
    return re.sub(r'[|\n\r]', ' ', str(text))[:limit]


def animation_section(rows, opts):
    """Animated area per scene, effect coverage, particle motion and the baseline comparison."""
    animated = [row for row in rows if (row.get('animation') or {}).get('area') is not None
                or (row.get('animation') or {}).get('particle_motion')]
    lines = []
    if animated:
        lines += ['', '### Анимация (пара кадров, compat_anim)', '',
                  '| Workshop id | Класс | Область: bbox / центр | Эффекты: покрытие маски | Частицы: dy / ожидание | Карта |',
                  '|---|---|---|---|---|---|']
        for row in animated:
            anim = row['animation']
            area = anim.get('area') or {}
            region = f"{area.get('bbox')} / {area.get('centroid')}" if area else '—'
            effects = ', '.join(f"{e['effect']} {e['coverage']:.2f}" for e in anim.get('effects') or []) or '—'
            motion = anim.get('particle_motion') or {}
            particles = (f"{motion.get('median_dy'):+.1f}px / {anim.get('particles_expected') or '?'}"
                         if motion else '—')
            lines.append(f"| {row['id']} | {row['final_class']} | {clean(region, 80)} | {clean(effects, 80)} | "
                         f"{clean(particles, 40)} | {clean(anim.get('diff_map') or '', 40)} |")
    if getattr(opts, 'baseline', None):
        import compat_anim
        baseline = load_results(Path(opts.baseline) / 'results.jsonl')
        moved = []
        for row in rows:
            other = baseline.get(row['id'])
            shift = compat_anim.baseline_shift(row.get('animation') or {}, (other or {}).get('animation') or {})
            if shift and (shift['grid_change'] >= BASELINE_GRID_CHANGE
                          or (shift['centroid_shift'] or 0) >= BASELINE_CENTROID_SHIFT):
                moved.append((row, shift))
        lines += ['', f'### Анимация против {clean(opts.baseline, 80)}', '']
        if moved:
            lines += ['| Workshop id | Класс | Изменение сетки | Сдвиг центра |', '|---|---|---|---|']
            for row, shift in moved:
                lines.append(f"| {row['id']} | {row['final_class']} | {shift['grid_change']} | {shift['centroid_shift']} |")
        else:
            lines.append('Сдвигов области анимации нет.')
    return lines


def positive_seconds(text):
    value = float(text)
    if not value > 0:
        raise argparse.ArgumentTypeError('must be > 0 seconds')
    return value


def parse_args(argv=None):
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument('command', choices=['run', 'report'])
    parser.add_argument('--out', type=Path, required=True)
    parser.add_argument('--workshop', type=Path, default=DEFAULT_WORKSHOP)
    parser.add_argument('--assets', type=Path, default=DEFAULT_ASSETS)
    parser.add_argument('--cef', type=Path, default=DEFAULT_CEF)
    parser.add_argument('--release', type=Path, default=ROOT / 'target/release')
    parser.add_argument('--size', default='1280x720')
    parser.add_argument('--timeout', type=int, default=120)
    parser.add_argument('--inspect-timeout', type=int, default=60)
    parser.add_argument('--mem-mib', type=int, default=4096)
    parser.add_argument('--pause-flag', type=Path, default=None,
                        help='wait while this file exists (default: artifacts/PAUSE-HEAVY '
                             'of the main checkout, also when run from a git worktree)')
    parser.add_argument('--total-timeout', type=positive_seconds, default=DEFAULT_TOTAL_TIMEOUT,
                        help='seconds for the whole run, pause waits included (default %(default)s); '
                             'on expiry children are stopped, the run is marked incomplete, exit 3')
    parser.add_argument('--ids')
    parser.add_argument('--types')
    parser.add_argument('--force', action='store_true')
    parser.add_argument('--capture-refused', action='store_true',
                        help='capture even when inspect refuses (diagnostics)')
    parser.add_argument('--review', type=Path)
    parser.add_argument('--baseline', type=Path,
                        help='report: another run directory; lists scenes whose animated area moved')
    parser.add_argument('--anim', choices=['on', 'off'], default='on',
                        help='scene animation placement/direction check (default on)')
    parser.add_argument('--anim-time', default='10', help='first frame of the animation pairs, s')
    parser.add_argument('--anim-dt', type=positive_seconds, default=0.5, help='effect pair step, s')
    parser.add_argument('--anim-particle-dt', type=positive_seconds, default=0.1,
                        help='particle pair step, s')
    parser.add_argument('--timeline', type=parse_timeline, default=parse_timeline(DEFAULT_TIMELINE),
                        help=f'scene/web capture times (default {DEFAULT_TIMELINE}; "off" = 0,2.5 only); '
                             'flags frames that turn uniform, drift in brightness or stay static '
                             'despite animation hints')
    opts = parser.parse_args(argv)
    opts.out = opts.out.absolute()
    if opts.pause_flag is None:
        opts.pause_flag = default_pause_flag()
    opts.binary = opts.release / 'wallarium'
    opts.anim = opts.anim == 'on'
    opts.deadline = None
    return opts


def main(argv=None):
    opts = parse_args(argv)
    return command_run(opts) if opts.command == 'run' else command_report(opts)


if __name__ == '__main__':
    sys.exit(main())
