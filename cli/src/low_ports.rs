// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! The right to listen on ports below 1024 stays in this process.
//!
//! The runtime image starts the daemon as `aegis` with that one capability,
//! NET_BIND_SERVICE, kept in its ambient set (`docker/runtime-entrypoint.sh`),
//! and a program started by a process inherits the ambient set.

/// Take NET_BIND_SERVICE out of the ambient set, so that this process keeps
/// it and no program it starts is given it. Nothing happens where it is not
/// in the set.
///
/// Called before any thread starts: a thread has sets of its own, copied
/// from the thread that starts it.
#[cfg(target_os = "linux")]
pub fn keep_from_children() {
    const CAP_NET_BIND_SERVICE: libc::c_ulong = 10;
    let unused: libc::c_ulong = 0;
    // SAFETY: PR_CAP_AMBIENT_LOWER reads its integer arguments and touches no
    // memory. It fails only on a kernel with no ambient set, which has
    // nothing to lower.
    unsafe {
        libc::prctl(
            libc::PR_CAP_AMBIENT,
            libc::PR_CAP_AMBIENT_LOWER as libc::c_ulong,
            CAP_NET_BIND_SERVICE,
            unused,
            unused,
        );
    }
}

#[cfg(not(target_os = "linux"))]
pub fn keep_from_children() {}

#[cfg(test)]
mod tests {
    /// A thread started before the call would keep the ambient set, and so
    /// would every program that thread starts. The async runtime starts
    /// threads, so `main` is not its entry point.
    #[test]
    fn main_gives_the_right_up_before_the_async_runtime_starts() {
        let source = include_str!("main.rs");
        let main = &source[source
            .find("\nfn main() ")
            .expect("main is a plain function")..];
        let kept = main
            .find("low_ports::keep_from_children();")
            .expect("main keeps the right from its children");
        let runs = main.find("    run()\n").expect("main runs the program");
        assert!(kept < runs);
    }
}
