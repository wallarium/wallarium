#!/usr/bin/env python3
"""Check dependencies, process launches, thread sleeps, test-only fields and branches,
GPU queue use and version references. Warn about Rust code size.
"""

import argparse
from bisect import bisect_left
from collections.abc import Iterable
from dataclasses import dataclass, replace
from pathlib import Path
import re
import subprocess
import sys
import tomllib

sys.path.insert(0, str(Path(__file__).resolve().parent))
from package import PackageError
from package_engine import wlr_control_desired, wlr_control_protocol


CONFIG_PATH = "tools/arch_check.toml"
COUNTED_CHECKS = {"sleep", "cfg-test"}
EXCEPTION_CHECKS = {"spawn", "constants", "gpu-queue"} | COUNTED_CHECKS
EXCEPTION_FIELDS = {"check", "path", "reason", "debt"}
MAX_FILE_LINES = 1500
MAX_FUNCTION_LINES = 150
MAX_STRUCT_FIELDS = 25

PROTOCOL_DIR = "crates/wlr-control/src/protocol"
MANAGER_RUNTIME = "crates/wlr-app/src/manager_runtime.rs"
DOC_PROTOCOL = re.compile(
    r'\bпротокол[а-яё]*(?:\s+управления)?(?:\s+manager)?\s*(?:—|,|:)?\s*v?(\d+)\b'
    r'|"protocol"\s*:\s*(\d+)'
    r'|"supported"\s*:\s*\{\s*"min"\s*:\s*(\d+)\s*,\s*"max"\s*:\s*(\d+)',
    re.IGNORECASE,
)
DOC_DESIRED = re.compile(r'\{\s*"version"\s*:\s*(\d+)\s*,\s*"(?:assignments|wallpapers|manager)"')
INNER_DOC = re.compile(r"^[ \t]*//![^\n]*", re.MULTILINE)
COMMENT_PROTOCOL = re.compile(r"\b(?:protocol|version)\s+v?(\d+)\b|(?<![/\w-])v(\d+)\b", re.IGNORECASE)
TEST_PROTOCOL = re.compile(r"^control_v(\d+)")
HELP_DECLARATION = re.compile(r"^[ \t]*const[ \t]+HELP\s*:\s*&str\s*=\s*", re.MULTILINE)
HELP_PROTOCOL = re.compile(r"\bcontrol protocol (\d+)\b")
HELP_DESIRED = re.compile(r'desired\.json\s+(?:\{\s*\\?"version\\?"\s*:\s*|version\s+)(\d+)\b')

TOML_KEY = r'''(?:[\w-]+|"(?:\\.|[^"\\])*"|'[^']*')'''
TOML_ASSIGNMENT = re.compile(rf"\s*({TOML_KEY}(?:\s*\.\s*{TOML_KEY})*)\s*=")

RUST_NON_CODE = re.compile(
    r'//[^\n]*|/\*|\b(?:br|cr|r)(?P<hashes>\#*)".*?"(?P=hashes)'
    r'|"(?:\\.|[^"\\])*"'
    r"|'(?:\\(?:u\{[\da-fA-F_]+\}|x[\da-fA-F]{2}|[^\n])|[^'\\\n])'",
    re.DOTALL,
)
BLOCK_COMMENT_MARKER = re.compile(r"/\*|\*/")
TEST_MODULE = re.compile(
    r"^#\[cfg\(test\)\][ \t]*\n?"
    r"(?P<attributes>(?:^#\[[^\n]*\][ \t]*\n|^[ \t]*\n)*)"
    r"(?:pub(?:\([^\n)]*\))?[ \t]+)?mod[ \t]+(?P<name>\w+)[ \t]*(?P<end>[{;])",
    re.MULTILINE,
)
MODULE_PATH = re.compile(r'^#\[path\s*=\s*"([^"]+)"\s*\]', re.MULTILINE)
RUST_BRACE = re.compile(r"[{}]")

