//! Per-dictation stage latency, so every perf claim in docs/ROADMAP.md is measured.

/// Wall-clock milliseconds spent in each dictation stage. `None` = stage
/// skipped or not measured (e.g. polish disabled, no overlay, bench run).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct StageTimings {
    /// Hotkey press -> overlay's first rendered frame (`None` with the
    /// software renderer, which has no frame hook).
    pub overlay_ms: Option<f64>,
    /// Recording stop -> ASR done.
    pub asr_ms: f64,
    /// LLM polish.
    pub polish_ms: Option<f64>,
    /// Injector call, including its configured clipboard/paste sleeps.
    pub inject_ms: Option<f64>,
    /// Hotkey release -> text injected (includes the focus-restore delay).
    pub total_ms: Option<f64>,
}

impl StageTimings {
    /// Log the one-line per-dictation summary at info level.
    pub fn log_summary(&self) {
        let f = |v: Option<f64>| v.map_or_else(|| "-".to_string(), |v| format!("{v:.1}"));
        tracing::info!(
            target: "miril::timing",
            "timings ms: overlay={} asr={:.1} polish={} inject={} total={}",
            f(self.overlay_ms),
            self.asr_ms,
            f(self.polish_ms),
            f(self.inject_ms),
            f(self.total_ms),
        );
    }
}

/// Milliseconds elapsed since `start`, as f64.
pub fn ms_since(start: std::time::Instant) -> f64 {
    start.elapsed().as_secs_f64() * 1000.0
}

/// Nearest-rank percentile (`p` in 0..=100) of an ascending-sorted slice.
/// Returns NaN for an empty slice.
pub fn percentile(sorted: &[f64], p: f64) -> f64 {
    if sorted.is_empty() {
        return f64::NAN;
    }
    let rank = (p / 100.0 * sorted.len() as f64).ceil() as usize;
    sorted[rank.clamp(1, sorted.len()) - 1]
}

/// Print one `stage  p50  p95  budget` row (sorts `samples` in place);
/// shared by `miril bench` and `mirild bench`.
pub fn print_row(name: &str, samples: &mut [f64], budget: Option<f64>) {
    if samples.is_empty() {
        println!("{name:<24} {:>9} {:>9}", "skipped", "skipped");
        return;
    }
    samples.sort_by(f64::total_cmp);
    let (p50, p95) = (percentile(samples, 50.0), percentile(samples, 95.0));
    let budget = budget.map_or("-".into(), |b| {
        format!("{b:.0}{}", if p95 > b { " OVER" } else { "" })
    });
    println!("{name:<24} {p50:>9.1} {p95:>9.1} {budget:>10}");
}

#[cfg(test)]
mod tests {
    use super::percentile;

    #[test]
    fn nearest_rank_percentiles() {
        let v: Vec<f64> = (1..=10).map(f64::from).collect();
        assert_eq!(percentile(&v, 50.0), 5.0);
        assert_eq!(percentile(&v, 95.0), 10.0);
        assert_eq!(percentile(&v, 0.0), 1.0);
        assert_eq!(percentile(&v, 100.0), 10.0);
        assert_eq!(percentile(&[7.0], 95.0), 7.0);
        assert!(percentile(&[], 50.0).is_nan());
    }
}
