#!/usr/bin/env python3
"""Repository preparation gates. No engine or GPU correctness is implied."""
import argparse
import hashlib
import json
import os
from pathlib import Path
import re
import shutil
import subprocess
import sys
import tempfile
import tomllib

ROOT = Path(__file__).resolve().parents[1]


def run(args, cwd=ROOT, capture=False, timeout=600):
    return subprocess.run(args, cwd=cwd, check=True, text=True,
                          capture_output=capture, timeout=timeout)


def digest(path):
    with path.open('rb') as stream:
        return hashlib.file_digest(stream, 'sha256').hexdigest()


def safe_path(root, name):
    if not isinstance(name, str) or not name or Path(name).is_absolute():
        raise ValueError(f'invalid relative path: {name!r}')
    if '..' in Path(name).parts:
        raise ValueError(f'parent traversal: {name}')
    path = (root / name).resolve()
    if not path.is_relative_to(root.resolve()):
        raise ValueError(f'path escapes root: {name}')
    return path


def validate_corpus(data, root, require_all=False, verify_files=False):
    if not isinstance(data, dict) or data.get('schema_version') != 1 or not isinstance(data.get('cases'), list):
        raise ValueError('expected schema_version=1 and cases array')
    ids, kinds = set(), set()
    for case in data['cases']:
        if not isinstance(case, dict):
            raise ValueError('case must be an object')
        ident = case.get('id', '')
        if not isinstance(ident, str) or not re.fullmatch(r'[a-z0-9][a-z0-9-]*', ident) or ident in ids:
            raise ValueError(f'invalid or duplicate case id: {ident}')
        ids.add(ident)
        kind = case.get('kind')
        if kind not in ('scene', 'video', 'web'):
            raise ValueError(f'invalid kind: {kind}')
        kinds.add(kind)
        if not isinstance(case.get('source'), str) or not case['source'].strip():
            raise ValueError(f'{ident}: source required')
        scenarios = case.get('scenarios')
        if not isinstance(scenarios, list) or not scenarios or not all(isinstance(s, str) and s.strip() for s in scenarios):
            raise ValueError(f'{ident}: scenarios required')
        files = case.get('files')
        if not isinstance(files, dict) or not files or case.get('entrypoint') not in files:
            raise ValueError(f'{ident}: files must contain entrypoint')
        for name, expected in files.items():
            path = safe_path(root, name)
            if not isinstance(expected, str) or not re.fullmatch(r'[0-9a-f]{64}', expected):
                raise ValueError(f'{ident}: invalid SHA256 for {name}')
            if verify_files and (not path.is_file() or digest(path) != expected):
                raise ValueError(f'{ident}: missing or changed file: {name}')
    if require_all and kinds != {'scene', 'video', 'web'}:
        raise ValueError(f'corpus incomplete; present: {sorted(kinds)}')
    return len(ids)


def doctor():
    report = {'platform': sys.platform, 'python': sys.version.split()[0],
              'session': os.environ.get('XDG_SESSION_TYPE', 'unknown'),
              'desktop': os.environ.get('XDG_CURRENT_DESKTOP', 'unknown'),
              'tools': {}, 'libraries': {}}
    for name in ['git', 'cc', 'c++', 'clang', 'rustup', 'rustc', 'cargo', 'rust-analyzer', 'cmake', 'ninja', 'pkg-config',
                 'glxinfo', 'vulkaninfo', 'wayland-info', 'perf', 'heaptrack']:
        report['tools'][name] = bool(shutil.which(name))
    for name in ['gl', 'egl', 'wayland-client', 'x11', 'mpv', 'libavcodec', 'libpulse']:
        try:
            report['libraries'][name] = run(['pkg-config', '--modversion', name], capture=True).stdout.strip()
        except (OSError, subprocess.CalledProcessError):
            report['libraries'][name] = None
    print(json.dumps(report, indent=2))


