#!/usr/bin/python3
"""Finite private C01 capture comparison. Native execution requires explicit --run.

Run only inside tools/work_run.py native with an outer timeout.
The existing wrapper owns descendant cleanup; this driver never controls desktop.
"""
import argparse
import copy
from contextlib import ExitStack
import hashlib
import json
import os
from pathlib import Path
import re
import resource
import selectors
import stat
import subprocess
import sys
import time

import local_corpus as corpus

PROJECT_SHA = '8db8f2642d28fe638c338991a1ea2c262af72722b3c3069df53da6d065405a3c'
PACKAGE_SHA = '0a8cc64f665eddd2c4227e7cb56de4d9f6a9ed19d68f85699536fd90e1456b4a'
SCENE_SHA = '5048fa81e0b31454f78efe418c2e2d963e9b4ebc142fdd0ea589cb4855c906bc'
SCRIPT_SHA = 'c9b180f232c284ec6e24c9aadd406525834da159d550565ab59194daea8d7069'
COLOR = ('objects', 0, 'effects', 1, 'passes', 0, 'constantshadervalues', 'color')
RAW_BYTES = 3440 * 1440 * 4
PNG_BYTES = 16 << 20
LOG_BYTES = 8 << 20
CPU_FILE_BYTES = 64 << 20
GPU_FILE_BYTES = 1 << 30


def require(condition, message):
    if not condition:
        raise ValueError(message)


def pairs(items):
    result = {}
    for key, value in items:
        require(key not in result, 'duplicate JSON key')
        result[key] = value
    return result


DECODER = json.JSONDecoder(object_pairs_hook=pairs)


def at(value, path):
    for component in path:
        value = value[component]
    return value


def value_span(text, start, path):
    """Find one known JSON path without reserializing any surrounding numbers."""
    while text[start].isspace():
        start += 1
    if not path:
        return start, DECODER.raw_decode(text, start)[1]
    key, *tail = path
    opening = '{' if isinstance(key, str) else '['
    require(text[start] == opening, 'JSON path container mismatch')
    position, index = start + 1, 0
    while True:
        while text[position].isspace():
            position += 1
        require(text[position] not in '}]', 'missing JSON path')
        if isinstance(key, str):
            candidate, position = DECODER.raw_decode(text, position)
            while text[position].isspace():
                position += 1
            require(text[position] == ':', 'invalid object separator')
            position += 1
        else:
            candidate = index
        while text[position].isspace():
            position += 1
        if candidate == key:
            return value_span(text, position, tail)
        position = DECODER.raw_decode(text, position)[1]
        while text[position].isspace():
            position += 1
        require(text[position] == ',', 'missing JSON path')
        position += 1
        index += 1


def patch(data, path, replacement):
    """Replace one existing leaf, retaining all other original UTF-8 bytes."""
    text = data.decode('utf-8')
    original = DECODER.decode(text)
    expected = copy.deepcopy(original)
    parent = at(expected, path[:-1])
    require(path[-1] in parent if isinstance(parent, dict)
            else 0 <= path[-1] < len(parent), 'missing patch leaf')
    parent[path[-1]] = replacement
    start, end = value_span(text, 0, path)
    result = text[:start] + json.dumps(replacement, allow_nan=False) + text[end:]
    require(DECODER.decode(result) == expected, 'patch changed unrelated JSON')
    return result.encode('utf-8')


def checked(path, digest, limit):
    data = corpus.bounded_read(path, limit)
    require(corpus.sha(data) == digest, f'input identity mismatch: {path.name}')
    return data


def write_new(path, data, mode=0o600):
    with path.open('xb') as stream:
        stream.write(data)
    path.chmod(mode)


