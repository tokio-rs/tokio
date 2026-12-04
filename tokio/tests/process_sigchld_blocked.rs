#![cfg(feature = "process")]
#![warn(rust_2018_idioms)]
#![cfg(all(target_os = "macos", not(miri)))] // Miri cannot run system commands

use std::time::{Duration, Instant};

/// Blocks or unblocks `SIGCHLD` on the calling thread.
fn set_sigchld_blocked(blocked: bool) {
    unsafe {
        let mut set = std::mem::MaybeUninit::<libc::sigset_t>::uninit();
        assert_eq!(libc::sigemptyset(set.as_mut_ptr()), 0);
        let mut set = set.assume_init();
        assert_eq!(libc::sigaddset(&mut set, libc::SIGCHLD), 0);
        let how = if blocked {
            libc::SIG_BLOCK
        } else {
            libc::SIG_UNBLOCK
        };
        assert_eq!(libc::pthread_sigmask(how, &set, std::ptr::null_mut()), 0);
    }
}

fn wait_without_sigchld() {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();

    rt.block_on(async {
        for _ in 0..5 {
            let mut child = tokio::process::Command::new("true").spawn().unwrap();

            tokio::select! {
                biased;
                _ = tokio::time::sleep(Duration::from_secs(3)) => {
                    panic!("Child::wait timed out even though the child exited");
                }
                _ = child.wait() => {}
            }
        }

        let mut child = tokio::process::Command::new("sleep")
            .arg("0.1")
            .spawn()
            .unwrap();

        // Poll the timer first: unlike `timeout`, this does not re-poll
        // `Child::wait` when it expires, so a missing wakeup is a failure.
        tokio::select! {
            biased;
            _ = tokio::time::sleep(Duration::from_secs(3)) => {
                panic!("Child::wait timed out even though the child exited");
            }
            _ = child.wait() => {}
        }
    });
}

/// `Child::wait` must not depend on `SIGCHLD` being delivered: on macOS,
/// signals are blocked on libdispatch/XPC/Swift Concurrency threads, and a
/// child spawned from one of those threads must still be reaped.
#[test]
fn child_wait_wakes_with_sigchld_blocked() {
    set_sigchld_blocked(true);

    // Fork so the child process has a single thread whose mask has SIGCHLD
    // blocked. Other threads in this process could otherwise receive SIGCHLD
    // and hide the bug.
    let pid = unsafe { libc::fork() };
    assert!(pid >= 0, "fork failed");

    if pid == 0 {
        let code = match std::panic::catch_unwind(wait_without_sigchld) {
            Ok(()) => 0,
            Err(_) => 1,
        };
        unsafe { libc::_exit(code) };
    }

    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let mut status = 0;
        let ret = unsafe { libc::waitpid(pid, &mut status, libc::WNOHANG) };
        if ret == pid {
            set_sigchld_blocked(false);
            assert!(libc::WIFEXITED(status), "forked child did not exit");
            assert_eq!(
                libc::WEXITSTATUS(status),
                0,
                "forked child reported a failure"
            );
            return;
        }
        assert_eq!(
            ret,
            0,
            "waitpid failed: {}",
            std::io::Error::last_os_error()
        );

        if Instant::now() >= deadline {
            unsafe {
                libc::kill(pid, libc::SIGKILL);
                libc::waitpid(pid, &mut status, 0);
            }
            set_sigchld_blocked(false);
            panic!("forked child did not finish within 10s");
        }

        std::thread::sleep(Duration::from_millis(20));
    }
}
