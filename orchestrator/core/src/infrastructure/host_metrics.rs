// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! What the server this node runs on has and uses: memory, CPU and disk
//! (zaru ITEM-2028).
//!
//! Core runs on every server, and its metrics are read there already, so the
//! server needs no exporter and no open port of its own. Linux gives a
//! container the whole server's `/proc/meminfo` and `/proc/stat`, whatever the
//! container's own limits; `/` lies on the disk that holds the container
//! engine's store.

use std::time::Duration;

/// How often the figures are taken: as often as Prometheus reads them.
const EVERY: Duration = Duration::from_secs(15);

#[derive(Debug, PartialEq)]
struct Memory {
    total: u64,
    available: u64,
}

/// `busy` and `idle` are clock ticks of all CPUs together since the server's
/// start.
#[derive(Debug, PartialEq)]
struct Cpu {
    count: u32,
    busy: u64,
    idle: u64,
}

#[derive(Debug, PartialEq)]
struct Disk {
    total: u64,
    available: u64,
}

/// Take the server's figures now and every 15 s for as long as this process
/// runs.
pub(crate) fn spawn_host_metrics() {
    tokio::spawn(async {
        let mut every = tokio::time::interval(EVERY);
        loop {
            every.tick().await;
            take();
        }
    });
}

/// Report each figure that can be read; one that cannot keeps its last value.
fn take() {
    let read = |path| std::fs::read_to_string(path).unwrap_or_default();
    report(
        memory_of(&read("/proc/meminfo")),
        cpu_of(&read("/proc/stat")),
        disk_of(c"/"),
    );
}

fn report(memory: Option<Memory>, cpu: Option<Cpu>, disk: Option<Disk>) {
    if let Some(memory) = memory {
        metrics::gauge!("aegis_host_memory_total_bytes").set(memory.total as f64);
        metrics::gauge!("aegis_host_memory_available_bytes").set(memory.available as f64);
    }
    if let Some(cpu) = cpu {
        let ticks = ticks_per_second();
        metrics::gauge!("aegis_host_cpus").set(cpu.count);
        metrics::counter!("aegis_host_cpu_seconds_total", "mode" => "busy")
            .absolute(cpu.busy / ticks);
        metrics::counter!("aegis_host_cpu_seconds_total", "mode" => "idle")
            .absolute(cpu.idle / ticks);
    }
    if let Some(disk) = disk {
        metrics::gauge!("aegis_host_disk_total_bytes").set(disk.total as f64);
        metrics::gauge!("aegis_host_disk_available_bytes").set(disk.available as f64);
    }
}

fn ticks_per_second() -> u64 {
    // SAFETY: sysconf reads a constant of the system and touches no memory.
    let ticks = unsafe { libc::sysconf(libc::_SC_CLK_TCK) };
    u64::try_from(ticks)
        .ok()
        .filter(|ticks| *ticks > 0)
        .unwrap_or(100)
}

/// The busy and the idle clock ticks of all CPUs since the server's start.
pub(crate) fn cpu_ticks() -> Option<(u64, u64)> {
    let Cpu { busy, idle, .. } = cpu_of(&std::fs::read_to_string("/proc/stat").ok()?)?;
    Some((busy, idle))
}

/// `/proc/meminfo`'s total and available memory; its figures are in KiB.
fn memory_of(meminfo: &str) -> Option<Memory> {
    let bytes = |name: &str| -> Option<u64> {
        let line = meminfo
            .lines()
            .find_map(|line| line.strip_prefix(name)?.strip_prefix(':'))?;
        let kib: u64 = line.split_whitespace().next()?.parse().ok()?;
        kib.checked_mul(1024)
    };
    Some(Memory {
        total: bytes("MemTotal")?,
        available: bytes("MemAvailable")?,
    })
}

