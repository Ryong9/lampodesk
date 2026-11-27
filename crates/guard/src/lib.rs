//! A limit on the memory one lampodesk program may use, enforced by the program itself.
//!
//! These programs run unattended and for a long time, some of them in windows nobody is looking
//! at. A leak in one of them once grew by 190 MB a second and froze the machine it ran on before
//! anybody noticed. No amount of care rules out the next one, so each program watches its own
//! memory and stops itself well before the machine is in danger: losing a session is an
//! annoyance, losing the machine is not.
//!
//! The limit is on memory only. A program that spins a processor makes the machine slow, not
//! unusable, and can still be quit by hand.

use std::time::Duration;

/// What a program that stopped itself over its limit exits with.
pub const EXIT_CODE: i32 = 86;

/// Sets the limit in megabytes, replacing the program's own default. `0` switches the watch off.
pub const LIMIT_VARIABLE: &str = "LAMPODESK_MEMORY_LIMIT_MB";

/// How often the memory in use is looked at. At the worst growth seen so far this lets a
/// program overshoot its limit by a fifth of a gigabyte.
const INTERVAL: Duration = Duration::from_secs(1);

const MB: u64 = 1024 * 1024;

/// Starts watching this process. `name` is what the program calls itself in the message it
/// leaves; `default_limit_mb` is used unless [`LIMIT_VARIABLE`] says otherwise.
///
/// Call once, early. Returns at once; the watch runs on a thread of its own, so it keeps going
/// when the program's main loop is stuck.
pub fn watch(name: &'static str, default_limit_mb: u64) {
    let limit_mb = match limit_from(std::env::var(LIMIT_VARIABLE).ok().as_deref(), default_limit_mb) {
        Ok(limit) => limit,
        Err(value) => {
            log::warn!("{LIMIT_VARIABLE}={value} is not a number of megabytes; using {default_limit_mb}");
            Some(default_limit_mb)
        }
    };
    let Some(limit_mb) = limit_mb else {
        log::warn!("{name}: the memory limit is switched off ({LIMIT_VARIABLE}=0)");
        return;
    };
    if memory_in_use().is_none() {
        log::warn!("{name}: cannot read this process's memory use here, so its memory is not limited");
        return;
    }
    let limit = limit_mb.saturating_mul(MB);
    let spawned = std::thread::Builder::new().name("memory-guard".into()).spawn(move || {
        let mut warned = false;
        loop {
            std::thread::sleep(INTERVAL);
            let Some(used) = memory_in_use() else { continue };
            match verdict(used, limit) {
                Verdict::Fine => {}
                Verdict::Worrying if warned => {}
                Verdict::Worrying => {
                    warned = true;
                    log::warn!("{name} is using {} MB of memory, more than half its limit of {limit_mb} MB", used / MB);
                }
                Verdict::Over => stop(name, used, limit_mb),
            }
        }
    });
    if let Err(e) = spawned {
        log::warn!("{name}: could not start the memory watch: {e}");
    }
}

/// Says why and ends the process, without running anything that could wait on the rest of it.
fn stop(name: &str, used: u64, limit_mb: u64) -> ! {
    let message = format!(
        "{name} was using {} MB of memory, over its limit of {limit_mb} MB, and stopped itself to protect this machine. \
         This is a fault in lampodesk; please report what it was doing. ({LIMIT_VARIABLE} changes the limit.)",
        used / MB
    );
    log::error!("{message}");
    // The log may go to a file; say it where a person or the program that started this one looks.
    eprintln!("{message}");
    std::process::exit(EXIT_CODE)
}

#[derive(Debug, PartialEq)]
enum Verdict {
    Fine,
    /// Over half the limit: worth a line in the log, once.
    Worrying,
    Over,
}

fn verdict(used: u64, limit: u64) -> Verdict {
    if used > limit {
        Verdict::Over
    } else if used > limit / 2 {
        Verdict::Worrying
    } else {
        Verdict::Fine
    }
}

/// The limit to use, in megabytes: `None` for no limit. `Err` carries a value that could not be
/// understood.
fn limit_from(variable: Option<&str>, default_mb: u64) -> Result<Option<u64>, String> {
    match variable.map(str::trim) {
        None | Some("") => Ok(Some(default_mb)),
        Some(value) => match value.parse::<u64>() {
            Ok(0) => Ok(None),
            Ok(limit) => Ok(Some(limit)),
            Err(_) => Err(value.to_string()),
        },
    }
}