def native():
    """Compile, link and run a disposable C++ program using CMake and Ninja."""
    (ROOT / '.local').mkdir(exist_ok=True)
    with tempfile.TemporaryDirectory(prefix='native-probe-', dir=ROOT / '.local') as tmp:
        path = Path(tmp)
        (path / 'CMakeLists.txt').write_text(
            'cmake_minimum_required(VERSION 3.20)\n'
            'project(native_probe LANGUAGES C CXX)\n'
            'add_executable(native_probe main.cpp)\n'
            'target_compile_features(native_probe PRIVATE cxx_std_17)\n')
        (path / 'main.cpp').write_text(
            '#include <iostream>\n'
            'int main() { std::cout << "native linker works\\n"; }\n')
        run(['cmake', '-S', str(path), '-B', str(path / 'build'), '-G', 'Ninja'])
        run(['cmake', '--build', str(path / 'build')])
        result = run([str(path / 'build/native_probe')], capture=True)
        if result.stdout != 'native linker works\n':
            raise ValueError('unexpected native probe output')
    print('PASS C/C++ configuration, Ninja build and executable linkage')


def cargo_gates():
    for args in [
        ['fmt', '--all', '--check'],
        ['clippy', '--workspace', '--all-targets', '--all-features', '--locked', '--', '-D', 'warnings'],
        ['nextest', 'run', '--workspace', '--all-features', '--locked', '--no-fail-fast'],
    ]:
        print('+ cargo ' + ' '.join(args), flush=True)
        run(['cargo', *args], timeout=3600)


def toolchain():
    version = tomllib.loads((ROOT / 'rust-toolchain.toml').read_text())['toolchain']['channel']
    actual = run(['rustc', '--version'], capture=True).stdout.split()[1]
    if actual != version:
        raise ValueError(f'Rust version mismatch: {actual} != {version}')
    with tempfile.TemporaryDirectory(prefix='toolchain-probe-', dir=ROOT / '.local') as tmp:
        path = Path(tmp)
        (path / 'src').mkdir()
        (path / 'Cargo.toml').write_text('[package]\nname = "toolchain-probe"\nversion = "0.0.0"\nedition = "2024"\n[workspace]\n')
        (path / 'src/lib.rs').write_text('//! Disposable toolchain probe, not an engine test.\n#[test]\nfn linker_and_test_runner_work() {\n    assert_eq!(std::env::consts::OS, "linux");\n}\n')
        run(['cargo', 'generate-lockfile', '--offline'], cwd=path)
        run(['cargo', 'fmt', '--check'], cwd=path)
        run(['cargo', 'clippy', '--', '-D', 'warnings'], cwd=path)
        run(['cargo', 'test'], cwd=path)
    print('PASS toolchain probe')


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('command', choices=['doctor', 'check', 'corpus', 'toolchain', 'native', 'rust'])
    parser.add_argument('--manifest', type=Path, default=ROOT / 'fixtures/corpus.json')
    parser.add_argument('--root', type=Path, default=ROOT / '.local/corpus')
    parser.add_argument('--require-all', action='store_true')
    args = parser.parse_args()
    if args.command == 'doctor':
        doctor()
    elif args.command == 'native':
        native()
    elif args.command in ('corpus', 'check'):
        count = validate_corpus(json.loads(args.manifest.read_text()), args.root,
                                args.require_all, args.command == 'corpus')
        print(f'PASS corpus manifest ({count} cases); this is not a playback result')
        if args.command == 'check':
            run([sys.executable, '-m', 'unittest', 'discover', '-s', 'tools/tests', '-v'])
    elif args.command == 'toolchain':
        (ROOT / '.local').mkdir(exist_ok=True)
        toolchain()
    elif args.command == 'rust':
        if not (ROOT / 'Cargo.toml').is_file():
            raise ValueError('Cargo.toml is missing')
        if not (ROOT / 'Cargo.lock').is_file():
            raise ValueError('Cargo.lock must be generated and checked in')
        cargo_gates()


if __name__ == '__main__':
    os.environ['PATH'] = os.pathsep.join([str(ROOT / '.local/build-tools/bin'),
                                        str(Path.home() / '.cargo/bin'), os.environ.get('PATH', '')])
    os.environ['RUSTDOCFLAGS'] = '-D warnings'
    try:
        main()
    except (ValueError, OSError, subprocess.SubprocessError, KeyError, TypeError) as error:
        print(f'FAIL: {error}', file=sys.stderr)
        sys.exit(1)