def inputs(args):
    project = checked(args.project / 'project.json', PROJECT_SHA, 1 << 20)
    package = checked(args.project / 'scene.pkg', PACKAGE_SHA, 8 << 20)
    scene = checked(args.scene_json, SCENE_SHA, 1 << 20)
    require({p.name for p in args.project.iterdir()} <= {
        'project.json', 'scene.pkg', 'preview.jpg', '.kirie-cache'},
        'original has unexpected loose inputs')
    source = at(DECODER.decode(scene.decode()), COLOR)['script'].encode()
    require(len(source) == 336 and corpus.sha(source) == SCRIPT_SHA, 'actual module mismatch')
    metadata = DECODER.decode(project.decode())
    require(at(metadata, ('general', 'properties', 'alpha', 'value')) == .25,
            'effective alpha changed')
    require(at(metadata, ('general', 'properties', 'tint', 'value')) is True,
            'effective tint changed')
    binaries = {}
    for name in ('app', 'worker', 'ffmpeg', 'timeout', 'bwrap'):
        path, digest = getattr(args, name), getattr(args, name + '_sha256')
        data = checked(path, digest, 512 << 20)
        info = path.stat()
        require(data[:4] == b'\x7fELF' and info.st_mode & 0o111
                and not info.st_mode & 0o6022 and info.st_uid in (0, os.getuid()),
                f'untrusted executable metadata: {name}')
        binaries[name] = data
    require(re.fullmatch(r'/dev/dri/renderD[0-9]+', str(args.render_node)) is not None
            and stat.S_ISCHR(args.render_node.stat().st_mode), 'explicit DRM render node required')
    provenance = corpus.bounded_read(args.provenance, 16 << 20)
    DECODER.decode(provenance.decode())
    require(args.assets.is_absolute() and args.assets.is_dir(), 'absolute assets directory required')
    return project, package, scene, binaries, provenance


def prepare(directory, project, package, scene):
    """Fresh, bounded private inputs. No external wallpaper bytes enter tracked files."""
    result = {}
    for group in ('base', 'disabled', 'alpha0'):
        metadata = project
        if group != 'base':
            key, value = ('tint', False) if group == 'disabled' else ('alpha', 0)
            metadata = patch(metadata, ('general', 'properties', key, 'value'), value)
        for label, rgb in (('original', None), ('red', [1, 0, 0]), ('cyan', [0, 1, 1])):
            path = directory / f'{group}-{label}'
            path.mkdir(mode=0o700)
            write_new(path / 'project.json', metadata)
            write_new(path / 'scene.pkg', package)
            if rgb is not None:
                write_new(path / 'scene.json', patch(scene, COLOR, rgb))
            result[group, label] = path
    path = directory / 'syntax'
    path.mkdir(mode=0o700)
    write_new(path / 'project.json', project)
    write_new(path / 'scene.pkg', package)
    write_new(path / 'scene.json', patch(scene, COLOR + ('script',), 'export function update( {'))
    result['syntax', 'original'] = path
    return result


def set_file_limit(policy):
    inherited = resource.getrlimit(resource.RLIMIT_FSIZE)
    cap = min(value for value in (policy, *inherited) if value != resource.RLIM_INFINITY)
    resource.setrlimit(resource.RLIMIT_FSIZE, (cap, cap))
    resource.setrlimit(resource.RLIMIT_CORE, (0, 0))


def file_limit():
    set_file_limit(CPU_FILE_BYTES)


def gpu_file_limit():
    # The read-only GPU namespace has no writable regular artifact destination.
    # This separate bound permits the observed anonymous Mesa memfd reservation.
    set_file_limit(GPU_FILE_BYTES)


def read_only_gpu_command(executable, project, assets, render_node, arguments):
    """One concrete capture namespace; no parent /proc, output mount or writable tmp."""
    command = [str(executable['bwrap']), '--unshare-user', '--unshare-pid', '--unshare-ipc',
               '--unshare-net', '--unshare-uts', '--die-with-parent', '--new-session', '--clearenv',
               '--ro-bind', '/usr', '/usr', '--ro-bind', '/etc', '/etc',
               '--ro-bind', '/sys', '/sys', '--symlink', 'usr/lib', '/lib',
               '--symlink', 'usr/lib64', '/lib64', '--proc', '/proc',
               '--tmpfs', '/dev', '--dev-bind', '/dev/null', '/dev/null',
               '--dev-bind', '/dev/urandom', '/dev/urandom']
    if render_node is not None:  # CPU sandbox control deliberately exposes no GPU.
        command += ['--dev-bind', str(render_node), str(render_node)]
    for source, target in ((executable['app'], '/app/engine'), (executable['worker'], '/app/worker'),
                           (project, '/project'), (assets, '/assets')):
        command += ['--ro-bind', str(source), target]
    command += ['--dir', '/tmp', '--dir', '/home', '--dir', '/run',
                '--remount-ro', '/dev', '--remount-ro', '/', '--cap-drop', 'ALL',
                '--setenv', 'HOME', '/home', '--setenv', 'TMPDIR', '/tmp',
                '--setenv', 'XDG_CACHE_HOME', '/home', '--setenv', 'LANG', 'C.UTF-8',
                '--setenv', 'PATH', '/usr/bin', '--chdir', '/', '--', *map(str, arguments)]
    return command