/// The memory this process is charged with, in bytes: what it would give back by exiting.
/// `None` where that cannot be read.
///
/// On macOS this is the physical footprint, which counts memory shared with the graphics
/// driver and memory the system has compressed. On Windows it is the private commit charge,
/// which counts memory that has been paged out.
pub fn memory_in_use() -> Option<u64> {
    platform::memory_in_use()
}

#[cfg(target_os = "macos")]
mod platform {
    pub fn memory_in_use() -> Option<u64> {
        // SAFETY: `info` is a zeroed plain structure of the size the call writes for the
        // flavour asked for, and the call does not keep the pointer.
        unsafe {
            let mut info: libc::rusage_info_v2 = std::mem::zeroed();
            let read = libc::proc_pid_rusage(libc::getpid(), libc::RUSAGE_INFO_V2, (&mut info as *mut libc::rusage_info_v2).cast());
            (read == 0).then_some(info.ri_phys_footprint)
        }
    }
}

#[cfg(windows)]
mod platform {
    use std::ffi::c_void;

    /// `PROCESS_MEMORY_COUNTERS_EX`.
    #[repr(C)]
    struct Counters {
        cb: u32,
        page_fault_count: u32,
        peak_working_set_size: usize,
        working_set_size: usize,
        quota_peak_paged_pool_usage: usize,
        quota_paged_pool_usage: usize,
        quota_peak_non_paged_pool_usage: usize,
        quota_non_paged_pool_usage: usize,
        pagefile_usage: usize,
        peak_pagefile_usage: usize,
        private_usage: usize,
    }

    #[link(name = "kernel32")]
    extern "system" {
        fn GetCurrentProcess() -> *mut c_void;
        fn K32GetProcessMemoryInfo(process: *mut c_void, counters: *mut Counters, size: u32) -> i32;
    }

    pub fn memory_in_use() -> Option<u64> {
        // SAFETY: `counters` is a zeroed plain structure laid out as the call expects, its size
        // is passed along, and the pseudo-handle for the current process needs no closing.
        unsafe {
            let mut counters: Counters = std::mem::zeroed();
            let size = std::mem::size_of::<Counters>() as u32;
            counters.cb = size;
            (K32GetProcessMemoryInfo(GetCurrentProcess(), &mut counters, size) != 0).then_some(counters.private_usage as u64)
        }
    }
}

#[cfg(not(any(target_os = "macos", windows)))]
mod platform {
    /// Linux and its relatives: the resident set, from `/proc`.
    pub fn memory_in_use() -> Option<u64> {
        let status = std::fs::read_to_string("/proc/self/status").ok()?;
        let line = status.lines().find(|line| line.starts_with("VmRSS:"))?;
        let kilobytes: u64 = line.split_whitespace().nth(1)?.parse().ok()?;
        Some(kilobytes * 1024)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_limit_comes_from_the_variable_when_it_says_something() {
        assert_eq!(limit_from(None, 3072), Ok(Some(3072)));
        assert_eq!(limit_from(Some(""), 3072), Ok(Some(3072)));
        assert_eq!(limit_from(Some(" 512 "), 3072), Ok(Some(512)));
        assert_eq!(limit_from(Some("0"), 3072), Ok(None), "zero switches the watch off");
        assert_eq!(limit_from(Some("2GB"), 3072), Err("2GB".to_string()));
        assert_eq!(limit_from(Some("-1"), 3072), Err("-1".to_string()));
    }

    #[test]
    fn a_program_is_warned_about_at_half_and_stopped_above_its_limit() {
        let limit = 1000 * MB;
        assert_eq!(verdict(0, limit), Verdict::Fine);
        assert_eq!(verdict(500 * MB, limit), Verdict::Fine);
        assert_eq!(verdict(500 * MB + 1, limit), Verdict::Worrying);
        assert_eq!(verdict(limit, limit), Verdict::Worrying, "at the limit is not over it");
        assert_eq!(verdict(limit + 1, limit), Verdict::Over);
    }

    #[test]
    fn this_process_can_see_its_own_memory_and_it_grows_when_memory_is_used() {
        let before = memory_in_use().expect("readable on the platforms the tests run on");
        assert!(before > 0, "the test process has a nonzero memory charge");
        // Touch every page, or the system has given out nothing yet.
        let mut block = vec![0u8; 64 * MB as usize];
        for byte in block.iter_mut().step_by(1024) {
            *byte = 1;
        }
        std::hint::black_box(&block);
        let after = memory_in_use().unwrap();
        assert!(after > before + 32 * MB, "64 MB in use should show: {before} -> {after}");
        std::hint::black_box(block);
    }
}
