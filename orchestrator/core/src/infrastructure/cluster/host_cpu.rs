// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! How busy the CPUs of this node's server are, for its heartbeat (ADR-059).

/// Measures from one reading to the next. The first covers the time since
/// the server started.
#[derive(Debug, Default)]
pub struct HostCpu {
    busy: u64,
    idle: u64,
    percent: Option<f64>,
}

impl HostCpu {
    /// The percentage of all CPUs in use since the last call; `None` where it
    /// cannot be read.
    pub fn used_percent(&mut self) -> Option<f64> {
        self.up_to(ticks())
    }

    /// Two readings within one clock tick measure nothing: the figure before
    /// them stands.
    fn up_to(&mut self, ticks: Option<(u64, u64)>) -> Option<f64> {
        let (busy, idle) = ticks?;
        let used = busy.saturating_sub(self.busy);
        let all = used + idle.saturating_sub(self.idle);
        (self.busy, self.idle) = (busy, idle);
        if all > 0 {
            self.percent = Some(100.0 * used as f64 / all as f64);
        }
        self.percent
    }
}

/// The busy and the idle clock ticks of all CPUs since the server's start.
#[cfg(target_os = "linux")]
fn ticks() -> Option<(u64, u64)> {
    crate::infrastructure::host_metrics::cpu_ticks()
}

#[cfg(not(target_os = "linux"))]
fn ticks() -> Option<(u64, u64)> {
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_percentage_is_of_the_time_since_the_last_reading() {
        let mut cpu = HostCpu::default();
        assert_eq!(cpu.up_to(Some((25, 75))), Some(25.0));
        assert_eq!(cpu.up_to(Some((75, 125))), Some(50.0));
        assert_eq!(cpu.up_to(Some((75, 125))), Some(50.0), "no time has passed");
        assert_eq!(cpu.up_to(Some((75, 225))), Some(0.0), "at rest");
    }

    #[test]
    fn what_cannot_be_read_is_none_and_not_0() {
        assert_eq!(HostCpu::default().up_to(None), None);
        let mut cpu = HostCpu::default();
        cpu.up_to(Some((25, 75)));
        assert_eq!(cpu.up_to(None), None, "an old figure is not today's");
    }
}