COMMAND_TYPE = r"(?:(?:std\s*::\s*)?process\s*::\s*)?Command"
COMMAND_NAME = re.compile(
    rf"\b(\w+)\s*:\s*(?:&\s*(?:'\w+\s+)?(?:mut\s+)?)?{COMMAND_TYPE}\b(?!\s*::)"
)
COMMAND_USE = re.compile(
    r"\bprocess\s*::\s*(?:Command\b|\{[^}]*\bCommand\b|\*)|\bCommand\s*::\s*new\b"
)
COMMAND_FACTORY = re.compile(r"\bfn\s+(\w+)\b[^{;]*?->([^{;]*)")
RETURN_TYPE_END = re.compile(r"\bwhere\b")
COMMAND_WORD = re.compile(r"\bCommand\b")
RUN_METHOD = re.compile(r"\.\s*(?:spawn|output|status)\s*\(\s*\)")
RUST_TOKEN = re.compile(r"::|\w+|[^\s]")
BRACKETS = {")": "(", "]": "[", "}": "{"}
RUST_VISIBILITY = r"(?:pub(?:\([^\n)]*\))?\s+)?"
# What types cannot keep from the queue: an instance or queue of wgpu's own type,
# buffer mappings (wgpu submits the staged writes of the buffer) with the helpers
# that map inside, and the raw device, which reaches the queue directly.
GPU_QUEUE_USE = re.compile(
    r"\bwgpu\s*::\s*(?:Instance|Queue)\b|\buse\s+wgpu\s*::\s*\{[^;]*\b(?:Instance|Queue)\b"
    r"|\b(?:StagingBelt|DownloadBuffer|map_async|raw_queue|get_device_queue2?|queue_submit2?"
    r"|queue_present|queue_bind_sparse|queue_wait_idle|device_wait_idle|wait_for_idle)\b"
)
SLEEP_CALL = re.compile(r"\b(?:std\s*::\s*)?thread\s*::\s*sleep\s*\(")
CFG_TEST = re.compile(r"#\[cfg\((?:test|not\(test\))\)\]")
TEST_SEAM = re.compile(
    rf"\s*(?:#\[[^\]\n]*\]\s*)*(?:let\b|{RUST_VISIBILITY}(?:r#)?\w+\s*:(?!:)|[a-z_]\w*\s*[,}}])"
)
RUST_FUNCTION = re.compile(
    rf"^(?P<indent>[ \t]*){RUST_VISIBILITY}(?:(?:const|async|unsafe|extern)\s+)*"
    r"(?P<fn>fn)\s+(?P<name>(?:r#)?\w+)", re.MULTILINE,
)
RUST_STRUCT = re.compile(rf"^[ \t]*{RUST_VISIBILITY}struct\s+(\w+)[^;{{(]*\{{", re.MULTILINE)
RUST_FIELD = re.compile(rf"^[ \t]*{RUST_VISIBILITY}(?:r#)?\w+\s*:(?!:)")
RUST_DELIMITER = re.compile(r"[()\[\]{};]")


@dataclass(frozen=True)
class Violation:
    path: str
    line: int
    check: str
    message: str

    def __str__(self):
        return f"{self.path}:{self.line}: {self.check}: {self.message}"


@dataclass(frozen=True)
class Exemption:
    line: int
    count: int | None


@dataclass(frozen=True)
class Config:
    deps: dict[str, list[str]]
    dep_lines: dict[tuple[str | int, ...], int]
    exceptions: dict[tuple[str, str], Exemption]


class ConfigError(Exception):
    """The tree could not be checked with the supplied configuration."""


def _root() -> Path:
    """Use the current Git worktree, falling back to this script's tree."""
    try:
        out = subprocess.run(
            ["git", "rev-parse", "--show-toplevel"], check=True,
            capture_output=True, text=True,
        ).stdout.strip()
        if out:
            return Path(out)
    except (OSError, subprocess.CalledProcessError):
        pass
    return Path(__file__).resolve().parent.parent


def read_source(root: Path, path: str) -> str:
    try:
        return (root / path).read_text(encoding="utf-8")
    except (OSError, UnicodeError) as error:
        raise ConfigError(f"{path}: {error}") from error


def read_toml(root: Path, path: str) -> tuple[str, dict]:
    source = read_source(root, path)
    try:
        return source, tomllib.loads(source)
    except tomllib.TOMLDecodeError as error:
        raise ConfigError(f"{path}: {error}") from error


