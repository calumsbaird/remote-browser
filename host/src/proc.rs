//! Child processes the host owns: each in its own process group, stopped with the host.
use std::time::{Duration, Instant};

use tokio::process::{Child, Command};

/// Put the child in a process group of its own, so stopping it reaches everything it starts,
/// and have the kernel send it SIGTERM if the host dies without cleaning up.
pub fn own(cmd: &mut Command) {
    cmd.process_group(0);
    // SAFETY: prctl is async-signal-safe and touches no memory of ours.
    unsafe {
        cmd.pre_exec(|| {
            if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGTERM) != 0 {
                return Err(std::io::Error::last_os_error());
            }
            // If the host died between fork and prctl, stop now.
            if libc::getppid() == 1 {
                libc::raise(libc::SIGTERM);
            }
            Ok(())
        });
    }
}

fn group_alive(pgid: i32) -> bool {
    // SAFETY: signal 0 only checks that the group exists.
    unsafe { libc::kill(-pgid, 0) == 0 }
}

/// Stop the children's process groups, newest first: SIGTERM, then SIGKILL after `grace`.
pub fn stop_all(children: &mut Vec<Child>, grace: Duration) {
    let groups: Vec<i32> = children.iter().rev().filter_map(|c| c.id()).map(|p| p as i32).collect();
    for &g in &groups {
        // SAFETY: plain signal to a group this host started.
        unsafe { libc::kill(-g, libc::SIGTERM) };
        let end = Instant::now() + grace;
        while group_alive(g) && Instant::now() < end {
            // Reap our own child so it does not linger as a zombie and keep the group alive.
            for c in children.iter_mut() {
                let _ = c.try_wait();
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        if group_alive(g) {
            unsafe { libc::kill(-g, libc::SIGKILL) };
        }
    }
    for c in children.iter_mut() {
        let _ = c.try_wait();
    }
    children.clear();
}

/// Whether a process with this id exists.
pub fn pid_alive(pid: i32) -> bool {
    // SAFETY: signal 0 only checks that the process exists.
    pid > 0 && (unsafe { libc::kill(pid, 0) } == 0 || std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM))
}

/// Stop a child and everything it started at once, without waiting. Tokio reaps it.
pub fn kill_now(mut child: Child) {
    if let Some(pid) = child.id() {
        // SAFETY: plain signal to a group this host started.
        unsafe { libc::kill(-(pid as i32), libc::SIGKILL) };
    }
    let _ = child.start_kill();
}

/// Give the child these of our file descriptors at these numbers, e.g. a pipe at fd 3.
pub fn map_fds(cmd: &mut Command, fds: Vec<(std::os::fd::RawFd, std::os::fd::RawFd)>) {
    // SAFETY: only fcntl, dup2 and close, which are async-signal-safe, on a list made beforehand.
    unsafe {
        cmd.pre_exec(move || {
            // Move every source above the targets first, so placing one cannot overwrite another.
            let mut moved = [(-1, -1); 8];
            for (i, &(from, to)) in fds.iter().enumerate().take(8) {
                let fd = libc::fcntl(from, libc::F_DUPFD, 10);
                if fd < 0 {
                    return Err(std::io::Error::last_os_error());
                }
                moved[i] = (fd, to);
            }
            for &(fd, to) in moved.iter().take(fds.len().min(8)) {
                if libc::dup2(fd, to) < 0 {
                    return Err(std::io::Error::last_os_error());
                }
                libc::close(fd);
            }
            Ok(())
        });
    }
}
