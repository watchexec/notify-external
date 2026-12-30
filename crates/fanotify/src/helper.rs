//! Watching whole filesystems from a program that doesn't have root.
//!
//! A small process starts as root, and sends the events through a socket. Once the first directory is watched, it
//! gives up all other rights: it becomes the user `nobody`, who can still open directories by their identity
//! (`CAP_DAC_READ_SEARCH`), and a filter only lets it open directories, not files. So more directories can be
//! watched later, but only on the same filesystem.
//!
//! It only sends what happens in the watched directories. It doesn't check which directories the user
//! can look into, so it's only for users who may know all file names there.

use crate::WholeFanotifyWatcher;
use notify::{Config, EventHandler, EventKindMask, Result};
use notify_relay::{Connection, RelayWatcher, Server};
use std::{
    io,
    os::{
        fd::{AsFd, OwnedFd},
        unix::net::UnixStream,
    },
    process::{Command, Stdio},
};

/// Starts the helper with a command, such as `sudo notify-fanotify-helper`, again if it ends unexpectedly.
///
/// The command has to end up in [`run`], with its standard input as it's given here.
pub fn watcher(
    event_handler: impl EventHandler,
    config: Config,
    mut command: impl FnMut() -> Command + Send + 'static,
) -> Result<RelayWatcher> {
    let connect = move || {
        let (here, there) = UnixStream::pair()?;
        let mut child = command()
            .stdin(Stdio::from(OwnedFd::from(there)))
            .stdout(Stdio::null())
            .spawn()?;
        // It ends when the connection does.
        std::thread::spawn(move || child.wait());
        Connection::try_from(here)
    };
    RelayWatcher::connect(event_handler, config, connect, |path| path.to_owned())
}

/// What the helper does, until the other side is gone.
pub fn run() -> Result<()> {
    let socket = UnixStream::from(io::stdin().as_fd().try_clone_to_owned()?);
    // What isn't wanted is left out on the other side, but this is never of use.
    let config =
        Config::default().with_event_kinds(EventKindMask::CORE | EventKindMask::ACCESS_CLOSE);
    let resolve = |path: &std::path::Path| Ok(path.to_owned());
    let mut server = Server::<WholeFanotifyWatcher>::new(socket.try_into()?, config, resolve)?;
    if server.step()? {
        server
            .watcher()
            .run(|| give_up_rights().expect("giving up rights"))?;
        give_up_rights()?;
        only_directories()?;
        server.run()?;
    }
    Ok(())
}

fn check(result: libc::c_long) -> io::Result<()> {
    if result < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// For this thread.
fn give_up_rights() -> io::Result<()> {
    const NOBODY: libc::c_long = 65534;
    const CAP_DAC_READ_SEARCH: u32 = 1 << 2;
    const VERSION_3: u32 = 0x2008_0522;
    let head = [VERSION_3, 0];
    let data = [CAP_DAC_READ_SEARCH, CAP_DAC_READ_SEARCH, 0, 0, 0, 0];
    // SAFETY: These only change the thread, and the kernel reads both arrays.
    unsafe {
        check(libc::prctl(libc::PR_SET_KEEPCAPS, 1, 0, 0, 0).into())?;
        // The functions of libc would be for all threads, but the capabilities aren't.
        check(libc::syscall(
            libc::SYS_setgroups,
            0,
            std::ptr::null::<libc::gid_t>(),
        ))?;
        check(libc::syscall(libc::SYS_setresgid, NOBODY, NOBODY, NOBODY))?;
        check(libc::syscall(libc::SYS_setresuid, NOBODY, NOBODY, NOBODY))?;
        check(libc::syscall(
            libc::SYS_capset,
            head.as_ptr(),
            data.as_ptr(),
        ))?;
        check(libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0).into())
    }
}

/// For all threads: only what is needed from now on, and nothing that opens a file.
fn only_directories() -> io::Result<()> {
    #[cfg(target_arch = "x86_64")]
    const ARCHITECTURE: u32 = 0xc000_003e;
    #[cfg(target_arch = "aarch64")]
    const ARCHITECTURE: u32 = 0xc000_00b7;
    let op = |code: u32, jt, jf, k| libc::sock_filter {
        code: code as u16,
        jt,
        jf,
        k,
    };
    let load = |at| op(libc::BPF_LD | libc::BPF_W | libc::BPF_ABS, 0, 0, at);
    let ret = |value| op(libc::BPF_RET | libc::BPF_K, 0, 0, value);
    let equal = |k, jt, jf| op(libc::BPF_JMP | libc::BPF_JEQ | libc::BPF_K, jt, jf, k);
    let mut program = vec![
        load(4),
        equal(ARCHITECTURE, 1, 0),
        ret(libc::SECCOMP_RET_KILL_PROCESS),
        load(0),
    ];
    #[rustfmt::skip]
    let calls = [
        libc::SYS_read, libc::SYS_write, libc::SYS_sendto, libc::SYS_recvfrom, libc::SYS_lseek,
        libc::SYS_epoll_pwait, libc::SYS_close, libc::SYS_name_to_handle_at, libc::SYS_fstatfs,
        libc::SYS_fstat, libc::SYS_newfstatat, libc::SYS_statx, libc::SYS_readlinkat,
        libc::SYS_getdents64, libc::SYS_getcwd, libc::SYS_getrandom, libc::SYS_fanotify_mark, libc::SYS_futex, libc::SYS_mmap,
        libc::SYS_munmap, libc::SYS_mremap, libc::SYS_mprotect, libc::SYS_brk, libc::SYS_madvise,
        libc::SYS_clock_nanosleep, libc::SYS_rt_sigreturn, libc::SYS_rt_sigprocmask, libc::SYS_sigaltstack,
        libc::SYS_fcntl, libc::SYS_exit, libc::SYS_exit_group,
        #[cfg(target_arch = "x86_64")] libc::SYS_epoll_wait,
        #[cfg(target_arch = "x86_64")] libc::SYS_readlink,
    ];
    for call in calls {
        program.extend([equal(call as u32, 0, 1), ret(libc::SECCOMP_RET_ALLOW)]);
    }
    // Both have the flags as the third argument.
    let is_directory = op(
        libc::BPF_JMP | libc::BPF_JSET | libc::BPF_K,
        0,
        1,
        libc::O_DIRECTORY as u32,
    );
    program.extend([
        equal(libc::SYS_openat as u32, 1, 0),
        equal(libc::SYS_open_by_handle_at as u32, 0, 3),
        load(16 + 2 * 8),
        is_directory,
        ret(libc::SECCOMP_RET_ALLOW),
        ret(libc::SECCOMP_RET_ERRNO | libc::EPERM as u32),
    ]);
    let program = libc::sock_fprog {
        len: program.len() as u16,
        filter: program.as_mut_ptr(),
    };
    // SAFETY: The kernel copies the program.
    let result = unsafe {
        libc::syscall(
            libc::SYS_seccomp,
            libc::SECCOMP_SET_MODE_FILTER,
            libc::SECCOMP_FILTER_FLAG_TSYNC,
            &program,
        )
    };
    if result > 0 {
        return Err(io::Error::other("a thread kept its rights"));
    }
    check(result)
}