def toml_key_path(data: dict) -> tuple[str, ...]:
    """Read the nesting from a parsed TOML header or a single assignment."""
    keys = []
    while isinstance(data, dict) and data:
        key, data = next(iter(data.items()))
        keys.append(key)
    return tuple(keys)


def toml_key_lines(source: str) -> dict[tuple[str | int, ...], int]:
    """Locate keys in the usual TOML table and assignment forms.

    An element of an array of tables is keyed by its array path and its
    zero-based index, and located at its [[header]] line.
    """
    section = ()
    locations = {}
    array_lengths = {}
    for number, line in enumerate(source.splitlines(), 1):
        line = line.lstrip()
        if line.startswith("["):
            try:
                section = toml_key_path(tomllib.loads(line))
            except tomllib.TOMLDecodeError:
                continue
            if line.startswith("[["):
                index = array_lengths.get(section, 0)
                array_lengths[section] = index + 1
                section += (index,)
            keys = section
        else:
            assignment = TOML_ASSIGNMENT.match(line)
            if not assignment:
                continue
            try:
                keys = section + toml_key_path(tomllib.loads(f"{assignment[1]} = true"))
            except tomllib.TOMLDecodeError:
                continue
        for depth in range(1, len(keys) + 1):
            locations.setdefault(keys[:depth], number)
    return locations


def load_config(root: Path) -> Config:
    source, data = read_toml(root, CONFIG_PATH)
    unknown = data.keys() - {"deps", "exception"}
    if unknown:
        raise ConfigError(f"{CONFIG_PATH}: unknown keys: {', '.join(sorted(unknown))}")
    deps = data.get("deps")
    if not isinstance(deps, dict) or any(
        not isinstance(targets, list) or not all(isinstance(target, str) for target in targets)
        for targets in deps.values()
    ):
        raise ConfigError(f"{CONFIG_PATH}: [deps] must map crate names to lists of strings")

    entries = data.get("exception", [])
    if not isinstance(entries, list):
        raise ConfigError(f"{CONFIG_PATH}: exceptions must be an array of tables")
    locations = toml_key_lines(source)
    exceptions = {}
    for index, entry in enumerate(entries):
        label = f"{CONFIG_PATH}: exception {index + 1}"
        line = locations.get(("exception", index))
        if not isinstance(entry, dict) or line is None:
            raise ConfigError(f"{label} must be written as an [[exception]] table")
        unknown = entry.keys() - EXCEPTION_FIELDS - {"count"}
        if unknown:
            raise ConfigError(f"{label} has unknown keys: {', '.join(sorted(unknown))}")
        for field in sorted(EXCEPTION_FIELDS):
            if not isinstance(entry.get(field), str) or not entry[field].strip():
                raise ConfigError(f"{label} requires a non-empty {field}")
        check, path = entry["check"], entry["path"]
        if check == "deps":
            raise ConfigError(
                f"{label} cannot exempt deps; edges are changed in [deps] together "
                "with docs/architecture.md"
            )
        if check not in EXCEPTION_CHECKS:
            raise ConfigError(f"{label} has unknown check {check!r}")
        count = entry.get("count")
        if check in COUNTED_CHECKS:
            if not isinstance(count, int) or isinstance(count, bool) or count <= 0:
                raise ConfigError(f"{label} requires a positive integer count")
        elif "count" in entry:
            raise ConfigError(f"{label}: count is only for sleep and cfg-test")
        key = check, path
        if key in exceptions:
            raise ConfigError(f"{label} duplicates the {check} exception for {path}")
        exceptions[key] = Exemption(line, count)
    return Config(deps, locations, exceptions)


def manifest_table(data: dict, key: str, path: str) -> dict:
    table = data.get(key, {})
    if not isinstance(table, dict):
        raise ConfigError(f"{path}: expected a {key} table")
    return table


