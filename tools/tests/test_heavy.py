"""tools/heavy.sh on temporary directories; never touches the real heavy lock."""
from datetime import datetime, timedelta
import fcntl
import os
import re
from pathlib import Path
import shutil
import signal
import subprocess
import tempfile
import time
import unittest

HEAVY = Path(__file__).resolve().parents[1] / 'heavy.sh'


def gone(pid, wait=5.0):
    end = time.monotonic() + wait
    while time.monotonic() < end:
        try:
            state = Path(f'/proc/{pid}/stat').read_text().rsplit(')', 1)[1].split()[0]
        except FileNotFoundError:
            return True
        if state == 'Z':
            return True
        time.sleep(0.05)
    return False


def wait_for(path, wait=5.0):
    end = time.monotonic() + wait
    while time.monotonic() < end:
        if path.exists() and path.read_text().strip():
            return True
        time.sleep(0.02)
    return False


class HeavyTests(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self.tmp.cleanup)
        self.root = Path(self.tmp.name)
        self.art = self.root / 'artifacts'
        self.meminfo = self.root / 'meminfo'
        self.set_mem_gb(16)
        self.env = {**os.environ, 'HEAVY_ARTIFACTS': str(self.art), 'HEAVY_PAUSE_POLL': '0.05',
                    'HEAVY_SLOT_POLL': '0.05', 'HEAVY_MEM_POLL': '0.05',
                    'HEAVY_MEMINFO': str(self.meminfo), 'HEAVY_WAIT_REFRESH': '1'}
        for name in ('HEAVY_TIMEOUT', 'HEAVY_MIN_MEM_GB', 'CARGO_BUILD_JOBS', 'HEAVY_WORKTREES',
                     'HEAVY_WORKTREE_TARGET_BUDGET', 'HEAVY_PROC', 'RUSTC_WRAPPER'):
            self.env.pop(name, None)

    def set_mem_gb(self, gb):
        self.meminfo.write_text(f'MemTotal: 31457280 kB\nMemAvailable: {gb * 1024 * 1024} kB\n')

    def start(self, *args, **env):
        return subprocess.Popen(['/bin/sh', str(HEAVY), *args], cwd=self.root,
                                env={**self.env, **env}, stdin=subprocess.DEVNULL,
                                stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True)

    def run_heavy(self, *args, **env):
        proc = self.start(*args, **env)
        out, err = proc.communicate(timeout=30)
        return proc.returncode, out, err

    def log(self):
        return (self.art / 'heavy-lock.log').read_text()

    def lock_is_free(self, name):
        with open(self.art / name, 'a') as handle:
            try:
                fcntl.flock(handle, fcntl.LOCK_EX | fcntl.LOCK_NB)
            except BlockingIOError:
                return False
            fcntl.flock(handle, fcntl.LOCK_UN)
            return True

    def all_free(self):
        return all(self.lock_is_free(f'cargo-heavy.slot{n}.lock') for n in range(3)) \
            and self.lock_is_free('cargo-heavy.gate.lock')

    def hold(self, *args, **env):
        """Start a heavy command that runs until its release file appears."""
        tag = f'h{len(list(self.root.glob("started-*")))}-{time.monotonic_ns()}'
        started, release = self.root / f'started-{tag}', self.root / f'release-{tag}'
        script = f'echo "jobs=$CARGO_BUILD_JOBS" > {started}; while [ ! -e {release} ]; do sleep 0.05; done'
        proc = self.start(*args, 'sh', '-c', script, **env)
        self.addCleanup(lambda: (release.touch(), proc.communicate(timeout=15)))
        return proc, started, release

    def test_ok_and_failure_are_logged_with_pid_cwd_command(self):
        rc, out, _ = self.run_heavy('echo', 'hello')
        self.assertEqual((rc, out), (0, 'hello\n'))
        rc, _, _ = self.run_heavy('--', 'sh', '-c', 'exit 3')
        self.assertEqual(rc, 3)
        lines = self.log().splitlines()
        self.assertEqual(len(lines), 4)
        self.assertRegex(lines[0], rf'^\S+ pid=\d+ slot=0 cwd={self.root} start limit=2700s cmd=echo hello$')
        self.assertRegex(lines[1], r' end outcome=ok rc=0 wall=\d+s cmd=echo hello$')
        self.assertRegex(lines[3], r' end outcome=exit=3 rc=3 wall=\d+s cmd=sh -c exit 3$')

    def test_timeout_terminates_process_group_and_releases_lock(self):
        pids = self.root / 'pids'
        start = time.monotonic()
        rc, _, err = self.run_heavy('sh', '-c', f'sleep 60 & echo "$$ $!" > {pids}; wait',
                                    HEAVY_TIMEOUT='1s')
        self.assertEqual(rc, 124)
        self.assertLess(time.monotonic() - start, 15)
        self.assertIn('exceeded HEAVY_TIMEOUT=1s', err)
        for pid in map(int, pids.read_text().split()):
            self.assertTrue(gone(pid), pid)
        self.assertTrue(self.all_free())
        self.assertRegex(self.log().splitlines()[-1], r' end outcome=timeout rc=124 ')

    def test_sigterm_to_wrapper_stops_command_and_releases_lock(self):
        pid_file = self.root / 'pid'
        proc = self.start('sh', '-c', f'echo $$ > {pid_file}; exec sleep 60')
        self.assertTrue(wait_for(pid_file))
        proc.send_signal(signal.SIGTERM)
        proc.communicate(timeout=15)
        self.assertNotEqual(proc.returncode, 0)
        self.assertTrue(gone(int(pid_file.read_text())))
        self.assertTrue(self.all_free())

    def test_waits_for_pause_flag_inside_lock(self):
        self.art.mkdir()
        flag = self.art / 'PAUSE-HEAVY'
        flag.touch()
        marker = self.root / 'ran'
        proc = self.start('touch', str(marker))
        time.sleep(0.5)
        self.assertIsNone(proc.poll())
        self.assertFalse(marker.exists())
        self.assertFalse(self.lock_is_free('cargo-heavy.slot0.lock'),
                         'pause is awaited while holding the slot')
        flag.unlink()
        proc.communicate(timeout=10)
        self.assertEqual(proc.returncode, 0)
        self.assertTrue(marker.exists())

    def test_no_pause_wait_ignores_flag(self):
        self.art.mkdir()
        (self.art / 'PAUSE-HEAVY').touch()
        rc, out, _ = self.run_heavy('--no-pause-wait', 'echo', 'x')
        self.assertEqual((rc, out), (0, 'x\n'))

    def test_three_run_in_parallel_fourth_waits(self):
        held = [self.hold() for _ in range(3)]
        for _, started, _ in held:
            self.assertTrue(wait_for(started))
            self.assertEqual(started.read_text().strip(), 'jobs=4', 'default CARGO_BUILD_JOBS')
        fourth, started4, release4 = self.hold()
        time.sleep(0.5)
        self.assertFalse(started4.exists(), 'fourth waits for a slot')
        held[1][2].touch()
        held[1][0].communicate(timeout=10)
        self.assertTrue(wait_for(started4))
        release4.touch()
        fourth.communicate(timeout=10)
        self.assertEqual(fourth.returncode, 0)
        slots = dict(re.findall(r'pid=(\d+) slot=(\S+) cwd=\S+ start', self.log()))
        self.assertEqual(sorted(slots[str(p.pid)] for p, _, _ in held), ['0', '1', '2'])
        self.assertEqual(slots[str(fourth.pid)], slots[str(held[1][0].pid)], 'took the freed slot')

    def test_explicit_cargo_build_jobs_is_kept(self):
        rc, out, _ = self.run_heavy('sh', '-c', 'echo "$CARGO_BUILD_JOBS"', CARGO_BUILD_JOBS='2')
        self.assertEqual((rc, out), (0, '2\n'))
        rc, out, _ = self.run_heavy('--exclusive', 'sh', '-c', 'echo "$CARGO_BUILD_JOBS"',
                                    CARGO_BUILD_JOBS='2')
        self.assertEqual((rc, out), (0, '2\n'))

    def test_rustc_wrapper_defaults_to_sccache_when_available(self):
        bin_dir = self.root / 'bin'
        bin_dir.mkdir()
        for name in ('awk', 'date', 'dirname', 'flock', 'git', 'ionice', 'mkdir', 'nice', 'numfmt', 'timeout'):
            found = shutil.which(name)
            self.assertIsNotNone(found, name)
            (bin_dir / name).symlink_to(Path(found).absolute())
        sccache = self.root / 'sccache'
        sccache.write_text('#!/bin/sh\nexit 0\n')
        sccache.chmod(0o755)
        with_sccache = os.pathsep.join((str(self.root), str(bin_dir)))
        cases = (
            (with_sccache, {}, 'sccache'),
            (str(bin_dir), {}, '<unset>'),
            (with_sccache, {'RUSTC_WRAPPER': ''}, ''),
            (with_sccache, {'RUSTC_WRAPPER': 'custom-wrapper'}, 'custom-wrapper'),
        )
        for path, env, expected in cases:
            with self.subTest(expected=expected):
                rc, out, err = self.run_heavy('/bin/sh', '-c', r'printf "%s\n" "${RUSTC_WRAPPER-<unset>}"',
                                             PATH=path, **env)
                self.assertEqual(rc, 0, err)
                self.assertEqual(out, expected + '\n')

    def test_cargo_build_jobs_above_the_rule_is_capped(self):
        rc, out, _ = self.run_heavy('sh', '-c', 'echo "$CARGO_BUILD_JOBS"', CARGO_BUILD_JOBS='16')
        self.assertEqual((rc, out), (0, '4\n'))
        rc, out, _ = self.run_heavy('--exclusive', 'sh', '-c', 'echo "$CARGO_BUILD_JOBS"',
                                    CARGO_BUILD_JOBS='16')
        self.assertEqual((rc, out), (0, '6\n'))
        rc, out, _ = self.run_heavy('--exclusive', 'sh', '-c', 'echo "$CARGO_BUILD_JOBS"',
                                    CARGO_BUILD_JOBS='lots')
        self.assertEqual((rc, out), (0, '6\n'))

    def test_exclusive_waits_for_running_and_blocks_new(self):
        first, started1, release1 = self.hold()
        self.assertTrue(wait_for(started1))
        excl, started_x, release_x = self.hold('--exclusive')
        time.sleep(0.5)
        self.assertFalse(started_x.exists(), 'exclusive waits for the running command')
        late, started_late, release_late = self.hold()
        time.sleep(0.5)
        self.assertFalse(started_late.exists(), 'new command waits behind the exclusive one')
        release1.touch()
        first.communicate(timeout=10)
        self.assertTrue(wait_for(started_x))
        self.assertEqual(started_x.read_text().strip(), 'jobs=6', 'exclusive default CARGO_BUILD_JOBS')
        time.sleep(0.3)
        self.assertFalse(started_late.exists(), 'nothing runs beside the exclusive one')
        for n in range(3):
            self.assertFalse(self.lock_is_free(f'cargo-heavy.slot{n}.lock'))
        release_x.touch()
        excl.communicate(timeout=10)
        self.assertEqual(excl.returncode, 0)
        self.assertTrue(wait_for(started_late))
        release_late.touch()
        late.communicate(timeout=10)
        self.assertIn('slot=exclusive ', self.log())
        self.assertTrue(self.all_free())

    def test_waits_for_slots_held_by_others(self):
        self.art.mkdir()
        marker = self.root / 'ran'
        handles = [open(self.art / f'cargo-heavy.slot{n}.lock', 'a') for n in range(3)]
        try:
            for handle in handles:
                fcntl.flock(handle, fcntl.LOCK_EX)
            proc = self.start('touch', str(marker))
            time.sleep(0.5)
            self.assertFalse(marker.exists())
        finally:
            for handle in handles:
                handle.close()
        proc.communicate(timeout=10)
        self.assertEqual(proc.returncode, 0)
        self.assertTrue(marker.exists())

    def test_memory_guard_waits_and_logs_once(self):
        self.set_mem_gb(2)
        marker = self.root / 'ran'
        for mode in ((), ('--exclusive',)):
            marker.unlink(missing_ok=True)
            proc = self.start(*mode, 'touch', str(marker))
            time.sleep(0.6)
            self.assertIsNone(proc.poll(), mode)
            self.assertFalse(marker.exists(), mode)
            self.set_mem_gb(7)
            proc.communicate(timeout=10)
            self.assertEqual(proc.returncode, 0)
            self.assertTrue(marker.exists())
            self.set_mem_gb(2)
        waits = [line for line in self.log().splitlines() if 'wait reason=memory' in line]
        self.assertEqual(len(waits), 2, 'one line per waiting command')
        self.assertIn('available=2048MB need=6GB', waits[0])
        self.assertEqual(self.run_heavy('true', HEAVY_MIN_MEM_GB='1')[0], 0)
        self.assertEqual(self.run_heavy('true', HEAVY_MIN_MEM_GB='x')[0], 2)

    def test_timeout_limits(self):
        self.assertEqual(self.run_heavy('true', HEAVY_TIMEOUT='120m')[0], 0)
        self.assertEqual(self.run_heavy('true', HEAVY_TIMEOUT='2h')[0], 0)
        for bad in ('121m', '3h', '7201', 'abc', '0', '5d', '1.5m'):
            rc, _, err = self.run_heavy('true', HEAVY_TIMEOUT=bad)
            self.assertEqual(rc, 2, bad)
            self.assertIn('HEAVY_TIMEOUT', err)
        self.assertEqual(self.run_heavy()[0], 2)

    @unittest.skipUnless(shutil.which('git'), 'git required')
    def test_lock_lives_in_main_checkout_from_a_worktree(self):
        repo, tree = self.root / 'repo', self.root / 'tree'
        git = ['git', '-c', 'user.name=t', '-c', 'user.email=t@t', '-c', 'init.defaultBranch=main']
        subprocess.run([*git, 'init', '-q', str(repo)], check=True)
        (repo / 'tools').mkdir()
        shutil.copy(HEAVY, repo / 'tools/heavy.sh')
        subprocess.run([*git, '-C', str(repo), 'add', '.'], check=True)
        subprocess.run([*git, '-C', str(repo), 'commit', '-qm', 'x'], check=True)
        subprocess.run([*git, '-C', str(repo), 'worktree', 'add', '-q', str(tree)], check=True)
        env = {k: v for k, v in self.env.items() if k != 'HEAVY_ARTIFACTS'}
        result = subprocess.run(['/bin/sh', str(tree / 'tools/heavy.sh'), 'true'], cwd=tree,
                                env=env, capture_output=True, text=True, timeout=30)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertTrue((repo / 'artifacts/cargo-heavy.slot0.lock').is_file())
        self.assertFalse((repo / 'artifacts/cargo-heavy.lock').exists())
        self.assertIn(f'cwd={tree} ', (repo / 'artifacts/heavy-lock.log').read_text())
        self.assertFalse((tree / 'artifacts').exists())


