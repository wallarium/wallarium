#!/usr/bin/env python3
"""Opt-in source-only codegen of the CEF API 13500 bindings from CEF 135; no CEF initialization or SDK download."""
from __future__ import annotations

import argparse
import ctypes
import hashlib
import json
import os
import pathlib
import shutil
import subprocess
import sys
import tarfile
import urllib.request

COMMIT = 'cbc1c5b766aec457ec3a565ea4c738bfc6066564'
API = 13500
API_HASH = '5b7c2284ed2542cf6212981d62ca9122fb2a4e88'
VERSION = '135.0.17+gcbc1c5b+chromium-135.0.7049.52'
# What the pinned source is, for its version header; the runtime is another build.
SOURCE_VERSION = {'cef_major': 135, 'cef_minor': 0, 'cef_patch': 17, 'cef_commit_number': 3166,
                  'chrome_major': 135, 'chrome_minor': 0, 'chrome_build': 7049, 'chrome_patch': 52}
BINDINGS_SHA256 = 'f2cb7cf681ccb7b50c9cf0666531c64288e437fab785a606c378f303630ad85d'
INPUTS = {
    'cef-source.tar.gz': {
        'url': f'https://codeload.github.com/chromiumembedded/cef/tar.gz/{COMMIT}',
        'bytes': 2493083,
        'sha256': 'f246cf83547f3acf4ad90c01dd5f522b430ce7b987e1aa3d750bdda276eea06f',
    },
    'net_error_list.h': {
        'url': 'https://raw.githubusercontent.com/chromium/chromium/135.0.7049.52/net/base/net_error_list.h',
        'bytes': 38724,
        'sha256': '4a0293e17f4668f73e8cccb24d59df67258e54a2c9a15a2000ad7019cbe37382',
    },
}


def digest(path: pathlib.Path) -> str:
    return hashlib.sha256(path.read_bytes()).hexdigest()


def write_json(path: pathlib.Path, value: object) -> None:
    path.write_text(json.dumps(value, indent=2) + '\n')


def checked_input(cache: pathlib.Path, name: str, offline: bool) -> pathlib.Path:
    spec = INPUTS[name]
    path = cache / name
    if not path.exists():
        if offline:
            raise RuntimeError(f'offline input missing: {path}')
        with urllib.request.urlopen(spec['url'], timeout=30) as response:
            data = response.read(spec['bytes'] + 1)
        if len(data) != spec['bytes'] or hashlib.sha256(data).hexdigest() != spec['sha256']:
            raise RuntimeError(f'download length/checksum mismatch: {name}')
        path.write_bytes(data)
    if path.stat().st_size != spec['bytes'] or digest(path) != spec['sha256']:
        raise RuntimeError(f'cached input length/checksum mismatch: {path}')
    return path


def query_runtime(runtime: pathlib.Path) -> dict:
    # Exact declarations: COMMIT include/cef_api_hash.h:123,128 and
    # include/cef_version_info.h:54. The library is explicitly selected trusted
    # native code. There are no structs/callbacks/init calls. Returned strings
    # are NUL-terminated library-owned constants, not freed by this process.
    lib = ctypes.CDLL(str(runtime))
    lib.cef_api_hash.argtypes = [ctypes.c_int, ctypes.c_int]
    lib.cef_api_hash.restype = ctypes.c_char_p
    lib.cef_api_version.argtypes = []
    lib.cef_api_version.restype = ctypes.c_int
    lib.cef_version_info.argtypes = [ctypes.c_int]
    lib.cef_version_info.restype = ctypes.c_int
    result = {}
    # First CEF call configures the exact explicit API in this owned process.
    for entry, name in [(0, 'platform_hash'), (2, 'commit_hash')]:
        value = lib.cef_api_hash(API, entry)
        result[name] = None if value is None else value.decode('ascii')
    # A later CEF keeps the hash of an API version it still supports.
    if result['platform_hash'] != API_HASH:
        raise RuntimeError(f'installed CEF does not provide API {API}')
    result['api_version'] = lib.cef_api_version()
    names = ['cef_major', 'cef_minor', 'cef_patch', 'cef_commit_number',
             'chrome_major', 'chrome_minor', 'chrome_build', 'chrome_patch']
    values = [lib.cef_version_info(i) for i in range(8)]
    if result['api_version'] != API:
        raise RuntimeError('installed CEF selected another API version')
    result['version'] = dict(zip(names, values, strict=True))
    return result


