"""Architecture checks exercised through the CLI entry point on temporary trees."""

from contextlib import redirect_stderr, redirect_stdout
import importlib.util
import io
from pathlib import Path
import sys
import tempfile
import textwrap
import unittest
from unittest.mock import patch


TOOL = Path(__file__).resolve().parents[1] / "arch_check.py"
SPEC = importlib.util.spec_from_file_location("arch_check", TOOL)
arch_check = importlib.util.module_from_spec(SPEC)
sys.modules[SPEC.name] = arch_check
SPEC.loader.exec_module(arch_check)

MANIFEST = "crates/wlr-video/Cargo.toml"
RUN = "crates/wlr-video/src/run.rs"
CONFIG = "tools/arch_check.toml"
VIDEO = '[package]\nname = "wlr-video"\n\n[dependencies]\nwlr-audio = "0.1"\n'
DEPS = '[deps]\nwlr-audio = []\nwlr-video = ["wlr-audio"]\nwlr-web = []\n'
LAUNCH = 'fn run() { std::process::Command::new("x").spawn(); }\n'


class ArchCheckTests(unittest.TestCase):
    def setUp(self):
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        self.root = Path(directory.name)
        self.write(CONFIG, DEPS)
        self.write(MANIFEST, VIDEO)
        for crate in ("wlr-audio", "wlr-web"):
            self.write(f"crates/{crate}/Cargo.toml", f'[package]\nname = "{crate}"\n')

    def write(self, path, source):
        destination = self.root / path
        destination.parent.mkdir(parents=True, exist_ok=True)
        destination.write_text(textwrap.dedent(source), encoding="utf-8")

    def exception(self, *, check="spawn", path=RUN, reason='reason = "Test launch"\n'):
        return f'\n[[exception]]\ncheck = "{check}"\npath = "{path}"\n{reason}debt = "none"\n'

    def run_check(self):
        stdout, stderr = io.StringIO(), io.StringIO()
        with (
            redirect_stdout(stdout),
            redirect_stderr(stderr),
            patch.object(arch_check.subprocess, "run", side_effect=AssertionError("--root called git")),
        ):
            status = arch_check.main(["--root", str(self.root)])
        return status, stdout.getvalue(), stderr.getvalue()

    def assert_clean(self):
        self.assertEqual(self.run_check(), (0, "", ""))

    def assert_violation(self, prefix):
        status, stdout, stderr = self.run_check()
        self.assertEqual((status, stderr), (1, ""))
        self.assertEqual(len(stdout.splitlines()), 1)
        self.assertTrue(stdout.startswith(prefix), stdout)
        return stdout

    def assert_config_error(self, message):
        status, stdout, stderr = self.run_check()
        self.assertEqual((status, stdout), (2, ""))
        self.assertTrue(stderr.startswith("arch_check: "), stderr)
        self.assertIn(message, stderr)

    def test_clean_tree(self):
        self.assert_clean()

    def test_forbidden_normal_dependency(self):
        self.write(MANIFEST, VIDEO + 'wlr-web = "0.1"\n')
        self.assert_violation(f"{MANIFEST}:6: deps: wlr-video -> wlr-web")

    def test_target_dependency_uses_package_name_and_its_own_section(self):
        self.write(MANIFEST, VIDEO + textwrap.dedent("""
            web = "0.1"

            [target."cfg(unix)".dependencies]
            'web' = { package = "wlr-web", version = "0.1" }
        """))
        stdout = self.assert_violation(f"{MANIFEST}:10: deps: wlr-video -> wlr-web")
        self.assertIn("[target.cfg(unix)]", stdout)

    def test_target_dependency_subtable(self):
        self.write(MANIFEST, VIDEO + textwrap.dedent("""
            [target.'cfg(unix)'.dependencies.web]
            package = "wlr-web"
            version = "0.1"
        """))
        self.assert_violation(f"{MANIFEST}:7: deps: wlr-video -> wlr-web")

    def test_dev_and_build_dependencies_are_ignored(self):
        self.write(MANIFEST, VIDEO + textwrap.dedent("""
            [dev-dependencies]
            wlr-web = "0.1"
            [build-dependencies]
            wlr-web = "0.1"
            [target.'cfg(unix)'.dev-dependencies]
            wlr-web = "0.1"
            [target.'cfg(unix)'.build-dependencies]
            wlr-web = "0.1"
        """))
        self.assert_clean()

    def test_allowed_edge_is_present_even_if_target_only(self):
        self.write(MANIFEST, VIDEO.replace("[dependencies]", "[target.'cfg(unix)'.dependencies]"))
        self.assert_clean()

    def test_stale_edge(self):
        self.write(MANIFEST, '[package]\nname = "wlr-video"\n')
        self.assert_violation(f"{CONFIG}:3: deps: allowed edge wlr-video -> wlr-audio")

    def test_table_entry_for_missing_crate(self):
        self.write(CONFIG, DEPS + 'wlr-unused = []\n')
        self.assert_violation(f"{CONFIG}:5: deps: crate wlr-unused has no manifest")

    def test_inline_constructor_launch_without_exception(self):
        self.write(RUN, LAUNCH)
        self.assert_violation(f"{RUN}:1: spawn: std::process::Command")

    def test_launch_with_exception(self):
        self.write(RUN, LAUNCH)
        self.write(CONFIG, DEPS + self.exception())
        self.assert_clean()

    def test_exception_requires_a_reason(self):
        for reason in ("", 'reason = "  "\n'):
            with self.subTest(reason=reason):
                self.write(CONFIG, DEPS + self.exception(reason=reason))
                self.assert_config_error("requires a non-empty reason")

    def test_deps_cannot_be_exempted(self):
        self.write(CONFIG, DEPS + self.exception(check="deps"))
        self.assert_config_error("cannot exempt deps")

    def test_duplicate_exception(self):
        self.write(CONFIG, DEPS + self.exception() * 2)
        self.assert_config_error(f"duplicates the spawn exception for {RUN}")

    def test_unused_exception(self):
        self.write(RUN, 'fn build() { let cmd = std::process::Command::new("x"); }\n')
        self.write(CONFIG, DEPS + self.exception())
        self.assert_violation(f"{CONFIG}:6: spawn: unused exception for {RUN}")

    def test_unused_exception_is_located_at_its_own_entry(self):
        other = "crates/wlr-video/src/other.rs"
        self.write(RUN, LAUNCH)
        self.write(CONFIG, DEPS + self.exception() + self.exception(path=other))
        self.assert_violation(f"{CONFIG}:12: spawn: unused exception for {other}")

    def test_exception_must_be_an_array_table(self):
        self.write(RUN, LAUNCH)
        self.write(CONFIG, DEPS.replace(
            "[deps]",
            f'exception = [{{ check = "spawn", path = "{RUN}", reason = "x", debt = "none" }}]\n[deps]',
        ))
        self.assert_config_error("exception 1 must be written as an [[exception]] table")

    def test_missing_or_malformed_config(self):
        (self.root / CONFIG).unlink()
        self.assert_config_error(CONFIG)
        self.write(CONFIG, '[deps]\nwlr-video = "wlr-audio"\n')
        self.assert_config_error("[deps] must map crate names to lists of strings")

    def test_invalid_dependency_table(self):
        self.write(MANIFEST, 'dependencies = "wlr-web"\n[package]\nname = "wlr-video"\n')
        self.assert_config_error(f"{MANIFEST}: expected a dependencies table")

    def test_supervised_calls_and_unrelated_methods_are_allowed(self):
        self.write(RUN, """
            use std::process::Command;
            fn run(&self, local: &Local) {
                let command = Command::new("x");
                Supervised::spawn(command, &P);
                Supervised::spawn_piped(Command::new("y"), &P);
                process.status();
                self.activity.status();
                local.with(|state| state).output();
            }
        """)
        self.assert_clean()

    def test_factory_from_another_file(self):
        self.write("crates/wlr-video/src/tools.rs", """
            use std::process::Command;
            pub fn ffmpeg() -> Result<Command, E> { Ok(Command::new("ffmpeg")) }
        """)
        self.write(RUN, "fn run() -> Result<(), E> {\n    tools::ffmpeg()?.spawn()?;\n    Ok(())\n}\n")
        self.assert_violation(f"{RUN}:2: spawn:")

    def test_command_handed_to_supervised_is_allowed(self):
        self.write(RUN, """
            use std::process::Command;
            fn ffmpeg() -> Result<Command, E> { Ok(Command::new("x")) }
            fn run() -> Result<(), E> {
                let command = ffmpeg()?;
                let mut process = Supervised::spawn(command, &P)?;
                let child = Some(process.child()).unwrap();
                child.status();
                process.status()?;
                Ok(())
            }
        """)
        self.assert_clean()

    def test_text_mentions_are_ignored(self):
        self.write(RUN, """
            // let _ = Command::new("x").spawn();
            /* Nested /* comment */ with Command::new("x").status() */
            const EXAMPLE: &str = r###"Command::new("x").output()"###;
            const ESCAPED: &str = "Command::new(\\"x\\").output()";
        """)
        self.assert_clean()

    def test_ignores_test_only_files(self):
        self.write("crates/wlr-video/src/lib.rs", """
            #[cfg(test)]
            mod corpus;
            #[cfg(test)]
            #[path = "fixtures/probe.rs"]
            mod probe;
            #[cfg(test)]
            mod tests;
            mod wrapper;
        """)
        self.write("crates/wlr-video/src/wrapper.rs", "#[cfg(test)]\nmod corpus;\n")
        for path in (
            "foo_tests.rs", "tests.rs", "nested/tests/run.rs", "examples/run.rs",
            "benches/run.rs", "corpus.rs", "fixtures/probe.rs", "wrapper/corpus/mod.rs",
        ):
            self.write(f"crates/wlr-video/src/{path}", LAUNCH)
        self.assert_clean()

    def test_tests_file_without_cfg_test_is_checked(self):
        self.write("crates/wlr-video/src/lib.rs", "mod tests;\n")
        self.write("crates/wlr-video/src/tests.rs", LAUNCH)
        self.assert_violation("crates/wlr-video/src/tests.rs:1: spawn:")

    def test_ignores_inline_test_modules(self):
        self.write(RUN, """
            #[cfg(test)]
            #[allow(dead_code)]
            pub(crate) mod before {
                fn run() { Command::new("x").spawn(); }
            }

            fn build() { let _ = Command::new("y"); }

            #[cfg(test)]
            mod tests {
                fn run() {
                    Command::new("x")
                        .arg("}")
                        .output();
                }
            }
        """)
        self.assert_clean()

    def test_production_code_after_inline_test_module(self):
        self.write(RUN, '#[cfg(test)]\nmod tests { fn run() {} }\n' + LAUNCH)
        self.assert_violation(f"{RUN}:3: spawn:")

    def test_command_receivers(self):
        for source, line in (
            (
                'fn run() {\n    Command::new("x")\n        .args([\n'
                '            "a",\n        ])\n        .output();\n}',
                6,
            ),
            ('fn run() { let mut c = Command::new("x"); c.status(); }', 1),
            (
                'fn cmd() -> Command { Command::new("x") }\n'
                'fn run() { let mut c = cmd(); c.spawn(); }',
                2,
            ),
            ('fn cmd() -> Command { Command::new("x") }\nfn run() { cmd().arg("y").output(); }', 2),
            ('fn run(c: &mut std::process::Command) { c.spawn(); }', 1),
            ('struct Runner { command: Command }\nfn run(c: Runner) { c.command.status(); }', 2),
            (
                'fn ffmpeg() -> Result<Command, E> { Ok(Command::new("x")) }\n'
                'fn run() -> Result<(), E> { let mut c = ffmpeg()?; c.spawn()?; Ok(()) }',
                2,
            ),
            (
                'fn ffmpeg() -> Option<std::process::Command> { None }\n'
                'fn run() { ffmpeg().unwrap().output(); }',
                2,
            ),
            (
                'use std::process::Command;\nimpl Job {\n'
                '    fn cmd(&self) -> Command { Command::new("x") }\n'
                '    fn run(&self) { let mut c = self.cmd(); c.spawn(); }\n}',
                4,
            ),
            (
                'fn run() {\n    let mut c = Command::new("x");\n    let r = &mut c;\n'
                '    let moved = r;\n    moved.status();\n}',
                5,
            ),
            ('fn run() { Some(Command::new("x")).unwrap().spawn(); }', 1),
            ('fn run() { let c = Box::new(Command::new("x")); (c).output(); }', 1),
        ):
            with self.subTest(source=source):
                self.write(RUN, source)
                self.assert_violation(f"{RUN}:{line}: spawn:")


if __name__ == "__main__":
    unittest.main()
