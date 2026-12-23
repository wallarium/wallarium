"""Architecture checks exercised through the CLI entry point on temporary trees."""

from contextlib import redirect_stderr, redirect_stdout
import importlib.util
import io
from pathlib import Path
from subprocess import CalledProcessError, CompletedProcess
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
PROTOCOL = "crates/wlr-control/src/protocol/envelope.rs"
ASSIGNMENT = "crates/wlr-control/src/protocol/assignment.rs"
RUNTIME = "crates/wlr-app/src/manager_runtime.rs"
ARCHITECTURE = "docs/architecture.md"
CONTROL = "docs/behavior/control.md"
CONFIGURATION = "docs/behavior/configuration.md"
HELP = r'const HELP: &str = "apply --config takes a desired.json {\"version\":11}";'


class ArchCheckTests(unittest.TestCase):
    def setUp(self):
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        self.root = Path(directory.name)
        self.write(CONFIG, DEPS)
        self.write(MANIFEST, VIDEO)
        for crate in ("wlr-audio", "wlr-web"):
            self.write(f"crates/{crate}/Cargo.toml", f'[package]\nname = "{crate}"\n')
        self.write(PROTOCOL, "pub const PROTOCOL_VERSION: u32 = 3;\n")
        self.write(ASSIGNMENT, "pub const DESIRED_VERSION: u32 = WALLPAPER_AUDIO_VERSION;\n"
                   "pub const WALLPAPER_AUDIO_VERSION: u32 = 11;\n")
        self.write("docs/README.md", "")
        self.write(ARCHITECTURE, "")
        self.write(RUNTIME, HELP + "\n")

    def write(self, path, source):
        destination = self.root / path
        destination.parent.mkdir(parents=True, exist_ok=True)
        destination.write_text(textwrap.dedent(source), encoding="utf-8")

    def exception(self, *, check="spawn", path=RUN, reason='reason = "Test fixture"\n', count=None):
        entry = f'\n[[exception]]\ncheck = "{check}"\npath = "{path}"\n{reason}debt = "none"\n'
        if count is not None:
            entry += f"count = {count}\n"
        return entry

    def run_check(self, *extra):
        with patch.object(arch_check.subprocess, "run", side_effect=AssertionError("--root called git")):
            return self.invoke_check("--root", str(self.root), *extra)

    def invoke_check(self, *argv):
        stdout, stderr = io.StringIO(), io.StringIO()
        with redirect_stdout(stdout), redirect_stderr(stderr):
            status = arch_check.main(argv)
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

    def test_count_validation(self):
        for check in ("spawn", "constants"):
            with self.subTest(check=check):
                self.write(CONFIG, DEPS + self.exception(check=check, count=1))
                self.assert_config_error("count is only for sleep and cfg-test")
        for check in ("sleep", "cfg-test"):
            for count in (None, 0, -1, '"2"', "true"):
                with self.subTest(check=check, count=count):
                    self.write(CONFIG, DEPS + self.exception(check=check, count=count))
                    self.assert_config_error("requires a positive integer count")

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
            self.write(f"crates/wlr-video/src/{path}", LAUNCH + """
                struct S { #[cfg(test)] hook: u8 }
                fn wait() { thread::sleep(d); }
            """)
        self.assert_clean()

    def test_gpu_queue_is_reached_only_through_its_owner(self):
        for call in (
            "buffer.slice(..).map_async(mode, done)", "wgpu::Buffer::map_async(&buffer, mode, .., done)",
            "device.raw_device().get_device_queue(0, 0)", "hal.raw_queue()",
            "device.queue_submit(queue, &work, fence)", "device.queue_submit2(queue, &work, fence)",
            "swapchain.queue_present(queue, &info)", "device.device_wait_idle()", "hal_queue.wait_for_idle()",
            "let instance = wgpu::Instance::new(descriptor)", "let instance = wgpu :: Instance::default()",
            "let queue: wgpu::Queue = open()", "use wgpu::{Device, Queue}", "use wgpu::{self, Instance as Raw}",
            "wgpu::util::StagingBelt::new(device, 1)", "wgpu::util::DownloadBuffer::read_buffer(&device, &queue, &slice, done)",
        ):
            with self.subTest(call=call):
                self.write(CONFIG, DEPS)
                self.write(RUN, f"fn run() {{\n    {call};\n}}\n")
                self.assert_violation(f"{RUN}:2: gpu-queue:")
                self.write(CONFIG, DEPS + self.exception(check="gpu-queue"))
                self.assert_clean()

    def test_gpu_queue_ignores_tests_text_and_other_names(self):
        self.write(RUN, """
            // buffer.map_async(
            const EXAMPLE: &str = "queue_submit(";
            use wgpu::{Device, InstanceDescriptor, QueueWriteBufferView};
            fn run(queue: &GpuQueue, wgpu: wgpu::InstanceDescriptor) { queue.submit([]); stats.queue_wait_count(); }
            #[cfg(test)]
            mod tests { fn t() { buffer.map_async(mode, done); } }
        """)
        self.assert_clean()

    def test_sleep_without_exception(self):
        for source, line in (
            ("fn run() { std::thread::sleep(d); }", 1),
            ("use std::thread;\nfn run() { thread::sleep (d); }", 2),
        ):
            with self.subTest(source=source):
                self.write(RUN, source)
                self.assert_violation(f"{RUN}:{line}: sleep:")

    def test_sleep_in_comment_string_or_test_module_is_ignored(self):
        self.write(RUN, """
            // thread::sleep(d)
            const EXAMPLE: &str = "thread::sleep(";
            #[cfg(test)]
            mod tests { fn t() { std::thread::sleep(d); } }
        """)
        self.assert_clean()

    def test_sleep_in_bench_and_examples_is_ignored(self):
        for directory in ("bench", "examples"):
            self.write(f"crates/wlr-video/src/{directory}/x.rs", "fn run() { thread::sleep(d); }")
        self.assert_clean()

    def test_sleep_with_exception_count(self):
        self.write(CONFIG, DEPS + self.exception(check="sleep", count=2))
        call = "    thread::sleep(d);\n"
        self.write(RUN, "fn run() {\n" + call * 2 + "}\n")
        self.assert_clean()

        self.write(RUN, "fn run() {\n" + call * 3 + "}\n")
        status, stdout, stderr = self.run_check()
        self.assertEqual((status, stderr), (1, ""))
        lines = stdout.splitlines()
        self.assertEqual(len(lines), 3)
        for number, line in enumerate(lines, 2):
            self.assertTrue(line.startswith(f"{RUN}:{number}: sleep:"), line)
            self.assertTrue(line.endswith("(3 in file, exception allows 2)"), line)

        self.write(RUN, "fn run() {\n" + call + "}\n")
        self.assert_violation(
            f"{CONFIG}:6: sleep: exception for {RUN} allows 2 sleep sites, found 1: lower count",
        )

        self.write(RUN, "fn run() {}\n")
        self.assert_violation(f"{CONFIG}:6: sleep: unused exception for {RUN}")

    def test_cfg_test_field_fails(self):
        for source, line in (
            ("struct S {\n    #[cfg(test)]\n    hook: u8,\n}", 2),
            ("fn f(a: u8, #[cfg(test)] b: u8) {}", 1),
            ("fn f() {\n    #[cfg(test)]\n    let x = 1;\n}", 2),
            ("fn f() {\n    #[cfg(not(test))]\n    let x = 2;\n}", 2),
            ("fn f() { S { #[cfg(test)]\n    hook: 0 } }", 1),
            ("fn f() { S { #[cfg(test)] hook, value: 0 } }", 1),
            ("fn f() { S { #[cfg(test)] hook } }", 1),
            ("struct S {\n    #[cfg(test)]\n    #[allow(dead_code)]\n    pub(crate) hook: u8,\n}", 2),
        ):
            with self.subTest(source=source):
                self.write(RUN, source)
                self.assert_violation(f"{RUN}:{line}: cfg-test:")

    def test_cfg_test_items_pass(self):
        self.write(RUN, """
            // #[cfg(test)] let x = 1;
            const EXAMPLE: &str = "#[cfg(test)] let x = 1;";
            #[cfg(test)]
            mod seam;
            #[cfg(test)]
            fn helper() {}
            #[cfg(test)]
            impl S {}
            #[cfg(test)]
            use super::*;
            fn run() {
                #[cfg(test)]
                seam::started(id);
                #[cfg(test)]
                if seam::x() {}
            }
            #[cfg(test)] mod tests { struct S { #[cfg(test)] hook: u8 } }
        """)
        self.assert_clean()

    def test_cfg_test_with_exception_count(self):
        self.write(CONFIG, DEPS + self.exception(check="cfg-test", count=1))
        self.write(RUN, "struct S { #[cfg(test)] hook: u8 }\n")
        self.assert_clean()

        self.write(RUN, "struct S { #[cfg(test)] hook: u8,\n    #[cfg(test)] clock: u8 }\n")
        status, stdout, stderr = self.run_check()
        self.assertEqual((status, stderr), (1, ""))
        lines = stdout.splitlines()
        self.assertEqual(len(lines), 2)
        for number, line in enumerate(lines, 1):
            self.assertTrue(line.startswith(f"{RUN}:{number}: cfg-test:"), line)
            self.assertTrue(line.endswith("(2 in file, exception allows 1)"), line)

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

    def test_protocol_version_in_handshake(self):
        self.write(CONTROL, '\n{"protocol":2}\n')
        self.assertIn("says 2, PROTOCOL_VERSION is 3", self.assert_violation(f"{CONTROL}:2: constants:"))

    def test_protocol_version_in_prose(self):
        for phrase in ("протокол управления v2", "версия протокола — 2", "протокола 2"):
            with self.subTest(phrase=phrase):
                self.write(ARCHITECTURE, phrase)
                self.assert_violation(f"{ARCHITECTURE}:1: constants:")

    def test_decision_name_is_not_a_protocol_version(self):
        self.write(ARCHITECTURE, "Решение `protocol/v2-without-groups`.\n")
        self.write("crates/wlr-control/src/lib.rs", "//! See `protocol/v2-without-groups` and `zwlr_output_v1`.\n")
        self.assert_clean()

    def test_handshake_range_checks_both_bounds(self):
        for supported in ('"min":2,"max":3', '"min":3,"max":2'):
            with self.subTest(supported=supported):
                self.write(CONTROL, '{"supported":{' + supported + '}}\n')
                self.assert_violation(f"{CONTROL}:1: constants:")
        self.write(CONTROL, '{"playback_rate":{"min":0.25,"max":4.0}}\n'
                   '{"message":"protocol 1 is not supported"}\n')
        self.assert_clean()

    def test_protocol_version_in_inner_doc_comments(self):
        for path, phrase in (("crates/wlr-control/src/lib.rs", "v2 commands"),
                             ("crates/wlr-app/src/manager_client.rs", "control protocol v2")):
            with self.subTest(path=path):
                self.write(path, f"mod inline {{\n    //! {phrase}\n}}\n")
                self.assert_violation(f"{path}:2: constants:")
                self.write(path, f"/// {phrase}\n// {phrase}\nfn run() {{}}\n")
                self.assert_clean()

    def test_version_literals_in_python_tools(self):
        path = "tools/probe.py"
        for constant, version in (("PROTOCOL_VERSION", 2), ("DESIRED_VERSION", 10)):
            with self.subTest(constant=constant):
                self.write(path, f"{constant} = {version}  # Probe version\n")
                self.assert_violation(f"{path}:1: constants:")
        self.write(path, "PROTOCOL_VERSION = wlr_control_protocol()\n")
        self.assert_clean()

    def test_protocol_version_in_test_filename_can_be_exempted(self):
        path = "crates/wlr-app/tests/manager/control_v1.rs"
        self.write(path, "")
        self.assert_violation(f"{path}:1: constants:")
        self.write(CONFIG, DEPS + self.exception(check="constants", path=path))
        self.assert_clean()

    def test_desired_version_in_multiline_documented_example(self):
        self.write(CONFIGURATION, '\n{\n"version":7,\n"assignments":[]}\n')
        self.assertIn("says 7, DESIRED_VERSION is 11", self.assert_violation(f"{CONFIGURATION}:3: constants:"))
        self.write(CONFIGURATION, '{"version":1,"service_unit":"x"}\n{"version":2,"mode":"off"}\n')
        self.assert_clean()

    def test_versions_in_manager_help(self):
        for phrase, constant in ((r'desired.json {\"version\":10}', "DESIRED_VERSION"),
                                 ("desired.json version 10", "DESIRED_VERSION"),
                                 ("desired.json version 11, control protocol 2", "PROTOCOL_VERSION")):
            with self.subTest(phrase=phrase):
                self.write(RUNTIME, f'const HELP: &str = "{phrase}";\n')
                self.assertIn(constant, self.assert_violation(f"{RUNTIME}:1: constants:"))
        self.write(RUNTIME, 'const HELP: &str = "apply --config FILE";\n' + HELP.replace("HELP", "EXAMPLE"))
        self.assert_violation(f"{RUNTIME}:1: constants: HELP no longer names the desired.json version")

    def test_missing_or_unresolved_protocol_constant(self):
        (self.root / PROTOCOL).unlink()
        self.assert_config_error("control protocol: cannot read")
        self.write(PROTOCOL, "pub const PROTOCOL_VERSION: u32 = foo();\n")
        self.assert_config_error("control protocol:")

    def test_required_version_references_must_exist(self):
        for path in ("docs/README.md", ARCHITECTURE, RUNTIME):
            with self.subTest(path=path):
                source = (self.root / path).read_text(encoding="utf-8")
                (self.root / path).unlink()
                self.assert_config_error(path)
                self.write(path, source)

    def test_size_warning_is_opt_in_for_explicit_root(self):
        path = "crates/wlr-video/tests/large.rs"
        self.write(path, "// filler\n" * 1600)
        self.assert_clean()
        for args in ((path,), ("--sizes-all",)):
            with self.subTest(args=args):
                status, stdout, stderr = self.run_check(*args)
                self.assertEqual((status, stderr), (0, ""))
                self.assertEqual(stdout, f"WARN {path}:1: sizes: file lines (1600 > 1500)\n")

    def test_size_warning_for_function_body_over_limit(self):
        self.write(RUN, 'trait Job {\n    fn declared(items: [u8; 2]);\n}\n'
                   'pub(crate) unsafe extern "C" fn long(items: [u8; 2]) {\n'
                   + '    // }\n' * 149 + '}\n'
                   + 'fn at_limit() {\n' + '    // filler\n' * 148 + '}\n')
        status, stdout, stderr = self.run_check(RUN)
        self.assertEqual((status, stderr), (0, ""))
        self.assertEqual(stdout, f"WARN {RUN}:4: sizes: function long lines (151 > 150)\n")

    def test_size_warning_counts_only_struct_fields(self):
        fields = '    #[serde(\n        rename = "map",\n    )]\n    pub(crate) r#map: HashMap<K, V>,\n'
        fields += ''.join(f'    field_{index}: u32,\n' for index in range(24))
        self.write(RUN, 'pub struct Wide<K, V> {\n' + fields + '    last: [u32; { 1 }],\n}\n'
                   'struct AtLimit<K, V> {\n' + fields + '}\n'
                   'struct Tuple(' + 'u32, ' * 26 + ');\nstruct Unit;\n')
        status, stdout, stderr = self.run_check(RUN)
        self.assertEqual((status, stderr), (0, ""))
        self.assertEqual(stdout, f"WARN {RUN}:1: sizes: struct Wide fields (26 > 25)\n")

    def test_sizes_default_uses_git_diff_from_merge_base(self):
        changed = "crates/wlr-video/tests/changed name.rs"
        self.write(changed, "// filler\n" * 1600)
        self.write(RUN, "// filler\n" * 1600)
        self.write("tools/changed.py", "# filler\n" * 1600)
        responses = [
            CompletedProcess([], 0, stdout="ancestor\n"),
            CompletedProcess([], 0, stdout=f"{changed}\0tools/changed.py\0deleted.rs\0"),
        ]
        with (
            patch.object(arch_check, "_root", return_value=self.root),
            patch.object(arch_check.subprocess, "run", side_effect=responses) as git,
        ):
            status, stdout, stderr = self.invoke_check()
        self.assertEqual((status, stderr), (0, ""))
        self.assertEqual(stdout, f"WARN {changed}:1: sizes: file lines (1600 > 1500)\n")
        self.assertEqual([call.args[0] for call in git.call_args_list], [
            ["git", "merge-base", "HEAD", "main"], ["git", "diff", "--name-only", "-z", "ancestor"],
        ])

    def test_sizes_git_failure_is_nonblocking(self):
        with (
            patch.object(arch_check, "_root", return_value=self.root),
            patch.object(arch_check.subprocess, "run", side_effect=CalledProcessError(
                128, ["git", "merge-base"], stderr="fatal: no main\nmore detail\n",
            )),
        ):
            self.assertEqual(self.invoke_check(), (0, "", "arch_check: sizes skipped: fatal: no main more detail\n"))

    def test_size_paths_only_limit_warnings(self):
        self.write(RUN, "// filler\n" * 1600)
        self.write(CONTROL, '{"protocol":2}\n')
        status, stdout, stderr = self.run_check(RUN)
        self.assertEqual((status, stderr), (1, ""))
        self.assertEqual(stdout.splitlines(), [
            f"{CONTROL}:1: constants: documentation says 2, PROTOCOL_VERSION is 3",
            f"WARN {RUN}:1: sizes: file lines (1600 > 1500)",
        ])

    def test_sizes_cannot_be_exempted(self):
        self.write(CONFIG, DEPS + self.exception(check="sizes"))
        self.assert_config_error("has unknown check 'sizes'")


if __name__ == "__main__":
    unittest.main()