def run(command: list[str], *, timeout: int, log: pathlib.Path, env=None) -> None:
    with log.open('w') as output:
        subprocess.run(command, check=True, timeout=timeout, stdout=output,
                       stderr=subprocess.STDOUT, env=env)


def prepare_headers(source: pathlib.Path, net_errors: pathlib.Path, clang: str) -> dict:
    # All imported generator/hash code comes from the checked official archive.
    sys.path.insert(0, str(source / 'tools'))
    from cef_parser import obj_header
    from make_capi_header import write_capi_header
    from make_api_versions_header import make_api_versions_header
    from make_gypi_file import make_gypi_file
    from make_config_header import write_config_header
    import make_version_header
    import clang_util
    from cef_api_hash import CefApiHasher

    header = obj_header()
    header.set_root_directory(str(source / 'include'))
    header.add_directory(str(source / 'include'),
                         ['cef_api_hash.h', 'cef_application_mac.h', 'cef_version_info.h'])
    header.add_directory(str(source / 'include/test'))
    header.add_directory(str(source / 'include/views'))
    filenames = sorted(header.get_file_names())
    for filename in filenames:
        path, contents = write_capi_header(header, str(source / 'include/capi'), filename)
        contents = contents.replace('$$HASH$$', hashlib.sha1(contents.encode()).hexdigest(), 1)
        output = pathlib.Path(path)
        output.parent.mkdir(parents=True, exist_ok=True)
        output.write_text(contents)
    versions = json.loads((source / 'cef_api_versions.json').read_text())
    (source / 'include/cef_api_versions.h').write_text(make_api_versions_header(versions))
    (source / 'cef_paths.gypi').write_text(make_gypi_file(header))
    # Exact Chromium input replaces the source-only shim as CEF packager does.
    shutil.copyfile(net_errors, source / 'include/base/internal/cef_net_error_list.h')
    gn_config = source / 'client-args.gn'
    gn_config.write_text('target_cpu="x64"\n')
    write_config_header(str(source / 'include/cef_config.h'), str(gn_config))

    # Official version template needs Chromium checkout/git history only for
    # metadata. Supply the pinned constants of that commit instead.
    v = SOURCE_VERSION
    class VerifiedVersion:
        def get_version_string(self):
            return VERSION
        def get_cef_commit_components(self):
            return {'HASH': COMMIT, 'NUMBER': v['cef_commit_number']}
        def get_version_parts(self):
            return {key.upper(): v['cef_' + key] for key in ['major', 'minor', 'patch']}
        def get_chrome_version_components(self):
            return {key.upper(): v['chrome_' + key] for key in ['major', 'minor', 'build', 'patch']}
    make_version_header.VersionFormatter = VerifiedVersion
    make_version_header.get_year = lambda: '2025'
    make_version_header.write_version_header(str(source / 'include/cef_version.h'))

    # Only override executable location, not official parser/hash logic.
    clang_util.clang_exe = clang
    actual = CefApiHasher(str(source / 'include'), None).calculate(str(API), [])
    expected = versions['hashes'][str(API)]
    if any(actual[key] != expected[key] for key in actual) or actual['linux'] != API_HASH:
        raise RuntimeError(f'generated API hash mismatch: {actual}')
    return {'api_version': API, 'generated_capi_count': len(filenames),
            'recomputed': actual, 'expected': expected, 'match': True}


