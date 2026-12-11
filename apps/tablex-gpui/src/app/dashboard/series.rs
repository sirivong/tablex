//! The arithmetic of the dashboard, with no window and no server: what a chart is made of ([`ChartDef`]), how a reading of the server's
//! counters becomes the value of a chart ([`eval`]: a gauge, a rate, a delta, a percentage; a counter that went backwards is a gap, not
//! a spike), and the bounded history a chart keeps ([`ChartHistory`]: the last [`WINDOW_SECS`] seconds, nothing persisted).

use std::collections::VecDeque;

/// How much time a chart keeps: 15 minutes.
pub(super) const WINDOW_SECS: f64 = 900.0;
/// The most points a series keeps whatever the interval is (a point per second over the window, and some slack).
const MAX_POINTS: usize = 1024;

/// What the numbers of a chart are, which decides how they are written.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Unit {
    Count,
    PerSec,
    Percent,
    Bytes,
    BytesPerSec,
    Seconds,
    Millis,
    /// A replication lag: milliseconds below a second, else seconds.
    Lag,
}

/// How one series of a chart is worked out from the server's counters (named by the engine's own keys).
#[derive(Debug, Clone, Copy)]
pub(super) enum Expr {
    /// The value now.
    Gauge(&'static str),
    /// The growth of a counter (the sum of the keys') per second since the last reading.
    Rate(&'static [&'static str]),
    /// The growth of a counter since the last reading.
    Delta(&'static [&'static str]),
    /// The share of `total`'s growth that is `part`'s, in percent (a cache hit ratio over the interval).
    Percent { part: &'static [&'static str], total: &'static [&'static str] },
}

pub(super) struct SeriesDef {
    /// English; `engine::series_label` turns it into the interface language.
    pub(super) label: &'static str,
    pub(super) expr: Expr,
}

pub(super) struct ChartDef {
    /// The key of the chart's title and of its tests' selectors.
    pub(super) id: &'static str,
    pub(super) unit: Unit,
    pub(super) series: &'static [SeriesDef],
}

/// One reading of a server: when (seconds on a monotonic clock) and the counters it gave, by the engine's keys.
#[derive(Debug, Clone, PartialEq, Default)]
pub(in crate::app) struct Raw {
    pub(in crate::app) at: f64,
    pub(in crate::app) values: Vec<(&'static str, f64)>,
}

impl Raw {
    pub(super) fn get(&self, key: &str) -> Option<f64> {
        self.values.iter().find(|(name, _)| *name == key).map(|(_, value)| *value)
    }
}

/// The growth of the keys' sum between `prev` and `cur`; `None` when a key is missing or went backwards (a restarted server, a reset
/// counter), so the chart shows a gap instead of a spike.
fn grown(keys: &[&str], cur: &Raw, prev: &Raw) -> Option<f64> {
    keys.iter().try_fold(0.0, |sum, key| {
        let delta = cur.get(key)? - prev.get(key)?;
        (delta >= 0.0).then_some(sum + delta)
    })
}

/// The value of `expr` at `cur`; `prev` is the reading before it (counters need one).
pub(super) fn eval(expr: &Expr, cur: &Raw, prev: Option<&Raw>) -> Option<f64> {
    match expr {
        Expr::Gauge(key) => cur.get(key),
        Expr::Rate(keys) => {
            let prev = prev?;
            let seconds = cur.at - prev.at;
            (seconds > 0.0).then(|| grown(keys, cur, prev)).flatten().map(|delta| delta / seconds)
        }
        Expr::Delta(keys) => grown(keys, cur, prev?),
        Expr::Percent { part, total } => {
            let prev = prev?;
            let (part, total) = (grown(part, cur, prev)?, grown(total, cur, prev)?);
            // No traffic in the interval: there is no ratio to show.
            (total > 0.0).then(|| (part / total * 100.0).clamp(0.0, 100.0))
        }
    }
}

/// The values of every series of `chart` at `cur`.
pub(super) fn eval_chart(chart: &ChartDef, cur: &Raw, prev: Option<&Raw>) -> Vec<Option<f64>> {
    chart.series.iter().map(|series| eval(&series.expr, cur, prev)).collect()
}

/// The last [`WINDOW_SECS`] seconds of a chart: the times of its points and, per series, a value (`None`: a gap, a failed or
/// unavailable reading). Bounded in time and in count.
#[derive(Debug, Clone, Default)]
pub(super) struct ChartHistory {
    pub(super) times: VecDeque<f64>,
    pub(super) series: Vec<VecDeque<Option<f64>>>,
    /// Per series: the lowest and highest value in the window, kept up to date by `push` (a frame reads them, it does not scan).
    pub(super) extent: Vec<Option<(f64, f64)>>,
}

impl ChartHistory {
    pub(super) fn new(series: usize) -> Self {
        Self { times: VecDeque::new(), series: vec![VecDeque::new(); series], extent: vec![None; series] }
    }