def check_deps(root: Path, config: Config) -> list[Violation]:
    violations = []
    crates = {}
    seen = set()
    for manifest in sorted((root / "crates").glob("*/Cargo.toml")):
        path = manifest.relative_to(root).as_posix()
        source, data = read_toml(root, path)
        package = manifest_table(data, "package", path)
        if not isinstance(package.get("name"), str):
            raise ConfigError(f"{path}: expected a package name")
        name = package["name"]
        crates[name] = path
        sections = [(("dependencies",), manifest_table(data, "dependencies", path))]
        targets = manifest_table(data, "target", path)
        for cfg in targets:
            target = manifest_table(targets, cfg, path)
            dependencies = manifest_table(target, "dependencies", path)
            sections.append((("target", cfg, "dependencies"), dependencies))
        locations = toml_key_lines(source)
        for section, dependencies in sections:
            for key, value in dependencies.items():
                dependency = value.get("package", key) if isinstance(value, dict) else key
                if not isinstance(dependency, str):
                    raise ConfigError(f"{path}: the package name for {key!r} must be a string")
                if not dependency.startswith("wlr-") or dependency == name:
                    continue
                seen.add((name, dependency))
                if dependency not in config.deps.get(name, []):
                    where = f" [target.{section[1]}]" if section[0] == "target" else ""
                    violations.append(Violation(
                        path, locations.get((*section, key), 1), "deps",
                        f"{name} -> {dependency} is not an allowed edge{where} "
                        "(docs/architecture.md, dependency rules)",
                    ))

    for name, targets in config.deps.items():
        line = config.dep_lines.get(("deps", name), 1)
        if name not in crates:
            violations.append(Violation(
                CONFIG_PATH, line, "deps",
                f"crate {name} has no manifest in crates/; update the table and docs/architecture.md",
            ))
            continue
        for dependency in targets:
            if (name, dependency) not in seen:
                violations.append(Violation(
                    CONFIG_PATH, line, "deps",
                    f"allowed edge {name} -> {dependency} is not in {crates[name]}; "
                    "update the table and docs/architecture.md",
                ))
    return violations


def blank(text: str) -> str:
    """Preserve offsets and line breaks while hiding non-code text."""
    return re.sub(r"[^\n]+", lambda match: " " * len(match[0]), text)


def rust_code(text: str) -> str:
    parts = []
    end = 0
    while match := RUST_NON_CODE.search(text, end):
        parts.append(text[end:match.start()])
        end = match.end()
        if match[0] == "/*":
            depth = 1
            for marker in BLOCK_COMMENT_MARKER.finditer(text, end):
                depth += 1 if marker[0] == "/*" else -1
                if depth == 0:
                    end = marker.end()
                    break
            else:
                end = len(text)
        parts.append(blank(text[match.start():end]))
    parts.append(text[end:])
    return "".join(parts)


def braced_end(code: str, opening: int) -> int | None:
    """Return the offset just after the closing brace of a Rust code block."""
    depth = 1
    for brace in RUST_BRACE.finditer(code, opening + 1):
        depth += 1 if brace[0] == "{" else -1
        if depth == 0:
            return brace.end()
    return None


def production_source(text: str, path: Path) -> tuple[str, set[Path]]:
    """Hide top-level #[cfg(test)] modules and collect their external files.

    The attribute starts in column zero. The module declaration may follow
    on the same line or start in column zero on a later line, as in rustfmt output.
    """
    code = rust_code(text)
    parts = []
    external = set()
    end = 0
    for module in TEST_MODULE.finditer(code):
        if module.start() < end:
            continue
        if module["end"] == ";":
            path_attr = MODULE_PATH.search(text, *module.span("attributes"))
            if path_attr:
                external.add((path.parent / path_attr[1]).resolve())
            else:
                directory = path.parent
                if path.name not in {"lib.rs", "main.rs", "mod.rs"}:
                    directory /= path.stem
                name = module["name"]
                external.update((directory / f"{name}.rs", directory / name / "mod.rs"))
            continue
        parts.append(code[end:module.start()])
        end = braced_end(code, module.end() - 1) or len(code)
        parts.append(blank(code[module.start():end]))
    parts.append(code[end:])
    return "".join(parts), external


def is_constructor(path: list[str]) -> bool:
    return path in (
        ["Command", "new"], ["process", "Command", "new"], ["std", "process", "Command", "new"],
    )


def is_wrapper(path: list[str]) -> bool:
    """A tuple struct, enum variant or Type::new call that may carry its argument."""
    last = path[-1]
    return last[:1].isupper() or (last == "new" and len(path) > 1 and path[-2][:1].isupper())