def main() -> None:
    # Private subprocess entry point isolates native loading with a 10s parent timeout.
    if len(sys.argv) == 3 and sys.argv[1] == '--query-runtime':
        print(json.dumps(query_runtime(pathlib.Path(sys.argv[2]).resolve())))
        return
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--runtime', type=pathlib.Path, required=True,
                        help='explicit trusted exact libcef shared object (read-only)')
    parser.add_argument('--cache', type=pathlib.Path, default=pathlib.Path('.local/web-cef'),
                        help='ignored writable cache, default relative to current project root')
    parser.add_argument('--output', type=pathlib.Path,
                        help='generated Rust output; default CACHE/cef_api13500_linux.rs')
    parser.add_argument('--cargo', default='cargo', help='existing Cargo executable; wrap this script with tools/dev for repository PATH setup')
    parser.add_argument('--clang', default=shutil.which('clang'), help='Clang executable used for official hash/C layout checks')
    parser.add_argument('--offline', action='store_true', help='require cached source inputs and Cargo dependencies')
    args = parser.parse_args()
    if sys.platform != 'linux' or not args.clang:
        parser.error('Linux and an existing clang executable are required')
    bundle = pathlib.Path(__file__).resolve().parent
    cache = args.cache.resolve()
    cache.mkdir(parents=True, exist_ok=True)
    runtime = args.runtime.resolve(strict=True)
    output = (args.output or cache / 'cef_api13500_linux.rs').resolve()
    output.parent.mkdir(parents=True, exist_ok=True)
    abi = json.loads(subprocess.check_output(
        [sys.executable, str(pathlib.Path(__file__).resolve()), '--query-runtime', str(runtime)],
        timeout=10, text=True))
    write_json(cache / 'installed-abi.json', abi)
    archive_path = checked_input(cache, 'cef-source.tar.gz', args.offline)
    net_errors = checked_input(cache, 'net_error_list.h', args.offline)
    with tarfile.open(archive_path) as archive:
        members = archive.getmembers()
        if len(members) > 4096 or sum(item.size for item in members) > 32 * 1024 * 1024:
            raise RuntimeError('source archive extraction limit exceeded')
        archive.extractall(cache, members=members, filter='data')
    source = cache / f'cef-{COMMIT}'
    clang = pathlib.Path(shutil.which(args.clang) or args.clang).resolve(strict=True)
    if any(char.isspace() for char in str(clang)):
        parser.error('official CEF hash adapter requires a clang executable path without whitespace')
    hashes = prepare_headers(source, net_errors, str(clang))
    write_json(cache / 'generated-hash.json', hashes)
    write_json(cache / 'source-provenance.json', INPUTS)

    c_probe = cache / 'layout-probe'
    run([args.clang, '-std=c11', '-Werror', f'-DCEF_API_VERSION={API}',
         f'-I{source}', str(bundle / 'layout.c'), '-o', str(c_probe)],
        timeout=30, log=cache / 'c-layout-build.log')
    run([str(c_probe)], timeout=5, log=cache / 'c-layout.json')
    generator = cache / 'isolated-generator'
    (generator / 'src').mkdir(parents=True, exist_ok=True)
    for template, target in [('Cargo.template.toml', 'Cargo.toml'), ('Cargo.lock', 'Cargo.lock'),
                             ('generator.rs', 'src/main.rs')]:
        shutil.copyfile(bundle / template, generator / target)
    cargo_flags = ['--locked'] + (['--offline'] if args.offline else [])
    run([args.cargo, 'run', *cargo_flags, '--manifest-path', str(generator / 'Cargo.toml'),
         '--', str(source), str(output)], timeout=300, log=cache / 'bindgen-build.log',
        env=dict(os.environ, CARGO_TARGET_DIR=str(generator / 'target')))
    output_hash = digest(output)
    if output_hash != BINDINGS_SHA256:
        raise RuntimeError(f'generated binding checksum differs: {output_hash}; review output/toolchain, do not silently update reference')

    smoke = cache / 'isolated-smoke'
    (smoke / 'src').mkdir(parents=True, exist_ok=True)
    for template, target in [('Smoke.template.toml', 'Cargo.toml'), ('Smoke.lock', 'Cargo.lock'),
                             ('smoke.rs', 'src/main.rs')]:
        shutil.copyfile(bundle / template, smoke / target)
    shutil.copyfile(output, smoke / 'src/bindings.rs')
    run([args.cargo, 'build', *cargo_flags, '--manifest-path', str(smoke / 'Cargo.toml')],
        timeout=300, log=cache / 'rust-layout-build.log',
        env=dict(os.environ, CARGO_TARGET_DIR=str(smoke / 'target')))
    run([str(smoke / 'target/debug/local-cef-binding-smoke'), str(runtime)],
        timeout=10, log=cache / 'rust-layout.log')
    result = {'bindings_sha256': output_hash, 'api_version': API,
              'platform_hash': API_HASH, 'commit': COMMIT,
              'rust_c_layout_smoke': 'PASS', 'runtime_guard': 'PASS (no initialization)'}
    write_json(cache / 'result.json', result)
    print(json.dumps(result, indent=2))


if __name__ == '__main__':
    main()
