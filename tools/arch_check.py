#!/usr/bin/env python3
"""Check workspace dependency edges and direct process launches."""

import argparse
from bisect import bisect_left
from dataclasses import dataclass
from pathlib import Path
import re
import subprocess
import sys
import tomllib


CONFIG_PATH = "tools/arch_check.toml"
EXCEPTION_CHECKS = {"spawn"}
EXCEPTION_FIELDS = {"check", "path", "reason", "debt"}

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
    r"^#\[cfg\(test\)\][ \t]*\n"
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


@dataclass(frozen=True)
class Violation:
    path: str
    line: int
    check: str
    message: str

    def __str__(self):
        return f"{self.path}:{self.line}: {self.check}: {self.message}"


@dataclass(frozen=True)
class Config:
    deps: dict[str, list[str]]
    dep_lines: dict[tuple[str | int, ...], int]
    exceptions: dict[tuple[str, str], int]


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


def read_toml(root: Path, path: str) -> tuple[str, dict]:
    try:
        source = (root / path).read_text(encoding="utf-8")
        return source, tomllib.loads(source)
    except (OSError, UnicodeError, tomllib.TOMLDecodeError) as error:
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
        unknown = entry.keys() - EXCEPTION_FIELDS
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
        key = check, path
        if key in exceptions:
            raise ConfigError(f"{label} duplicates the {check} exception for {path}")
        exceptions[key] = line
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


def production_source(text: str, path: Path) -> tuple[str, set[Path]]:
    """Hide top-level #[cfg(test)] modules and collect their external files.

    As in rustfmt output, top-level attributes and module declarations start
    in column zero. Indented test modules are outside this check's scope.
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
        depth = 1
        for brace in RUST_BRACE.finditer(code, module.end()):
            depth += 1 if brace[0] == "{" else -1
            if depth == 0:
                end = brace.end()
                break
        else:
            end = len(code)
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


def check_spawn(root: Path, _config: Config) -> list[Violation]:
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

    sources = {path: code for path, code in sources.items() if path.resolve() not in test_modules}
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


def unused_exceptions(config: Config, found: set[tuple[str, str]]) -> list[Violation]:
    return [
        Violation(CONFIG_PATH, line, check, f"unused exception for {path}: remove it")
        for (check, path), line in config.exceptions.items()
        if (check, path) not in found
    ]


CHECKS = (check_deps, check_spawn)


def main(argv=None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--root", type=Path, help="tree to check (default: current Git worktree)")
    args = parser.parse_args(argv)
    root = args.root.resolve() if args.root is not None else _root()
    try:
        config = load_config(root)
        found = [violation for check in CHECKS for violation in check(root, config)]
    except (ConfigError, OSError, UnicodeError) as error:
        print(f"arch_check: {error}", file=sys.stderr)
        return 2

    violations = [
        violation for violation in found
        if (violation.check, violation.path) not in config.exceptions
    ]
    violations.extend(unused_exceptions(config, {(item.check, item.path) for item in found}))
    for violation in sorted(violations, key=lambda item: (item.path, item.line)):
        print(violation)
    return int(bool(violations))


if __name__ == "__main__":
    sys.exit(main())