def command_factories(code: str) -> set[str]:
    """Name every function whose return type mentions Command, wrapped or not."""
    if not COMMAND_USE.search(code):
        return set()
    return {
        factory[1] for factory in COMMAND_FACTORY.finditer(code)
        if COMMAND_WORD.search(RETURN_TYPE_END.split(factory[2], 1)[0])
    }



class CommandExpressions:
    """Decide from tokens whether an expression evaluates to a Command.

    Names come from Command-typed declarations and from let bindings whose
    value is a Command, a reference to one or a wrapper around one. Calls of
    factories (any function in the workspace returning a type that mentions
    Command) count too. Shadowing, aliases and pattern bindings are not
    resolved; ambiguous names are treated as Command.
    """

    def __init__(self, code: str, factories: set[str]):
        self.factories = factories
        self.tokens = []
        self.offsets = []
        self.opening = {}
        self.closing = {}
        stack = []
        for token in RUST_TOKEN.finditer(code):
            index = len(self.tokens)
            self.tokens.append(token[0])
            self.offsets.append(token.start())
            if token[0] in "([{":
                stack.append(index)
            elif token[0] in BRACKETS:
                while stack and self.tokens[stack[-1]] != BRACKETS[token[0]]:
                    stack.pop()
                if stack:
                    self.opening[index] = stack.pop()
                    self.closing[self.opening[index]] = index
        self.names = set(COMMAND_NAME.findall(code))
        self.bind_locals()

    def skip_group(self, index: int) -> int:
        return self.closing.get(index, index) if self.tokens[index] in "([{" else index

    def bind_locals(self):
        tokens = self.tokens
        bindings = []
        for index, token in enumerate(tokens):
            if token != "let":
                continue
            name = index + 1
            if name < len(tokens) and tokens[name] == "mut":
                name += 1
            if name >= len(tokens) or not tokens[name].isidentifier():
                continue
            cursor = name + 1
            while cursor < len(tokens) and tokens[cursor] not in {"=", ";"}:
                cursor = self.skip_group(cursor) + 1
            if cursor >= len(tokens) or tokens[cursor] != "=":
                continue
            cursor += 1
            while cursor < len(tokens) and tokens[cursor] != ";":
                cursor = self.skip_group(cursor) + 1
            bindings.append((tokens[name], cursor - 1))
        changed = True
        while changed:
            changed = False
            for name, end in bindings:
                if name not in self.names and self.yields_command(end):
                    self.names.add(name)
                    changed = True

    def call_path(self, callee: int) -> list[str]:
        beginning = callee
        tokens = self.tokens
        while beginning >= 2 and tokens[beginning - 1] == "::" and tokens[beginning - 2].isidentifier():
            beginning -= 2
        return tokens[beginning:callee + 1:2]

    def argument_ends(self, opening: int, closing: int) -> list[int]:
        ends = []
        cursor = opening + 1
        while cursor < closing:
            if self.tokens[cursor] == ",":
                ends.append(cursor - 1)
            cursor = self.skip_group(cursor) + 1
        ends.append(closing - 1)
        return [end for end in ends if end > opening]

    def yields_command(self, end: int) -> bool:
        tokens = self.tokens
        while True:
            while end >= 0 and tokens[end] == "?":
                end -= 1
            if end < 0:
                return False
            if tokens[end] != ")":
                return tokens[end] in self.names
            opening = self.opening.get(end)
            if opening is None:
                return False
            callee = opening - 1
            if callee < 0 or not tokens[callee].isidentifier():
                return any(self.yields_command(item) for item in self.argument_ends(opening, end))
            if tokens[callee] in self.factories:
                return True
            if callee >= 1 and tokens[callee - 1] == ".":
                end = callee - 2
                continue
            path = self.call_path(callee)
            if is_constructor(path):
                return True
            if is_wrapper(path):
                return any(self.yields_command(item) for item in self.argument_ends(opening, end))
            return False


def first_launch(code: str, factories: set[str]) -> int | None:
    """Return the line of the first run method called on a Command."""
    if not RUN_METHOD.search(code):
        return None
    expressions = CommandExpressions(code, factories)
    for match in RUN_METHOD.finditer(code):
        dot = bisect_left(expressions.offsets, match.start())
        if expressions.yields_command(dot - 1):
            return code.count("\n", 0, match.start()) + 1
    return None