class WorktreeTargetGcTests(unittest.TestCase):
    """LRU cleanup of worktree target dirs on fake worktrees, a fake /proc and log."""

    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self.tmp.cleanup)
        self.root = Path(self.tmp.name)
        self.art, self.trees, self.proc = self.root / 'artifacts', self.root / 'wt', self.root / 'proc'
        for path in (self.art / 'worktree-target-size', self.trees, self.proc):
            path.mkdir(parents=True)
        meminfo = self.root / 'meminfo'
        meminfo.write_text('MemAvailable: 33554432 kB\n')
        self.env = {**os.environ, 'HEAVY_ARTIFACTS': str(self.art), 'HEAVY_WORKTREES': str(self.trees),
                    'HEAVY_PROC': str(self.proc), 'HEAVY_MEMINFO': str(meminfo),
                    'HEAVY_SLOT_POLL': '0.05', 'HEAVY_WORKTREE_TARGET_BUDGET': '150M',
                    'HEAVY_WAIT_REFRESH': '1'}
        self.env.pop('HEAVY_TIMEOUT', None)
        self.current = self.tree('cur', mb=50, idle_h=0)

    def tree(self, name, mb, idle_h=None, mtime_h=0):
        """A worktree with target/ of cached size mb; idle_h puts its last use in the log."""
        target = self.trees / name / 'target'
        target.mkdir(parents=True)
        (target / 'blob').write_text('x')
        (self.art / 'worktree-target-size' / name).write_text(f'{mb * 1024}\n')
        old = time.time() - mtime_h * 3600
        os.utime(target, (old, old))
        if idle_h is not None:
            stamp = (datetime.now().astimezone() - timedelta(hours=idle_h)).isoformat(timespec='seconds')
            with open(self.art / 'heavy-lock.log', 'a') as log:
                log.write(f'{stamp} pid=1 slot=0 cwd={self.trees / name}/crates/x end outcome=ok rc=0 '
                          'wall=1s cmd=cargo check\n')
        return self.trees / name

    def fake_process(self, pid, comm, cwd, args):
        entry = self.proc / str(pid)
        entry.mkdir()
        (entry / 'comm').write_text(comm + '\n')
        (entry / 'cmdline').write_bytes(b'\0'.join(a.encode() for a in args) + b'\0')
        (entry / 'cwd').symlink_to(cwd)

    def run_heavy(self, *args, **env):
        result = subprocess.run(['/bin/sh', str(HEAVY), *args, 'true'], cwd=self.current,
                                env={**self.env, **env}, capture_output=True, text=True, timeout=30)
        self.assertEqual(result.returncode, 0, result.stderr)
        return (self.art / 'heavy-lock.log').read_text()

    def alive(self, *names):
        return {name for name in names if (self.trees / name / 'target').exists()}

    def test_least_recently_used_go_first_until_below_80_percent(self):
        self.tree('a', mb=50, idle_h=10)
        self.tree('b', mb=50, mtime_h=5)  # no log entry: target mtime
        self.tree('c', mb=50, idle_h=3)
        log = self.run_heavy()
        self.assertEqual(self.alive('a', 'b', 'c', 'cur'), {'c', 'cur'})
        self.assertIn(f'gc-worktree {self.trees / "a"} 50MB idle=10h', log)
        self.assertIn(f'gc-worktree {self.trees / "b"} 50MB idle=5h', log)
        self.assertLess(log.index(f'gc-worktree {self.trees / "a"}'),
                        log.index(f'gc-worktree {self.trees / "b"}'))
        self.assertFalse((self.art / 'worktree-target-size/a').exists())
        self.assertTrue((self.trees / 'a').is_dir(), 'only target/ goes')

    def test_under_budget_nothing_is_removed(self):
        self.tree('a', mb=50, idle_h=10)
        log = self.run_heavy(HEAVY_WORKTREE_TARGET_BUDGET='200M')
        self.assertEqual(self.alive('a', 'cur'), {'a', 'cur'})
        self.assertNotIn('gc-worktree', log)

    @unittest.skipUnless(shutil.which('git'), 'git required')
    def test_discovers_linked_worktrees_in_independent_directories(self):
        repo = self.root / 'main checkout'
        idle = self.root / 'first parent' / 'idle checkout'
        fresh = self.root / 'second parent' / 'fresh checkout'
        env = {k: v for k, v in self.env.items()
               if not k.startswith('GIT_') and k not in ('HEAVY_ARTIFACTS', 'HEAVY_WORKTREES')}
        env.update(GIT_CONFIG_NOSYSTEM='1', GIT_CONFIG_GLOBAL=os.devnull)
        git = ['git', '-c', 'user.name=t', '-c', 'user.email=t@t', '-c', 'init.defaultBranch=main']
        subprocess.run([*git, 'init', '-q', str(repo)], env=env, check=True)
        (repo / 'tools').mkdir()
        shutil.copy(HEAVY, repo / 'tools/heavy.sh')
        subprocess.run([*git, '-C', str(repo), 'add', '.'], env=env, check=True)
        subprocess.run([*git, '-C', str(repo), 'commit', '-qm', 'fixture'], env=env, check=True)
        for path in (idle, fresh):
            subprocess.run([*git, '-C', str(repo), 'worktree', 'add', '-q', '--detach', str(path)],
                           env=env, check=True)

        artifacts = repo / 'artifacts'
        sizes = artifacts / 'worktree-target-size'
        sizes.mkdir(parents=True)
        old = time.time() - 10 * 3600
        for path, mb in ((repo, 80), (idle, 80), (fresh, 160)):
            target = path / 'target'
            target.mkdir()
            (target / 'blob').write_text('x')
            (sizes / path.name).write_text(f'{mb * 1024}\n')
            if path != idle:
                os.utime(target, (old, old))
        fresh_size = sizes / fresh.name
        os.utime(fresh_size, (old, old))
        log = artifacts / 'heavy-lock.log'
        with log.open('w') as handle:
            for cwd, idle_h in ((idle / 'crates/x', 8), (fresh, 1)):
                stamp = (datetime.now().astimezone() - timedelta(hours=idle_h)).isoformat(timespec='seconds')
                handle.write(f'{stamp} pid=1 slot=0 cwd={cwd} end outcome=ok rc=0 wall=1s cmd=true\n')
        result = subprocess.run(['/bin/sh', str(repo / 'tools/heavy.sh'), 'true'], cwd=repo,
                                env=env, capture_output=True, text=True, timeout=30)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertLess(int(fresh_size.read_text()), 1024, 'background du refreshed the stale cache')
        self.assertEqual(int((sizes / repo.name).read_text()), 80 * 1024)
        self.assertIn(f'gc-worktree {idle} 80MB idle=8h', log.read_text())
        self.assertTrue(idle.is_dir())
        self.assertFalse((idle / 'target').exists())
        for path in (repo, fresh):
            self.assertTrue((path / 'target/blob').is_file(), path)

    def test_fresh_current_and_busy_worktrees_are_kept(self):
        self.tree('fresh', mb=100, idle_h=1)
        self.tree('fresh-mtime', mb=100, mtime_h=1)
        busy_cwd = self.tree('busy-cwd', mb=100, idle_h=10)
        self.tree('busy-args', mb=100, idle_h=10)
        self.tree('queued', mb=100, idle_h=10)
        self.fake_process(101, 'cargo', busy_cwd / 'crates', ['cargo', 'build'])
        self.fake_process(102, 'rustc', self.root, ['rustc', f'{self.trees}/busy-args/src/lib.rs'])
        self.fake_process(103, 'sh', self.trees / 'queued', ['sh', 'tools/heavy.sh', 'cargo', 'test'])
        log = self.run_heavy('--exclusive', HEAVY_WORKTREE_TARGET_BUDGET='100M')
        names = ('fresh', 'fresh-mtime', 'busy-cwd', 'busy-args', 'queued', 'cur')
        self.assertEqual(self.alive(*names), set(names))
        self.assertNotIn('gc-worktree', log)

    def test_unrelated_process_does_not_protect(self):
        self.tree('a', mb=200, idle_h=30)
        self.fake_process(104, 'vim', self.trees / 'a', ['vim'])
        log = self.run_heavy('--exclusive')
        self.assertEqual(self.alive('a', 'cur'), {'cur'})
        self.assertRegex(log, r'slot=exclusive cwd=\S+ gc-worktree \S+/a 200MB idle=30h ')
        self.assertLess(int((self.art / 'worktree-target-size/cur').read_text()), 1024,
                        'background du refreshed this worktree')

    def test_bad_budget(self):
        result = subprocess.run(['/bin/sh', str(HEAVY), 'true'], cwd=self.current,
                                env={**self.env, 'HEAVY_WORKTREE_TARGET_BUDGET': 'x'},
                                capture_output=True, text=True, timeout=30)
        self.assertEqual(result.returncode, 2)
        self.assertIn('HEAVY_WORKTREE_TARGET_BUDGET', result.stderr)


if __name__ == '__main__':
    unittest.main()