def collect_pipes(channels, deadline, counters):
    """Drain the two owned channels fairly; refuse bytes BEFORE regular-file writes."""
    with selectors.DefaultSelector() as selector:
        for name, reader, sink, cap in channels:
            os.set_blocking(reader.fileno(), False)
            counters[name] = dict(limit=cap, observed_bytes=0, stored_bytes=0, eof=False, overflow=False)
            selector.register(reader, selectors.EVENT_READ, (name, sink))
        while selector.get_map():
            remaining_time = deadline - time.monotonic()
            if remaining_time <= 0:
                raise subprocess.TimeoutExpired('bounded pipe collection', 0)
            for key, _ in selector.select(min(.05, remaining_time)):
                name, sink = key.data
                counter = counters[name]
                remaining = counter['limit'] - counter['stored_bytes']
                chunk = os.read(key.fileobj.fileno(), min(65536, remaining + 1))
                if not chunk:
                    counter['eof'] = True
                    selector.unregister(key.fileobj)
                    continue
                counter['observed_bytes'] += len(chunk)
                allowed = min(remaining, len(chunk))
                if allowed:
                    sink.write(chunk[:allowed])
                    counter['stored_bytes'] += allowed
                if allowed < len(chunk):
                    counter['overflow'] = True
                    raise ValueError(f'{name} pipe byte limit exceeded before persistence')


def run_command(argv, log, timeout_binary, seconds, records, *, png_channel=None):
    command = [str(timeout_binary), '--signal=TERM', '--kill-after=2s', str(seconds) + 's', *map(str, argv)]
    item = dict(argv=command, log_path=str(log), status='starting', returncode=None,
                exit_code=None, signal=None, direct_child_reaped=False,
                observed_process='GNU timeout supervisor; direct App wait status is not observed')
    # Append before opening/spawning/waiting: failed commands must survive in the
    # probe's finally-written summary, including the first non-script capture.
    records.append(item)
    failed = False
    child = None
    item['pipes'] = {}
    partial = None if png_channel is None else png_channel[2]
    item['file_limit_policy'] = CPU_FILE_BYTES if png_channel is None else GPU_FILE_BYTES
    item['inherited_file_limits'] = list(resource.getrlimit(resource.RLIMIT_FSIZE))

    def reaped(code):
        item.update(returncode=code, exit_code=code if code >= 0 else None,
                    signal=-code if code < 0 else None, direct_child_reaped=True)

    try:
        with ExitStack() as stack:
            stream = stack.enter_context(log.open('xb'))
            extra_fds = () if png_channel is None else (png_channel[1].fileno(),)
            child = subprocess.Popen(command, stdin=subprocess.DEVNULL, stdout=subprocess.PIPE,
                                     stderr=subprocess.STDOUT, close_fds=True, pass_fds=extra_fds,
                                     preexec_fn=file_limit if png_channel is None else gpu_file_limit)
            item['pid'] = child.pid
            try:
                if png_channel is not None:
                    png_channel[1].close()  # EOF depends only on the sandbox's owned writers.
                deadline = time.monotonic() + seconds + 4
                reader = stack.enter_context(child.stdout)
                channels = [('log', reader, stream, LOG_BYTES)]
                if png_channel is not None:
                    sink = stack.enter_context(partial.open('xb'))
                    channels.append(('png', png_channel[0], sink, PNG_BYTES))
                collect_pipes(channels, deadline, item['pipes'])
                code = child.wait(timeout=max(0, deadline - time.monotonic()))
                reaped(code)
            except BaseException:
                try:
                    child.kill()
                    reaped(child.wait(timeout=2))
                except (OSError, subprocess.SubprocessError) as cleanup_error:
                    item['cleanup_error'] = f'{type(cleanup_error).__name__}: {cleanup_error}'
                raise
        data = corpus.bounded_read(log, LOG_BYTES)
        item.update(log_sha256=corpus.sha(data), log_bytes=len(data))
        require(code not in (124, 125, 126, 127, 137) and code >= 0,
                'timeout/spawn/signal is not an expected rejection')
        item['status'] = 'exited'
        return item, data
    except BaseException as error:
        failed = True
        item.update(status='failed', error=f'{type(error).__name__}: {error}')
        if 'log_sha256' not in item:
            try:
                data = corpus.bounded_read(log, LOG_BYTES)
                item.update(log_sha256=corpus.sha(data), log_bytes=len(data))
            except (OSError, corpus.InventoryError) as log_error:
                item['log_error'] = f'{type(log_error).__name__}: {log_error}'
        raise
    finally:
        if partial is not None:
            item['partial_png_path'] = str(partial)
            if partial.exists():
                try:
                    data = corpus.bounded_read(partial, PNG_BYTES)
                    item.update(partial_png_bytes=len(data), partial_png_sha256=corpus.sha(data))
                except (OSError, corpus.InventoryError) as partial_error:
                    item['partial_png_error'] = f'{type(partial_error).__name__}: {partial_error}'
        # Publish even failed wait/spawn/signal evidence before unwinding to the
        # probe. A receipt-write error must not replace the original crash error.
        try:
            write_new(log.with_suffix('.command.json'), json.dumps(item, indent=2).encode() + b'\n')
        except OSError as receipt_error:
            item['receipt_error'] = f'{type(receipt_error).__name__}: {receipt_error}'
            if not failed:
                raise