def production_sources(root: Path) -> dict[Path, str]:
    """Collect production Rust files with test modules and non-code text masked."""
    sources = {}
    test_modules = set()
    for src in sorted((root / "crates").glob("*/src")):
        for path in sorted(src.rglob("*.rs")):
            if path.name.endswith("_tests.rs"):
                continue
            if {"tests", "examples", "benches"}.intersection(path.relative_to(src).parts[:-1]):
                continue
            code, external = production_source(path.read_text(encoding="utf-8"), path)
            test_modules.update(external)
            sources[path] = code

    return {path: code for path, code in sources.items() if path.resolve() not in test_modules}


def check_spawn(root: Path, _config: Config) -> list[Violation]:
    sources = production_sources(root)
    factories = set().union(*map(command_factories, sources.values()))
    violations = []
    for path, code in sources.items():
        line = first_launch(code, factories)
        if line is None:
            continue
        violations.append(Violation(
            path.relative_to(root).as_posix(), line, "spawn",
            "std::process::Command is run outside wlr_process::supervisor::Supervised; "
            "launch it through Supervised or list the file in tools/arch_check.toml with a reason",
        ))
    return violations


def check_sleep(root: Path, _config: Config) -> list[Violation]:
    violations = []
    for path, code in production_sources(root).items():
        relative = path.relative_to(root)
        if "bench" in relative.parts[3:-1]:
            continue
        for call in SLEEP_CALL.finditer(code):
            violations.append(Violation(
                relative.as_posix(), code.count("\n", 0, call.start()) + 1, "sleep",
                "thread::sleep in production code: wait on an event or deadline "
                "(docs/architecture.md, threads) or list the file in tools/arch_check.toml "
                "with a count and a reason",
            ))
    return violations


def check_cfg_test(root: Path, _config: Config) -> list[Violation]:
    violations = []
    for path, code in production_sources(root).items():
        for attribute in CFG_TEST.finditer(code):
            if not TEST_SEAM.match(code, attribute.end()):
                continue
            violations.append(Violation(
                path.relative_to(root).as_posix(), code.count("\n", 0, attribute.start()) + 1,
                "cfg-test", "#[cfg(test)] gates a field, parameter, initializer or let in "
                "production code (RULES.md §4): substitute an adapter or list the file in "
                "tools/arch_check.toml with a count and a reason",
            ))
    return violations


def check_gpu_queue(root: Path, _config: Config) -> list[Violation]:
    violations = []
    for path, code in production_sources(root).items():
        for use in GPU_QUEUE_USE.finditer(code):
            violations.append(Violation(
                path.relative_to(root).as_posix(), code.count("\n", 0, use.start()) + 1, "gpu-queue",
                f"{' '.join(use[0].split())} reaches the device queue without its lock and races a surface change; "
                "go through wlr_render::GpuQueue",
            ))
    return violations


def version_violations(
    path: str, source: str, label: str, constant: str, expected: int, matches: Iterable[re.Match[str]],
) -> list[Violation]:
    violations = []
    for match in matches:
        for group, value in enumerate(match.groups(), 1):
            if value is not None and int(value) != expected:
                line = source.count("\n", 0, match.start(group)) + 1
                violations.append(Violation(
                    path, line, "constants", f"{label} says {value}, {constant} is {expected}",
                ))
    return violations


