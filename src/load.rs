//! Host-wide Linux pressure signals. All readings and limits are percentages.
use serde::Serialize;
use std::time::Duration;

pub const RETRY: Duration = Duration::from_secs(15);
const CPU_WINDOW: Duration = Duration::from_secs(1);
const LIMITS: Limits = Limits {
    cpu_busy_max: 90.,
    memory_available_min: 10.,
    io_some_avg10_max: 20.,
};

#[derive(Serialize)]
struct Limits {
    cpu_busy_max: f64,
    memory_available_min: f64,
    io_some_avg10_max: f64,
}

#[derive(Default, Serialize)]
pub struct Readings {
    pub cpu_busy: Option<f64>,
    pub memory_available: Option<f64>,
    pub io_some_avg10: Option<f64>,
}

#[derive(Serialize, PartialEq, Debug)]
#[serde(rename_all = "lowercase")]
pub enum Decision {
    Hold,
    Dispatch,
}

#[derive(Serialize)]
pub struct Report {
    readings: Readings,
    limits: Limits,
    pub decision: Decision,
    pub reasons: Vec<&'static str>,
    pub warnings: Vec<&'static str>,
    retry_seconds: u64,
}

impl Readings {
    pub fn evaluate(mut self) -> Report {
        let mut warnings = vec![];
        let mut reasons = vec![];
        let mut check = |name, value: &mut Option<f64>, overloaded: fn(f64) -> bool| {
            *value = value.filter(|v| (0.0..=100.).contains(v));
            match *value {
                Some(v) if overloaded(v) => reasons.push(name),
                None => warnings.push(name),
                _ => {}
            }
        };
        check("cpu_busy", &mut self.cpu_busy, |v| v >= LIMITS.cpu_busy_max);
        check("memory_available", &mut self.memory_available, |v| {
            v <= LIMITS.memory_available_min
        });
        check("io_some_avg10", &mut self.io_some_avg10, |v| {
            v >= LIMITS.io_some_avg10_max
        });
        if warnings.len() == 3 {
            warnings.push("No valid load signals. Using worker cap only.");
        }
        Report {
            readings: self,
            limits: LIMITS,
            decision: if reasons.is_empty() {
                Decision::Dispatch
            } else {
                Decision::Hold
            },
            reasons,
            warnings,
            retry_seconds: RETRY.as_secs(),
        }
    }
}

// Aggregate user, nice, system, idle, iowait, irq, softirq and steal.
// Guest time is already included in user/nice.
fn cpu(text: &str) -> Option<[u64; 8]> {
    let mut fields = text.lines().next()?.split_whitespace();
    if fields.next()? != "cpu" {
        return None;
    }
    let mut ticks = [0; 8];
    for field in &mut ticks {
        *field = fields.next()?.parse().ok()?;
    }
    Some(ticks)
}

fn busy(before: [u64; 8], after: [u64; 8]) -> Option<f64> {
    let mut total = 0u64;
    let mut busy = 0;
    for (index, (a, b)) in before.into_iter().zip(after).enumerate() {
        let delta = b.checked_sub(a)?;
        total = total.checked_add(delta)?;
        if index != 3 && index != 4 {
            busy += delta;
        }
    }
    (total > 0).then(|| busy as f64 * 100. / total as f64)
}

fn memory(text: &str) -> Option<f64> {
    let kb = |key| {
        let mut fields = text
            .lines()
            .find_map(|line| line.strip_prefix(key))?
            .split_whitespace();
        let n = fields.next()?.parse::<u64>().ok()?;
        (fields.next()? == "kB").then_some(n)
    };
    let total = kb("MemTotal:")?;
    let available = kb("MemAvailable:")?;
    (total > 0 && available <= total).then(|| available as f64 * 100. / total as f64)
}

fn io(text: &str) -> Option<f64> {
    text.lines()
        .find_map(|line| line.strip_prefix("some "))?
        .split_whitespace()
        .find_map(|field| field.strip_prefix("avg10="))?
        .parse()
        .ok()
}

/// Blocking sample. Take the instantaneous readings at the end of the window.
pub fn sample() -> Readings {
    sample_with(
        |path| std::fs::read_to_string(path).ok(),
        std::thread::sleep,
    )
}

fn sample_with(
    mut read: impl FnMut(&str) -> Option<String>,
    sleep: impl FnOnce(Duration),
) -> Readings {
    let cpu_busy = read("/proc/stat").and_then(|first| {
        let before = cpu(&first)?;
        sleep(CPU_WINDOW);
        busy(before, cpu(&read("/proc/stat")?)?)
    });
    Readings {
        cpu_busy,
        memory_available: read("/proc/meminfo").as_deref().and_then(memory),
        io_some_avg10: read("/proc/pressure/io").as_deref().and_then(io),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sample_linux_files() {
        let mut stats = ["cpu 1 2 3 4 5 6 7 8 9", "cpu 91 2 3 9 10 6 7 8 99"].into_iter();
        let report = sample_with(
            |path| {
                Some(
                    match path {
                        "/proc/stat" => stats.next()?,
                        "/proc/meminfo" => "MemTotal: 1000 kB\nMemAvailable: 100 kB",
                        "/proc/pressure/io" => "full avg10=0\nsome avg10=20.00 avg60=1",
                        _ => unreachable!(),
                    }
                    .into(),
                )
            },
            |d| assert_eq!(d, Duration::from_secs(1)),
        )
        .evaluate();
        assert_eq!(
            report.reasons,
            ["cpu_busy", "memory_available", "io_some_avg10"]
        );
        assert!(report.warnings.is_empty());
    }

    #[test]
    fn inclusive_independent_limits_and_recovery() {
        for (cpu, mem, io, expected) in [
            (90., 11., 19., Decision::Hold),
            (89., 10., 19., Decision::Hold),
            (89., 11., 20., Decision::Hold),
            (89., 11., 19., Decision::Dispatch),
        ] {
            assert_eq!(
                Readings {
                    cpu_busy: Some(cpu),
                    memory_available: Some(mem),
                    io_some_avg10: Some(io)
                }
                .evaluate()
                .decision,
                expected
            );
        }
    }

    #[test]
    fn missing_or_invalid_data() {
        assert!(cpu("cpu0 1").is_none());
        assert!(cpu("cpu bad").is_none());
        assert!(busy([0; 8], [0; 8]).is_none());
        assert!(busy([1; 8], [0; 8]).is_none());
        assert!(memory("MemTotal: 0 kB\nMemAvailable: 0 kB").is_none());
        assert!(memory("MemTotal: 1 MB").is_none());
        let report = sample_with(|_| None, |_| panic!()).evaluate();
        assert_eq!(report.decision, Decision::Dispatch);
        assert_eq!(report.warnings.len(), 4);
        let report = Readings {
            cpu_busy: Some(-1.),
            memory_available: Some(2.),
            io_some_avg10: io("some avg10=NaN"),
        }
        .evaluate();
        assert_eq!(report.decision, Decision::Hold);
        assert_eq!(report.warnings, ["cpu_busy", "io_some_avg10"]);
    }
}