def capture_command(executable, project, assets, render_node, png, epoch, worker, log, records):
    """GPU receives one writable pipe, never a writable regular artifact capability."""
    partial = png.with_suffix('.png.partial')
    require(not png.exists() and not partial.exists(), 'stale PNG output')
    read_fd, write_fd = os.pipe2(os.O_CLOEXEC)
    with os.fdopen(read_fd, 'rb', buffering=0) as reader, os.fdopen(write_fd, 'wb', buffering=0) as writer:
        arguments = ['/app/engine', 'capture', '/project', '--assets', '/assets',
                     '--output', f'/proc/self/fd/{writer.fileno()}', '--time', '0',
                     '--epoch-millis', str(epoch), '--size', '3440x1440']
        if worker:
            arguments += ['--script-worker', '/app/worker']
        command = read_only_gpu_command(executable, project, assets, render_node, arguments)
        return run_command(command, log, executable['timeout'], 12, records,
                           png_channel=(reader, writer, partial))


def verdict(code, png_exists, diagnostic, negative):
    if negative:
        require(code == 1 and not png_exists and diagnostic, 'negative control did not reject before output')
    else:
        require(code == 0 and png_exists, 'capture failed or omitted output')


def accept_png(item, png, log, negative):
    """Validate transport; final publication also requires successful RGBA decode."""
    partial = png.with_suffix('.png.partial')
    image = corpus.bounded_read(partial, PNG_BYTES)
    verdict(item['exit_code'], bool(image), negative in log if negative else False, negative)
    if negative:
        return None
    require(len(image) >= 24 and image[:8] == b'\x89PNG\r\n\x1a\n'
            and image[12:24] == b'IHDR\x00\x00\x0dp\x00\x00\x05\xa0'
            and image[-12:] == b'\x00\x00\x00\x00IEND\xaeB`\x82', 'incomplete/wrong-size PNG')
    require(not png.exists(), 'stale final PNG')
    return image


def compare(left, right):
    require(len(left) == RAW_BYTES and len(right) == RAW_BYTES, 'decoded RGBA extent mismatch')
    if left == right:
        return dict(equal=True, differing_components=0, first_mismatch=None)
    first = None
    count = 0
    for index, (a, b) in enumerate(zip(left, right)):
        if a != b:
            count += 1
            if first is None:
                first = dict(component=index, left=a, right=b)
    return dict(equal=count == 0, differing_components=count, first_mismatch=first)