def check_constants(root: Path, _config: Config) -> list[Violation]:
    protocol_dir = root / PROTOCOL_DIR
    try:
        protocol = wlr_control_protocol(str(protocol_dir / "envelope.rs"))
        desired = wlr_control_desired(str(protocol_dir))
    except PackageError as error:
        raise ConfigError(str(error)) from error

    violations = []
    behavior_docs = sorted(root.glob("docs/behavior/*.md"))
    docs = [root / "docs/README.md", root / "docs/architecture.md", *behavior_docs]
    for path in docs:
        relative = path.relative_to(root).as_posix()
        source = read_source(root, relative)
        violations.extend(version_violations(
            relative, source, "documentation", "PROTOCOL_VERSION", protocol, DOC_PROTOCOL.finditer(source),
        ))
        if path.parent == root / "docs/behavior":
            violations.extend(version_violations(
                relative, source, "documentation", "DESIRED_VERSION", desired, DOC_DESIRED.finditer(source),
            ))

    comments = sorted(root.glob("crates/wlr-control/src/**/*.rs"))
    comments.extend(sorted(root.glob("crates/wlr-app/src/manager_c*.rs")))
    for path in comments:
        relative = path.relative_to(root).as_posix()
        source = path.read_text(encoding="utf-8")
        for comment in INNER_DOC.finditer(source):
            violations.extend(version_violations(
                relative, source, "module comment", "PROTOCOL_VERSION", protocol,
                COMMENT_PROTOCOL.finditer(source, *comment.span()),
            ))

    for path in sorted(root.glob("tools/*.py")):
        relative = path.relative_to(root).as_posix()
        source = path.read_text(encoding="utf-8")
        for constant, expected in (("PROTOCOL_VERSION", protocol), ("DESIRED_VERSION", desired)):
            pattern = rf"^{constant}[ \t]*=[ \t]*(\d+)[ \t]*(?:#.*)?$"
            violations.extend(version_violations(
                relative, source, "tool literal", constant, expected, re.finditer(pattern, source, re.MULTILINE),
            ))

    for path in sorted(root.glob("crates/*/tests/**/control_v*.rs")):
        relative = path.relative_to(root).as_posix()
        violations.extend(version_violations(
            relative, path.name, "test filename", "PROTOCOL_VERSION", protocol, TEST_PROTOCOL.finditer(path.name),
        ))

    violations.extend(check_help(root, protocol, desired))
    return violations


def check_help(root: Path, protocol: int, desired: int) -> list[Violation]:
    source = read_source(root, MANAGER_RUNTIME)
    declaration = HELP_DECLARATION.search(source)
    violations = []
    desired_mentions = []
    if declaration:
        literal = RUST_NON_CODE.match(source, declaration.end())
        if literal and literal[0].startswith(('"', 'r')):
            desired_mentions = list(HELP_DESIRED.finditer(source, *literal.span()))
            violations.extend(version_violations(
                MANAGER_RUNTIME, source, "HELP", "DESIRED_VERSION", desired, desired_mentions,
            ))
            violations.extend(version_violations(
                MANAGER_RUNTIME, source, "HELP", "PROTOCOL_VERSION", protocol,
                HELP_PROTOCOL.finditer(source, *literal.span()),
            ))
    if not desired_mentions:
        line = source.count("\n", 0, declaration.start()) + 1 if declaration else 1
        violations.append(Violation(
            MANAGER_RUNTIME, line, "constants", "HELP no longer names the desired.json version",
        ))
    return violations


def size_paths(root: Path, args: argparse.Namespace) -> list[Path]:
    if args.sizes_all:
        paths = root.glob("crates/**/*.rs")
    elif args.paths:
        paths = (root / name for name in args.paths)
    elif args.root is not None:
        return []
    else:
        base = subprocess.run(["git", "merge-base", "HEAD", "main"], cwd=root, check=True,
                              capture_output=True, text=True).stdout.strip()
        changed = subprocess.run(["git", "diff", "--name-only", "-z", base], cwd=root, check=True,
                                 capture_output=True, text=True).stdout
        paths = (root / name for name in changed.split("\0") if name)

    files = set()
    for path in paths:
        if path.suffix == ".rs" and path.is_file():
            path = path.resolve()
            if path.is_relative_to(root):
                files.add(path)
    return sorted(files)


def function_body(code: str, start: int) -> int | None:
    """Find the opening brace outside parameter and type expressions."""
    depth = 0
    for match in RUST_DELIMITER.finditer(code, start):
        token = match[0]
        if depth == 0 and token in "{;":
            return match.start() if token == "{" else None
        if token in "([{":
            depth += 1
        elif token in BRACKETS:
            depth -= 1
    return None


def struct_fields(body: str) -> int:
    depth = fields = 0
    for line in body.splitlines():
        if depth == 0 and RUST_FIELD.match(line):
            fields += 1
        for token in RUST_DELIMITER.findall(line):
            if token in "([{":
                depth += 1
            elif token in BRACKETS:
                depth -= 1
    return fields


