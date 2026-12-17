//! Resource governor and pause rules.

use std::time::Instant;

use cpu_time::ProcessTime;
use memory_stats::memory_stats;
use serde::Serialize;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum PauseReason {
    OnBattery,
    Thermal,
    MemoryPressure,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Thermal {
    #[default]
    Nominal,
    Fair,
    Serious,
    Critical,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum MemPressure {
    #[default]
    Normal,
    Warn,
    Critical,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
pub struct PowerState {
    pub on_battery: bool,
    pub thermal: Thermal,
    pub memory_pressure: MemPressure,
}

pub fn should_pause(state: &PowerState, pause_on_battery: bool) -> Option<PauseReason> {
    if state.memory_pressure >= MemPressure::Warn {
        Some(PauseReason::MemoryPressure)
    } else if state.thermal >= Thermal::Serious {
        Some(PauseReason::Thermal)
    } else if pause_on_battery && state.on_battery {
        Some(PauseReason::OnBattery)
    } else {
        None
    }
}

pub fn parse_psi_memory(s: &str) -> MemPressure {
    let mut pressure = MemPressure::Normal;
    for line in s.lines() {
        let mut fields = line.split_whitespace();
        let Some(kind) = fields.next() else {
            continue;
        };
        let avg10 = fields.find_map(|field| field.strip_prefix("avg10=")?.parse::<f64>().ok());
        match (kind, avg10) {
            ("full", Some(avg10)) if avg10 >= 5.0 => return MemPressure::Critical,
            ("some", Some(avg10)) if avg10 >= 10.0 => pressure = MemPressure::Warn,
            _ => {}
        }
    }
    pressure
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ThermalZone {
    pub temp_millic: i64,
    pub trips: Vec<(String, i64)>,
}

pub fn linux_thermal(zones: &[ThermalZone]) -> Thermal {
    let mut thermal = Thermal::Nominal;
    for zone in zones {
        for (kind, at) in &zone.trips {
            if zone.temp_millic < *at {
                continue;
            }
            match kind.as_str() {
                "critical" => return Thermal::Critical,
                "passive" | "hot" => thermal = Thermal::Serious,
                _ => {}
            }
        }
    }
    thermal
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PowerSupply {
    pub kind: String,
    pub online: Option<bool>,
    pub status: Option<String>,
}

pub fn linux_on_battery(supplies: &[PowerSupply]) -> bool {
    let mains: Vec<&PowerSupply> = supplies
        .iter()
        .filter(|supply| supply.kind == "Mains" || supply.kind.starts_with("USB"))
        .collect();
    if !mains.is_empty() {
        return mains.iter().all(|supply| supply.online != Some(true));
    }
    supplies
        .iter()
        .any(|supply| supply.kind == "Battery" && supply.status.as_deref() == Some("Discharging"))
}

pub trait PowerProbe: Send + Sync {
    fn sample(&self) -> PowerState;
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct FixedPower(pub PowerState);

impl PowerProbe for FixedPower {
    fn sample(&self) -> PowerState {
        self.0
    }
}

pub struct Governor {
    max_concurrency: usize,
    cpu_target_percent: u8,
    memory_target_mb: u32,
    current: usize,
}

impl Governor {
    /// Starts at `max_concurrency`; a concurrency of zero is treated as one.
    pub fn new(max_concurrency: usize, cpu_target_percent: u8, memory_target_mb: u32) -> Self {
        let max_concurrency = max_concurrency.max(1);
        Self {
            max_concurrency,
            cpu_target_percent,
            memory_target_mb,
            current: max_concurrency,
        }
    }

    /// Returns the concurrency to use now: memory over target drops to 1, sustained
    /// CPU over target steps down one, idle CPU and memory step back up to max.
    pub fn update(&mut self, cpu_percent: f64, rss_mb: u64) -> usize {
        let memory_target = u64::from(self.memory_target_mb);
        self.current = if rss_mb > memory_target {
            1
        } else if cpu_percent > f64::from(self.cpu_target_percent) {
            self.current.saturating_sub(1).max(1)
        } else if cpu_percent < f64::from(self.cpu_target_percent) / 2.0
            && rss_mb.saturating_mul(5) < memory_target.saturating_mul(4)
        {
            self.current.saturating_add(1).min(self.max_concurrency)
        } else {
            self.current
        };
        self.current
    }
}

pub struct ProcessSampler {
    last: Option<(Instant, ProcessTime)>,
}

impl ProcessSampler {
    pub fn new() -> Self {
        Self { last: None }
    }

    /// CPU as a percent of one core and RSS in MB since the previous call.
    /// The first call reports 0 %; a failed OS read reports 0 and restarts the window.
    pub fn sample(&mut self) -> (f64, u64) {
        let now = Instant::now();
        let Ok(cpu) = ProcessTime::try_now() else {
            self.last = None;
            return (0.0, rss_mb());
        };
        let percent = self.last.map_or(0.0, |(last_now, last_cpu)| {
            let wall = now.saturating_duration_since(last_now).as_secs_f64();
            let used = cpu
                .as_duration()
                .saturating_sub(last_cpu.as_duration())
                .as_secs_f64();
            if wall > 0.0 { used / wall * 100.0 } else { 0.0 }
        });
        self.last = Some((now, cpu));
        (percent, rss_mb())
    }
}

fn rss_mb() -> u64 {
    memory_stats().map_or(0, |stats| stats.physical_mem as u64 / (1024 * 1024))
}

impl Default for ProcessSampler {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn state(on_battery: bool, thermal: Thermal, memory_pressure: MemPressure) -> PowerState {
        PowerState {
            on_battery,
            thermal,
            memory_pressure,
        }
    }

    #[test]
    fn defaults_are_normal() {
        let state = PowerState::default();
        assert!(!state.on_battery);
        assert_eq!(state.thermal, Thermal::Nominal);
        assert_eq!(state.memory_pressure, MemPressure::Normal);
        assert_eq!(FixedPower(state).sample(), state);
    }

    #[test]
    fn pause_rules() {
        assert_eq!(
            should_pause(&state(true, Thermal::Nominal, MemPressure::Normal), true),
            Some(PauseReason::OnBattery)
        );
        assert_eq!(
            should_pause(&state(true, Thermal::Nominal, MemPressure::Normal), false),
            None
        );
        assert_eq!(
            should_pause(&state(false, Thermal::Serious, MemPressure::Normal), false),
            Some(PauseReason::Thermal)
        );
        assert_eq!(
            should_pause(&state(false, Thermal::Nominal, MemPressure::Warn), false),
            Some(PauseReason::MemoryPressure)
        );
        assert_eq!(
            should_pause(&state(false, Thermal::Fair, MemPressure::Normal), false),
            None
        );
        // Memory pressure outranks thermal and battery.
        assert_eq!(
            should_pause(&state(true, Thermal::Critical, MemPressure::Critical), true),
            Some(PauseReason::MemoryPressure)
        );
    }

    #[test]
    fn psi_parsing() {
        assert_eq!(
            parse_psi_memory(
                "some avg10=12.00 avg60=1.0 avg300=0.5 total=1\nfull avg10=0.00 avg60=0 avg300=0 total=0"
            ),
            MemPressure::Warn
        );
        assert_eq!(
            parse_psi_memory(
                "some avg10=1.00 avg60=0 avg300=0 total=1\nfull avg10=0.00 avg60=0 avg300=0 total=0"
            ),
            MemPressure::Normal
        );
        assert_eq!(
            parse_psi_memory(
                "some avg10=9.99 avg60=0 avg300=0 total=1\nfull avg10=4.99 avg60=0 avg300=0 total=0"
            ),
            MemPressure::Normal
        );
        assert_eq!(
            parse_psi_memory(
                "some avg10=2.00 avg60=0 avg300=0 total=1\nfull avg10=5.00 avg60=0 avg300=0 total=0"
            ),
            MemPressure::Critical
        );
        assert_eq!(parse_psi_memory(""), MemPressure::Normal);
    }

    #[test]
    fn thermal_trips() {
        fn zone(temp_millic: i64, trips: &[(&str, i64)]) -> ThermalZone {
            ThermalZone {
                temp_millic,
                trips: trips
                    .iter()
                    .map(|(kind, at)| ((*kind).to_owned(), *at))
                    .collect(),
            }
        }

        assert_eq!(
            linux_thermal(&[zone(94_000, &[("passive", 90_000)])]),
            Thermal::Serious
        );
        assert_eq!(
            linux_thermal(&[zone(100_000, &[("critical", 100_000)])]),
            Thermal::Critical
        );
        assert_eq!(
            linux_thermal(&[zone(85_000, &[("hot", 90_000)])]),
            Thermal::Nominal
        );
        assert_eq!(
            linux_thermal(&[zone(90_000, &[("hot", 90_000)])]),
            Thermal::Serious
        );
        // A critical trip anywhere wins over a serious zone.
        assert_eq!(
            linux_thermal(&[
                zone(95_000, &[("passive", 90_000)]),
                zone(101_000, &[("critical", 100_000)]),
            ]),
            Thermal::Critical
        );
        // Unknown trip types do not raise the level.
        assert_eq!(
            linux_thermal(&[zone(120_000, &[("active", 50_000)])]),
            Thermal::Nominal
        );
        assert_eq!(linux_thermal(&[]), Thermal::Nominal);
    }

    #[test]
    fn battery_detection() {
        fn supply(kind: &str, online: Option<bool>, status: Option<&str>) -> PowerSupply {
            PowerSupply {
                kind: kind.to_owned(),
                online,
                status: status.map(str::to_owned),
            }
        }

        assert!(linux_on_battery(&[
            supply("Mains", Some(false), None),
            supply("Battery", None, Some("Discharging")),
        ]));
        assert!(!linux_on_battery(&[
            supply("Mains", Some(true), None),
            supply("Battery", None, Some("Charging")),
        ]));
        assert!(!linux_on_battery(&[]));
        assert!(linux_on_battery(&[
            supply("USB", Some(false), None),
            supply("Battery", None, Some("Discharging")),
        ]));
        assert!(!linux_on_battery(&[supply("USB", Some(true), None)]));
        // Without mains info, a discharging battery is the signal.
        assert!(linux_on_battery(&[supply(
            "Battery",
            None,
            Some("Discharging")
        )]));
        assert!(!linux_on_battery(&[supply(
            "Battery",
            None,
            Some("Charging")
        )]));
    }

    #[test]
    fn governor_steps() {
        let mut g = Governor::new(4, 25, 150);
        assert_eq!(g.update(10.0, 80), 4);
        assert_eq!(g.update(40.0, 80), 3);
        assert_eq!(g.update(40.0, 80), 2);
        assert_eq!(g.update(5.0, 80), 3);
        assert_eq!(g.update(5.0, 200), 1);
        // Floor is 1 and memory pressure overrides a low CPU reading.
        assert_eq!(g.update(90.0, 10), 1);
        assert_eq!(g.update(0.0, 10_000), 1);
    }

    #[test]
    fn sampler_never_panics() {
        let mut sampler = ProcessSampler::new();
        let (first, _) = sampler.sample();
        let (second, _) = sampler.sample();
        assert!(first.is_finite() && first >= 0.0);
        assert!(second.is_finite() && second >= 0.0);
    }
}