    /// Adds a point at `at` (one value per series) and forgets what fell out of the window.
    pub(super) fn push(&mut self, at: f64, values: &[Option<f64>]) {
        self.times.push_back(at);
        for (series, value) in self.series.iter_mut().zip(values.iter().copied().chain(std::iter::repeat(None))) {
            series.push_back(value);
        }
        while self.times.front().is_some_and(|first| at - *first > WINDOW_SECS) || self.times.len() > MAX_POINTS {
            self.times.pop_front();
            self.series.iter_mut().for_each(|series| {
                series.pop_front();
            });
        }
        for (extent, series) in self.extent.iter_mut().zip(&self.series) {
            *extent = series.iter().flatten().fold(None, |extent, value| match extent {
                None => Some((*value, *value)),
                Some((lo, hi)) => Some((f64::min(lo, *value), f64::max(hi, *value))),
            });
        }
    }

    #[cfg(test)]
    pub(super) fn len(&self) -> usize {
        self.times.len()
    }

    /// The latest value of series `at`, when the latest point has one (a gap is not a value).
    pub(super) fn current(&self, series: usize) -> Option<f64> {
        self.series.get(series)?.back().copied().flatten()
    }

    /// The highest value of any series (what the plot's scale is fitted to).
    pub(super) fn highest(&self) -> f64 {
        self.extent.iter().flatten().fold(0.0, |top, (_, hi)| f64::max(top, *hi))
    }