def check_sizes(root: Path, args: argparse.Namespace) -> list[Violation]:
    try:
        paths = size_paths(root, args)
    except (OSError, UnicodeError, subprocess.CalledProcessError) as error:
        detail = getattr(error, "stderr", None) or str(error)
        print(f"arch_check: sizes skipped: {' '.join(detail.splitlines()).strip()}", file=sys.stderr)
        return []

    warnings = []
    for path in paths:
        relative = path.relative_to(root).as_posix()
        try:
            source = path.read_text(encoding="utf-8")
        except (OSError, UnicodeError) as error:
            print(f"arch_check: sizes skipped: {relative}: {error}", file=sys.stderr)
            continue
        lines = len(source.splitlines())
        if lines > MAX_FILE_LINES:
            warnings.append(Violation(relative, 1, "sizes", f"file lines ({lines} > {MAX_FILE_LINES})"))

        code = rust_code(source)
        for function in RUST_FUNCTION.finditer(code):
            opening = function_body(code, function.end())
            end = braced_end(code, opening) if opening is not None else None
            if end is None:
                continue
            start = function.start("fn")
            length = code.count("\n", start, end) + 1
            closing_line = code.rfind("\n", 0, end) + 1
            if length > MAX_FUNCTION_LINES and code[closing_line:end] == function["indent"] + "}":
                line = code.count("\n", 0, start) + 1
                warnings.append(Violation(
                    relative, line, "sizes", f"function {function['name']} lines ({length} > {MAX_FUNCTION_LINES})",
                ))

        for struct in RUST_STRUCT.finditer(code):
            end = braced_end(code, struct.end() - 1)
            if end is None:
                continue
            fields = struct_fields(code[struct.end():end - 1])
            if fields > MAX_STRUCT_FIELDS:
                line = code.count("\n", 0, struct.start()) + 1
                warnings.append(Violation(
                    relative, line, "sizes", f"struct {struct[1]} fields ({fields} > {MAX_STRUCT_FIELDS})",
                ))
    return warnings


def unused_exceptions(config: Config, found: set[tuple[str, str]]) -> list[Violation]:
    return [
        Violation(CONFIG_PATH, exemption.line, check, f"unused exception for {path}: remove it")
        for (check, path), exemption in config.exceptions.items()
        if (check, path) not in found
    ]


def apply_exceptions(config: Config, found: list[Violation]) -> list[Violation]:
    by_file = {}
    for item in found:
        by_file.setdefault((item.check, item.path), []).append(item)

    violations = []
    for (check, path), items in by_file.items():
        exemption = config.exceptions.get((check, path))
        if exemption is None:
            violations.extend(items)
            continue
        count = exemption.count
        if count is None:
            continue
        actual = len(items)
        if actual > count:
            suffix = f" ({actual} in file, exception allows {count})"
            violations.extend(replace(item, message=item.message + suffix) for item in items)
        elif actual < count:
            violations.append(Violation(
                CONFIG_PATH, exemption.line, check,
                f"exception for {path} allows {count} {check} sites, found {actual}: lower count",
            ))
    violations.extend(unused_exceptions(config, set(by_file)))
    return violations


CHECKS = (check_deps, check_spawn, check_sleep, check_cfg_test, check_gpu_queue, check_constants)


def main(argv=None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--root", type=Path, help="tree to check (default: current Git worktree)")
    parser.add_argument("--sizes-all", action="store_true", help="warn about sizes across all crates")
    parser.add_argument("paths", nargs="*", metavar="PATH",
                        help="Rust files relative to the root (default without --root: changes since main)")
    args = parser.parse_intermixed_args(argv)
    root = args.root.resolve() if args.root is not None else _root()
    try:
        config = load_config(root)
        found = [violation for check in CHECKS for violation in check(root, config)]
    except (ConfigError, OSError, UnicodeError) as error:
        print(f"arch_check: {error}", file=sys.stderr)
        return 2

    violations = apply_exceptions(config, found)
    for violation in sorted(violations, key=lambda item: (item.path, item.line)):
        print(violation)
    for warning in sorted(check_sizes(root, args), key=lambda item: (item.path, item.line)):
        print(f"WARN {warning}")
    return int(bool(violations))


if __name__ == "__main__":
    sys.exit(main())