/// `/proc/stat`'s first line, `cpu user nice system idle iowait irq softirq
/// steal ...`, and how many `cpuN` lines follow. A guest's time, further on,
/// is counted in `user` already.
fn cpu_of(stat: &str) -> Option<Cpu> {
    let all = stat.lines().find_map(|line| line.strip_prefix("cpu "))?;
    let ticks: Vec<u64> = all
        .split_whitespace()
        .take(8)
        .map(|ticks| ticks.parse().ok())
        .collect::<Option<_>>()?;
    let [user, nice, system, idle, iowait, irq, softirq, steal] = ticks[..] else {
        return None;
    };
    let count = stat
        .lines()
        .filter_map(|line| line.strip_prefix("cpu"))
        .filter(|rest| rest.starts_with(|first: char| first.is_ascii_digit()))
        .count();
    Some(Cpu {
        count: u32::try_from(count).ok()?,
        busy: user + nice + system + irq + softirq + steal,
        idle: idle + iowait,
    })
}

/// The disk that `/` lies on, which holds the container engine's store.
pub(crate) fn root_space() -> Option<crate::domain::disk_reserve::Space> {
    let Disk { total, available } = disk_of(c"/")?;
    Some(crate::domain::disk_reserve::Space { total, available })
}

/// The size of the disk that holds `path`, and what a program that is not
/// root may still write to it.
fn disk_of(path: &std::ffi::CStr) -> Option<Disk> {
    let mut stat = std::mem::MaybeUninit::<libc::statvfs>::uninit();
    // SAFETY: `path` ends in a nul byte, and statvfs writes `stat` whole when
    // it answers 0, which is checked before `stat` is read.
    let stat = unsafe {
        if libc::statvfs(path.as_ptr(), stat.as_mut_ptr()) != 0 {
            return None;
        }
        stat.assume_init()
    };
    Some(Disk {
        total: stat.f_blocks.checked_mul(stat.f_frsize)?,
        available: stat.f_bavail.checked_mul(stat.f_frsize)?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const MEMINFO: &str = "MemTotal:       32811356 kB\nMemFree:         1024000 kB\n\
                           MemAvailable:   20480000 kB\nSwapTotal:       8388608 kB\n";
    const STAT: &str = "cpu  1000 20 300 50000 600 7 80 9 5 0\n\
                        cpu0 500 10 150 25000 300 3 40 4 2 0\n\
                        cpu1 500 10 150 25000 300 4 40 5 3 0\n\
                        intr 1234 0 0\nctxt 99\n";

    #[test]
    fn the_servers_memory_and_cpu_are_read_from_proc() {
        assert_eq!(
            memory_of(MEMINFO),
            Some(Memory {
                total: 32_811_356 * 1024,
                available: 20_480_000 * 1024,
            })
        );
        assert_eq!(
            cpu_of(STAT),
            Some(Cpu {
                count: 2,
                busy: 1000 + 20 + 300 + 7 + 80 + 9,
                idle: 50_000 + 600,
            })
        );
    }

    #[test]
    fn a_text_without_the_figures_gives_none_and_not_0() {
        for text in ["", "MemTotal:\n", "cpu  1 2 x\n"] {
            assert_eq!(memory_of(text), None, "{text:?}");
            assert_eq!(cpu_of(text), None, "{text:?}");
        }
    }

    #[test]
    fn every_figure_of_this_machine_is_reported() {
        let recorder = metrics_exporter_prometheus::PrometheusBuilder::new().build_recorder();
        let scrape = recorder.handle();
        metrics::with_local_recorder(&recorder, take);
        let scrape = scrape.render();
        let value = |name: &str| -> f64 {
            scrape
                .lines()
                .find_map(|line| line.strip_prefix(name)?.strip_prefix(' '))
                .unwrap_or_else(|| panic!("{name} is not in {scrape}"))
                .parse()
                .unwrap()
        };
        for name in ["memory", "disk"] {
            let total = value(&format!("aegis_host_{name}_total_bytes"));
            let available = value(&format!("aegis_host_{name}_available_bytes"));
            assert!(available > 0.0 && available <= total, "{name}: {scrape}");
        }
        assert!(value("aegis_host_cpus") >= 1.0);
        for mode in ["busy", "idle"] {
            value(&format!("aegis_host_cpu_seconds_total{{mode=\"{mode}\"}}"));
        }
    }
}
