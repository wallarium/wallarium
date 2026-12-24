//! How a process ended that is not a child of this one.

use std::{io, os::fd::BorrowedFd, os::unix::process::ExitStatusExt as _, process::ExitStatus};

use rustix::ioctl;

/// `struct pidfd_info` as Linux 6.13 defined it (`PIDFD_INFO_SIZE_VER0`).
#[repr(C)]
#[derive(Default)]
struct PidfdInfo {
    mask: u64,
    cgroup: u64,
    /// pid, tgid, ppid and the eight user and group IDs.
    ids: [u32; 11],
    exit_code: i32,
}

const PIDFD_INFO_EXIT: u64 = 1 << 3;
const PIDFD_GET_INFO: ioctl::Opcode = ioctl::opcode::read_write::<PidfdInfo>(0xFF, 11);

/// The status the process of `pidfd` ended with. The pidfd must have been
/// opened while the process ran. `None`: it runs, or this kernel does not tell
/// (before Linux 6.15).
///
/// # Errors
/// Any other failure of the kernel call.
pub fn exit_status(pidfd: BorrowedFd<'_>) -> io::Result<Option<ExitStatus>> {
    let mut info = PidfdInfo {
        mask: PIDFD_INFO_EXIT,
        ..PidfdInfo::default()
    };
    #[allow(unsafe_code, reason = "PIDFD_GET_INFO has no safe wrapper in rustix")]
    // SAFETY: the opcode carries the size of `PidfdInfo`, a plain struct of
    // integers laid out as the kernel's first version, and the kernel writes
    // no more than that size into it.
    let asked = unsafe {
        ioctl::ioctl(
            pidfd,
            ioctl::Updater::<PIDFD_GET_INFO, PidfdInfo>::new(&mut info),
        )
    };
    match asked {
        Ok(()) if info.mask & PIDFD_INFO_EXIT != 0 => {
            Ok(Some(ExitStatus::from_raw(info.exit_code)))
        }
        // ESRCH: ended, and nothing was kept. The others: the call or its size
        // is not known.
        Ok(())
        | Err(
            rustix::io::Errno::SRCH
            | rustix::io::Errno::NOTTY
            | rustix::io::Errno::INVAL
            | rustix::io::Errno::OPNOTSUPP,
        ) => Ok(None),
        Err(error) => Err(error.into()),
    }
}

#[cfg(test)]
mod tests {
    use std::{
        io::{BufRead as _, BufReader, Write as _},
        os::fd::AsFd as _,
        process::{Command, Stdio},
        time::Duration,
    };

    use super::*;

    /// The grandchild ends as `script` says once it is told to.
    fn ended_by(script: &str) -> Option<ExitStatus> {
        let mut parent = Command::new("sh")
            .args([
                "-c",
                r#"exec 3<&0; sh -c 'ulimit -c 0; read -r go; eval "$1"' sh "$1" <&3 >/dev/null & echo $!"#,
                "sh",
                script,
            ])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut line = String::new();
        BufReader::new(parent.stdout.take().unwrap())
            .read_line(&mut line)
            .unwrap();
        let pid = rustix::process::Pid::from_raw(line.trim().parse().unwrap()).unwrap();
        let pidfd = rustix::process::pidfd_open(pid, rustix::process::PidfdFlags::empty()).unwrap();
        assert_eq!(exit_status(pidfd.as_fd()).unwrap(), None, "it runs");
        let mut input = parent.stdin.take().unwrap();
        assert!(parent.wait().unwrap().success());
        input.write_all(b"go\n").unwrap();
        let mut ended = [rustix::event::PollFd::new(
            &pidfd,
            rustix::event::PollFlags::IN,
        )];
        let limit = Duration::from_secs(10).try_into().unwrap();
        assert_eq!(rustix::event::poll(&mut ended, Some(&limit)).unwrap(), 1);
        // Its new parent takes it off the table a moment later.
        std::thread::sleep(Duration::from_millis(100));
        exit_status(pidfd.as_fd()).unwrap()
    }

    #[test]
    fn a_process_of_another_tells_its_code_or_its_signal() {
        let Some(status) = ended_by("exit 101") else {
            eprintln!("skipped: this kernel does not tell (needs Linux 6.15)");
            return;
        };
        assert_eq!(status.code(), Some(101));
        assert_eq!(ended_by("exit 0").unwrap().code(), Some(0));
        assert_eq!(ended_by("kill -11 $$").unwrap().signal(), Some(11));
        assert_eq!(ended_by("kill -9 $$").unwrap().signal(), Some(9));
    }
}