    /// Whether any series has had a value in the window.
    #[cfg(test)]
    pub(super) fn has_values(&self) -> bool {
        self.extent.iter().any(Option::is_some)
    }
}

/// `value` as the chart's unit writes it: "1.2K", "98.5%", "3.4 MB/s".
pub(super) fn format_value(unit: Unit, value: f64) -> String {
    match unit {
        Unit::Count => short(value),
        Unit::PerSec => format!("{}/s", short(value)),
        Unit::Percent => format!("{}%", trim(value, 1)),
        Unit::Bytes => bytes(value),
        Unit::BytesPerSec => format!("{}/s", bytes(value)),
        Unit::Seconds => seconds(value),
        Unit::Lag if value < 1.0 => format_value(Unit::Millis, value * 1000.0),
        Unit::Lag => seconds(value),
        Unit::Millis if value < 1000.0 => format!("{} ms", trim(value, if value < 10.0 { 2 } else { 1 })),
        Unit::Millis => seconds(value / 1000.0),
    }
}

/// `value` with at most `decimals` decimals, none when they are zeros.
fn trim(value: f64, decimals: usize) -> String {
    let text = format!("{value:.decimals$}");
    if text.contains('.') { text.trim_end_matches('0').trim_end_matches('.').to_owned() } else { text }
}

/// 12.3, 456, 12.3K, 3.4M: a count with a few significant digits.
fn short(value: f64) -> String {
    let abs = value.abs();
    if abs >= 1e9 {
        format!("{}G", trim(value / 1e9, 1))
    } else if abs >= 1e6 {
        format!("{}M", trim(value / 1e6, 1))
    } else if abs >= 1e4 {
        format!("{}K", trim(value / 1e3, 1))
    } else if abs >= 100.0 {
        trim(value, 0)
    } else {
        trim(value, if abs >= 10.0 { 1 } else { 2 })
    }
}

fn bytes(value: f64) -> String {
    const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    let (mut scaled, mut at) = (value.abs(), 0);
    while scaled >= 1024.0 && at < UNITS.len() - 1 {
        scaled /= 1024.0;
        at += 1;
    }
    let signed = if value < 0.0 { -scaled } else { scaled };
    format!("{} {}", trim(signed, if at == 0 { 0 } else { 1 }), UNITS[at])
}

fn seconds(value: f64) -> String {
    if value >= 3600.0 {
        format!("{} h", trim(value / 3600.0, 1))
    } else if value >= 120.0 {
        format!("{} min", trim(value / 60.0, 1))
    } else {
        format!("{} s", trim(value, 1))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn raw(at: f64, values: &[(&'static str, f64)]) -> Raw {
        Raw { at, values: values.to_vec() }
    }

    #[test]
    fn a_rate_is_the_growth_over_the_seconds_between_two_readings() {
        let (a, b) = (raw(10.0, &[("c", 100.0), ("d", 10.0)]), raw(12.0, &[("c", 160.0), ("d", 20.0)]));
        assert_eq!(eval(&Expr::Rate(&["c"]), &b, Some(&a)), Some(30.0));
        assert_eq!(eval(&Expr::Rate(&["c", "d"]), &b, Some(&a)), Some(35.0), "keys add up");
        assert_eq!(eval(&Expr::Delta(&["c"]), &b, Some(&a)), Some(60.0));
        assert_eq!(eval(&Expr::Gauge("d"), &b, None), Some(20.0));
        assert_eq!(eval(&Expr::Rate(&["c"]), &a, None), None, "the first reading has no rate");
    }

    #[test]
    fn a_counter_that_went_backwards_is_a_gap_not_a_spike() {
        let (a, b) = (raw(0.0, &[("c", 1_000.0), ("d", 5.0)]), raw(5.0, &[("c", 20.0), ("d", 10.0)]));
        assert_eq!(eval(&Expr::Rate(&["c"]), &b, Some(&a)), None, "a restarted server");
        assert_eq!(eval(&Expr::Delta(&["c"]), &b, Some(&a)), None);
        assert_eq!(eval(&Expr::Rate(&["c", "d"]), &b, Some(&a)), None, "one reset key spoils the sum");
        assert_eq!(eval(&Expr::Rate(&["d"]), &b, Some(&a)), Some(1.0), "another key is fine");
        // The next reading counts from the new base.
        let c = raw(10.0, &[("c", 70.0), ("d", 10.0)]);
        assert_eq!(eval(&Expr::Rate(&["c"]), &c, Some(&b)), Some(10.0));
    }

    #[test]
    fn a_rate_needs_time_to_have_passed_and_both_keys_to_exist() {
        let a = raw(5.0, &[("c", 1.0)]);
        assert_eq!(eval(&Expr::Rate(&["c"]), &a, Some(&a)), None, "no time between the readings");
        assert_eq!(eval(&Expr::Rate(&["c"]), &raw(4.0, &[("c", 2.0)]), Some(&a)), None, "a clock that went back");
        assert_eq!(eval(&Expr::Rate(&["missing"]), &raw(6.0, &[("c", 2.0)]), Some(&a)), None);
        assert_eq!(eval(&Expr::Gauge("missing"), &a, None), None);
    }

    #[test]
    fn a_percentage_is_over_the_interval_and_empty_without_traffic() {
        let (a, b) = (raw(0.0, &[("hit", 90.0), ("all", 100.0)]), raw(5.0, &[("hit", 189.0), ("all", 200.0)]));
        let ratio = Expr::Percent { part: &["hit"], total: &["all"] };
        assert_eq!(eval(&ratio, &b, Some(&a)), Some(99.0));
        assert_eq!(eval(&ratio, &b, Some(&b)), None, "no traffic, no ratio");
        assert_eq!(eval(&ratio, &a, Some(&b)), None, "backwards");
    }

    #[test]
    fn a_history_keeps_fifteen_minutes_and_its_extent() {
        let mut history = ChartHistory::new(2);
        for second in 0..=1000 {
            history.push(f64::from(second), &[Some(f64::from(second % 7)), (second % 2 == 0).then_some(1.0)]);
        }
        assert_eq!(history.times.len(), 901, "the window and its first point");
        assert_eq!(history.times.front().copied(), Some(100.0));
        assert!(history.series.iter().all(|series| series.len() == history.times.len()));
        assert_eq!(history.extent[0], Some((0.0, 6.0)));
        assert_eq!(history.current(1), Some(1.0));
        history.push(1001.0, &[None, None]);
        assert_eq!(history.current(1), None, "a gap is not a value");
        assert!(history.has_values());
    }

    #[test]
    fn a_history_is_bounded_in_count_whatever_the_interval() {
        let mut history = ChartHistory::new(1);
        for step in 0..5_000 {
            history.push(f64::from(step) * 0.1, &[Some(1.0)]);
        }
        assert!(history.len() <= MAX_POINTS && history.series[0].len() == history.len());
    }

    #[test]
    fn values_are_written_in_their_unit() {
        assert_eq!(format_value(Unit::Count, 3.0), "3");
        assert_eq!(format_value(Unit::Count, 3.456), "3.46");
        assert_eq!(format_value(Unit::PerSec, 12_345.0), "12.3K/s");
        assert_eq!(format_value(Unit::PerSec, 0.0), "0/s");
        assert_eq!(format_value(Unit::Percent, 99.04), "99%");
        assert_eq!(format_value(Unit::Percent, 98.5), "98.5%");
        assert_eq!(format_value(Unit::Bytes, 1_572_864.0), "1.5 MB");
        assert_eq!(format_value(Unit::Bytes, 512.0), "512 B");
        assert_eq!(format_value(Unit::BytesPerSec, 2048.0), "2 KB/s");
        assert_eq!(format_value(Unit::Seconds, 90.5), "90.5 s");
        assert_eq!(format_value(Unit::Seconds, 7200.0), "2 h");
        assert_eq!(format_value(Unit::Millis, 0.0285), "0.03 ms");
        assert_eq!(format_value(Unit::Millis, 25.05), "25.1 ms");
        assert_eq!(format_value(Unit::Millis, 912_340.5), "15.2 min");
    }
}