def probe(args, loaded):
    project, package, scene, binaries, provenance = loaded
    args.output.mkdir(mode=0o700)
    report = dict(schema=1, status='running', threshold=0, scene_time=0, extent=[3440, 1440],
                  interpretation='SS integration, not an independent renderer/physics oracle or live pause proof',
                  provenance_sha256=corpus.sha(provenance), assets=str(args.assets),
                  provenance_policy='ENV/QA separately accept coherent build/transfer and immutable shared-assets receipts',
                  transport=dict(gpu_file_bytes=GPU_FILE_BYTES, cpu_file_bytes=CPU_FILE_BYTES,
                                 png_pipe_bytes=PNG_BYTES, log_pipe_bytes=LOG_BYTES, core_bytes=0,
                                 render_node=str(args.render_node), gpu_regular_artifacts='readonly namespace'),
                  commands=[], comparisons=[])
    try:
        executable = {}
        for name, data in binaries.items():
            path = args.output / name
            write_new(path, data, 0o500)
            executable[name] = path
        report['executables'] = {name: {'sha256': corpus.sha(data),
                                       'signature': list(corpus.signature(executable[name].stat()))}
                                 for name, data in binaries.items()}
        write_new(args.output / 'provenance.json', provenance)
        cases = prepare(args.output, project, package, scene)
        prepared = {}
        for path in cases.values():
            for file in path.iterdir():
                data = corpus.bounded_read(file, 8 << 20)
                prepared[str(file.relative_to(args.output))] = corpus.sha(data)
        report['prepared_inputs'] = prepared
        report['source_inputs'] = dict(project=PROJECT_SHA, package=PACKAGE_SHA, scene=SCENE_SHA,
                                       script=SCRIPT_SHA, script_bytes=336)
        raw = {}

        def capture(group, label, epoch, worker=True, negative=None):
            name = f'{group}-{label}-{epoch}' + ('-no-worker' if not worker and label == 'original' else '')
            png, rgba = args.output / (name + '.png'), args.output / (name + '.rgba')
            require(not png.exists() and not rgba.exists(), 'stale capture output')
            item, log = capture_command(executable, cases[group, label], args.assets, args.render_node,
                                        png, epoch, worker, args.output / (name + '.log'), report['commands'])
            image = accept_png(item, png, log, negative)
            if negative:
                return
            decode = [executable['ffmpeg'], '-nostdin', '-v', 'error', '-threads', '1', '-i',
                      png.with_suffix('.png.partial'),
                      '-frames:v', '1', '-f', 'rawvideo', '-pix_fmt', 'rgba', rgba]
            decoded, _ = run_command(decode, args.output / (name + '-decode.log'), executable['timeout'], 5,
                                     report['commands'])
            require(decoded['exit_code'] == 0, 'PNG decoder failed')
            pixels = corpus.bounded_read(rgba, RAW_BYTES)
            require(len(pixels) == RAW_BYTES, 'decoded RGBA extent mismatch')
            png.with_suffix('.png.partial').rename(png)
            item.update(png_sha256=corpus.sha(image), rgba_sha256=corpus.sha(pixels))
            raw[group, label, epoch] = rgba

        def pair(left, right, expected=True):
            result = compare(corpus.bounded_read(raw[left], RAW_BYTES), corpus.bounded_read(raw[right], RAW_BYTES))
            report['comparisons'].append(dict(left=left, right=right, expected_equal=expected, **result))
            require(result['equal'] == expected, 'exact pixel comparison failed')

        for epoch, label in ((0, 'red'), (5000, 'cyan'), (10000, 'red')):
            capture('base', label, epoch, worker=False)
            capture('base', 'original', epoch)
            pair(('base', 'original', epoch), ('base', label, epoch))
        pair(('base', 'original', 0), ('base', 'original', 10000))
        pair(('base', 'original', 0), ('base', 'cyan', 5000), False)
        pair(('base', 'original', 5000), ('base', 'red', 0), False)
        for group in ('disabled', 'alpha0'):
            capture(group, 'red', 0, worker=False)
            for epoch in (0, 5000, 10000):
                capture(group, 'original', epoch)
                pair((group, 'original', epoch), (group, 'red', 0))
        pair(('disabled', 'red', 0), ('alpha0', 'red', 0))
        capture('base', 'original', 0, worker=False, negative=b'explicit --script-worker')
        capture('syntax', 'original', 0, negative=b'initial scene script failed')
        # Recheck original and staged inputs before success. Verify the build separately.
        inputs(args)
        for relative, digest in prepared.items():
            checked(args.output / relative, digest, 8 << 20)
        for name, data in binaries.items():
            checked(executable[name], corpus.sha(data), 512 << 20)
            require(list(corpus.signature(executable[name].stat())) == report['executables'][name]['signature'],
                    'staged executable identity changed')
        report['status'] = 'comparisons_pass_cleanup_pending'
    except Exception as error:
        report.update(status='failed', error=f'{type(error).__name__}: {error}')
        raise
    finally:
        write_new(args.output / 'summary.json', json.dumps(report, indent=2).encode() + b'\n')
    return report


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    for name in ('project', 'scene-json', 'assets', 'output', 'provenance'):
        parser.add_argument('--' + name, type=Path, required=True)
    for name in ('app', 'worker', 'ffmpeg', 'timeout', 'bwrap'):
        parser.add_argument('--' + name, type=Path, required=True)
        parser.add_argument('--' + name + '-sha256', required=True)
    parser.add_argument('--render-node', type=Path, required=True)
    parser.add_argument('--run', action='store_true')
    args = parser.parse_args()
    require(args.output.is_absolute() and not args.output.exists(), 'output must be new absolute directory')
    loaded = inputs(args)
    if not args.run:
        print(json.dumps(dict(status='validated_not_run', source_sha256=SCRIPT_SHA,
                              native_gate='ENV coherent CPU/build acceptance required')))
        return
    print(json.dumps(probe(args, loaded)))


if __name__ == '__main__':
    try:
        main()
    except (ValueError, OSError, corpus.InventoryError, subprocess.SubprocessError) as error:
        print(f'probe failed: {error}', file=sys.stderr)
        sys.exit(1)
