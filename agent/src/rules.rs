//! Alert evaluation, on the Pi (planning/05-AGENT.md §6).
//!
//! This is a deliberate port of `client/src/sim/rules.ts` and
//! `client/src/sim/backtest.ts` — same dwell/fire/peak/resolve machine, same
//! backtest semantics — so a rule the user previews in the editor behaves
//! identically once the Agent owns it. The test cases mirror the client's Jest
//! cases one-for-one; if the two ever disagree, one of them is wrong.
//!
//! Titles are formatted the same way too (`client/src/lib/format.ts`), because
//! the notification text and the alert row must read the same.

use std::collections::HashMap;

use crate::store::{now_ms, Alert, Peak, Rule, Sample, Store};

// ------------------------------------------------------------ series metadata

/// Human title + unit per series key, mirroring the client's `SERIES` map.
fn series_title(key: &str) -> &str {
    match key {
        "cpu.temp_c" => "SoC temperature",
        "cpu.util_pct" => "CPU utilisation",
        "cpu.freq_mhz" => "ARM clock",
        "mem.used_pct" => "Memory used",
        "mem.available_bytes" => "Memory available",
        "disk.used_pct" => "Disk / used",
        "disk.free_bytes" => "Disk / free",
        "net.rx_bps" => "Network receive",
        "net.tx_bps" => "Network transmit",
        "load.1m" => "Load average (1 min)",
        "sys.uptime_s" => "Uptime",
        other => other,
    }
}

fn fmt_bytes(v: f64) -> (String, String) {
    const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    let mut x = v;
    let mut i = 0;
    while x >= 1000.0 && i < UNITS.len() - 1 {
        x /= 1000.0;
        i += 1;
    }
    let value = if x >= 100.0 {
        format!("{x:.0}")
    } else if x >= 10.0 {
        format!("{x:.1}")
    } else {
        format!("{x:.2}")
    };
    (value, UNITS[i].to_string())
}

fn fmt_duration(s: f64) -> String {
    if s < 90.0 {
        format!("{} s", s.round())
    } else if s < 90.0 * 60.0 {
        format!("{} min", (s / 60.0).round())
    } else if s < 48.0 * 3600.0 {
        format!("{} h", (s / 3600.0).round())
    } else {
        format!("{} d", (s / 86400.0).round())
    }
}

/// Mirror of the client's `fmtValue`: (value, unit).
fn fmt_value(key: &str, v: f64) -> (String, String) {
    match key {
        "cpu.temp_c" => (format!("{v:.1}"), "°C".into()),
        "cpu.util_pct" | "mem.used_pct" | "disk.used_pct" => {
            let s = if v < 10.0 {
                format!("{v:.1}")
            } else {
                format!("{}", v.round())
            };
            (s, "%".into())
        }
        "cpu.freq_mhz" => (format!("{}", v.round()), "MHz".into()),
        "mem.available_bytes" | "disk.free_bytes" => fmt_bytes(v),
        "net.rx_bps" | "net.tx_bps" => {
            let (val, unit) = fmt_bytes(v);
            (val, format!("{unit}/s"))
        }
        "load.1m" => (format!("{v:.2}"), String::new()),
        "sys.uptime_s" => (fmt_duration(v), String::new()),
        _ => (format!("{v:.1}"), String::new()),
    }
}

/// "SoC temperature above 75.0 °C" — identical to the client's `alertTitle`.
pub fn alert_title(rule: &Rule) -> String {
    let (value, unit) = fmt_value(&rule.series_key, rule.threshold);
    let tail = if unit.is_empty() {
        value
    } else {
        format!("{value} {unit}")
    };
    format!("{} {} {}", series_title(&rule.series_key), rule.op, tail)
}

// ------------------------------------------------------------ state machine

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Decision {
    /// Nothing to do. Carries the (possibly updated) dwell clock.
    None {
        over_since: Option<i64>,
    },
    Fire {
        over_since: i64,
    },
    UpdatePeak {
        over_since: i64,
    },
    Resolve,
}

/// Does the predicate hold right now, dwell aside?
pub fn is_firing(op: &str, threshold: f64, value: f64) -> bool {
    if op == "above" {
        value > threshold
    } else {
        value < threshold
    }
}

/// One evaluation step for one rule. Pure: no clock, no store — same shape as
/// the client's `ruleTransition`.
pub fn rule_transition(
    rule: &Rule,
    value: f64,
    now: i64,
    over_since: Option<i64>,
    open_peak: Option<f64>,
) -> Decision {
    if is_firing(&rule.op, rule.threshold, value) {
        let since = over_since.unwrap_or(now);
        let held_s = (now - since) as f64 / 1000.0;
        if open_peak.is_none() && held_s >= rule.dwell_s {
            return Decision::Fire { over_since: since };
        }
        if let Some(peak) = open_peak {
            // A new extreme in the firing direction refreshes the alert's peak.
            let is_new_extreme = (value > peak) == (rule.op == "above");
            if is_new_extreme {
                return Decision::UpdatePeak { over_since: since };
            }
        }
        return Decision::None {
            over_since: Some(since),
        };
    }

    // Not firing: clear the dwell clock; resolve an open alert.
    if open_peak.is_some() {
        return Decision::Resolve;
    }
    Decision::None { over_since: None }
}

/// A span the rule *would* have fired over, for the editor's preview.
#[derive(Clone, Copy, Debug, PartialEq, serde::Serialize)]
pub struct FiredSpan {
    pub from: i64,
    pub to: i64,
}

/// Port of `backtestSpans`: runs where the predicate held continuously for at
/// least the dwell. Operates on stored samples only — never on interpolation.
pub fn backtest_spans(
    samples: &[Sample],
    op: &str,
    threshold: f64,
    dwell_s: f64,
    end_now: i64,
) -> Vec<FiredSpan> {
    let mut spans = Vec::new();
    let mut start: Option<i64> = None;
    for s in samples {
        if is_firing(op, threshold, s.v) {
            if start.is_none() {
                start = Some(s.t);
            }
        } else if let Some(from) = start.take() {
            if (s.t - from) as f64 / 1000.0 >= dwell_s {
                spans.push(FiredSpan { from, to: s.t });
            }
        }
    }
    // A run still open at the end of the window counts if it held long enough.
    if let Some(from) = start {
        if (end_now - from) as f64 / 1000.0 >= dwell_s {
            spans.push(FiredSpan { from, to: end_now });
        }
    }
    spans
}

// ------------------------------------------------------------------- engine

/// Holds the dwell clocks between ticks. One per Agent.
#[derive(Default)]
pub struct Engine {
    over_since: HashMap<String, i64>,
}

/// What one tick changed — the caller logs it and pushes notifications.
#[derive(Debug, Default)]
pub struct TickOutcome {
    pub fired: Vec<Alert>,
    pub resolved: Vec<String>,
}

impl Engine {
    pub fn new() -> Self {
        Self::default()
    }

    /// Evaluate every enabled rule against one snapshot's values.
    ///
    /// Errors from the store are returned rather than swallowed: a rule that
    /// silently stops evaluating would be worse than a visible failure.
    pub fn evaluate(
        &mut self,
        store: &Store,
        agent_id: &str,
        values: &crate::metrics::Values,
        now: i64,
    ) -> anyhow::Result<TickOutcome> {
        let mut out = TickOutcome::default();
        for rule in store.rules()? {
            if !rule.enabled {
                // Disabling a rule must not leave a stale dwell clock behind.
                self.over_since.remove(&rule.id);
                continue;
            }
            let Some(&value) = values.get(&rule.series_key) else {
                continue;
            };
            let open = store.open_alert_for_rule(&rule.id)?;
            let decision = rule_transition(
                &rule,
                value,
                now,
                self.over_since.get(&rule.id).copied(),
                open.as_ref().map(|a| a.peak.v),
            );

            match decision {
                Decision::None { over_since } => match over_since {
                    Some(t) => {
                        self.over_since.insert(rule.id.clone(), t);
                    }
                    None => {
                        self.over_since.remove(&rule.id);
                    }
                },
                Decision::Fire { over_since } => {
                    self.over_since.insert(rule.id.clone(), over_since);
                    let alert = Alert {
                        id: format!("al-{now}-{}", rule.id),
                        rule_id: rule.id.clone(),
                        agent_id: agent_id.to_string(),
                        series_key: rule.series_key.clone(),
                        severity: rule.severity.clone(),
                        title: alert_title(&rule),
                        fired_at: now,
                        resolved_at: None,
                        acknowledged_at: None,
                        snoozed_until: None,
                        peak: Peak { v: value, t: now },
                    };
                    store.insert_alert(&alert)?;
                    out.fired.push(alert);
                }
                Decision::UpdatePeak { over_since } => {
                    self.over_since.insert(rule.id.clone(), over_since);
                    if let Some(a) = &open {
                        store.update_peak(&a.id, Peak { v: value, t: now })?;
                    }
                }
                Decision::Resolve => {
                    self.over_since.remove(&rule.id);
                    if let Some(a) = &open {
                        store.resolve_alert(&a.id, now)?;
                        out.resolved.push(a.id.clone());
                    }
                }
            }
        }
        Ok(out)
    }
}

/// Backtest a candidate rule against stored history.
pub fn backtest(
    store: &Store,
    series_key: &str,
    op: &str,
    threshold: f64,
    dwell_s: f64,
    from: i64,
    to: i64,
) -> anyhow::Result<Vec<FiredSpan>> {
    let samples = store.raw_samples(series_key, from, to)?;
    let end = to.min(now_ms());
    Ok(backtest_spans(&samples, op, threshold, dwell_s, end))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::metrics::Values;

    fn rule(op: &str, threshold: f64, dwell_s: f64) -> Rule {
        Rule {
            id: "r1".into(),
            series_key: "cpu.temp_c".into(),
            op: op.into(),
            threshold,
            dwell_s,
            severity: "warning".into(),
            enabled: true,
            notify: true,
        }
    }

    fn sample(t: i64, v: f64) -> Sample {
        // Sample's rollup fields are private-by-construction elsewhere; tests
        // build them through the public struct.
        Sample {
            t,
            v,
            v_min: None,
            v_max: None,
        }
    }

    // --- pure state machine (mirrors client/src/__tests__/rules.test.ts) ---

    #[test]
    fn under_the_threshold_nothing_happens() {
        let r = rule("above", 80.0, 60.0);
        assert_eq!(
            rule_transition(&r, 70.0, 1_000, None, None),
            Decision::None { over_since: None }
        );
    }

    #[test]
    fn over_the_threshold_starts_the_dwell_clock_but_does_not_fire() {
        let r = rule("above", 80.0, 60.0);
        assert_eq!(
            rule_transition(&r, 85.0, 1_000, None, None),
            Decision::None {
                over_since: Some(1_000)
            }
        );
    }

    #[test]
    fn it_fires_only_after_the_dwell_has_elapsed() {
        let r = rule("above", 80.0, 60.0);
        // 59 s in: not yet.
        assert_eq!(
            rule_transition(&r, 85.0, 60_000, Some(1_000), None),
            Decision::None {
                over_since: Some(1_000)
            }
        );
        // 60 s in: fire.
        assert_eq!(
            rule_transition(&r, 85.0, 61_000, Some(1_000), None),
            Decision::Fire { over_since: 1_000 }
        );
    }

    #[test]
    fn a_new_extreme_updates_the_peak_of_an_open_alert() {
        let r = rule("above", 80.0, 60.0);
        assert_eq!(
            rule_transition(&r, 90.0, 70_000, Some(1_000), Some(85.0)),
            Decision::UpdatePeak { over_since: 1_000 }
        );
        // Still firing but below the recorded peak: no change.
        assert_eq!(
            rule_transition(&r, 82.0, 70_000, Some(1_000), Some(85.0)),
            Decision::None {
                over_since: Some(1_000)
            }
        );
    }

    #[test]
    fn a_below_rule_treats_a_lower_value_as_the_new_extreme() {
        let r = rule("below", 20.0, 30.0);
        assert_eq!(
            rule_transition(&r, 10.0, 70_000, Some(1_000), Some(15.0)),
            Decision::UpdatePeak { over_since: 1_000 }
        );
        assert_eq!(
            rule_transition(&r, 18.0, 70_000, Some(1_000), Some(15.0)),
            Decision::None {
                over_since: Some(1_000)
            }
        );
    }

    #[test]
    fn clearing_the_predicate_resolves_the_open_alert() {
        let r = rule("above", 80.0, 60.0);
        assert_eq!(
            rule_transition(&r, 70.0, 90_000, Some(1_000), Some(90.0)),
            Decision::Resolve
        );
    }

    #[test]
    fn a_dip_below_the_threshold_restarts_the_dwell() {
        let r = rule("above", 80.0, 60.0);
        let d = rule_transition(&r, 70.0, 30_000, Some(1_000), None);
        assert_eq!(
            d,
            Decision::None { over_since: None },
            "the clock is cleared, not carried"
        );
    }

    // --- backtest (mirrors client/src/__tests__/backtest.test.ts) ---

    #[test]
    fn backtest_finds_a_span_that_held_long_enough() {
        let samples: Vec<Sample> = vec![
            sample(0, 70.0),
            sample(10_000, 85.0),
            sample(20_000, 86.0),
            sample(80_000, 87.0),
            sample(90_000, 70.0),
        ];
        let spans = backtest_spans(&samples, "above", 80.0, 60.0, 100_000);
        assert_eq!(
            spans,
            vec![FiredSpan {
                from: 10_000,
                to: 90_000
            }]
        );
    }

    #[test]
    fn backtest_ignores_a_spike_shorter_than_the_dwell() {
        let samples = vec![sample(0, 70.0), sample(10_000, 85.0), sample(20_000, 70.0)];
        assert!(backtest_spans(&samples, "above", 80.0, 60.0, 100_000).is_empty());
    }

    #[test]
    fn backtest_counts_a_run_still_open_at_the_end_of_the_window() {
        let samples = vec![sample(0, 85.0), sample(10_000, 86.0)];
        let spans = backtest_spans(&samples, "above", 80.0, 60.0, 100_000);
        assert_eq!(
            spans,
            vec![FiredSpan {
                from: 0,
                to: 100_000
            }]
        );
    }

    #[test]
    fn backtest_does_not_count_an_open_run_that_is_still_too_short() {
        let samples = vec![sample(0, 85.0)];
        assert!(backtest_spans(&samples, "above", 80.0, 60.0, 30_000).is_empty());
    }

    // --- titles ---

    #[test]
    fn titles_match_the_clients_wording() {
        assert_eq!(
            alert_title(&rule("above", 80.0, 60.0)),
            "SoC temperature above 80.0 °C"
        );
        let mut r = rule("above", 90.0, 60.0);
        r.series_key = "disk.used_pct".into();
        assert_eq!(alert_title(&r), "Disk / used above 90 %");
        r.series_key = "load.1m".into();
        r.threshold = 4.0;
        assert_eq!(alert_title(&r), "Load average (1 min) above 4.00");
        r.series_key = "mem.available_bytes".into();
        r.op = "below".into();
        r.threshold = 500_000_000.0;
        assert_eq!(alert_title(&r), "Memory available below 500 MB");
    }

    // --- engine against a real store ---

    fn values(temp: f64) -> Values {
        let mut v = Values::new();
        v.insert("cpu.temp_c".into(), temp);
        v
    }

    #[test]
    fn the_engine_fires_then_resolves_and_persists_both() {
        let store = Store::in_memory(15_000).unwrap();
        store.upsert_rule(&rule("above", 80.0, 60.0)).unwrap();
        let mut engine = Engine::new();

        // t=0: over the threshold, dwell starts.
        let out = engine.evaluate(&store, "pi", &values(85.0), 0).unwrap();
        assert!(out.fired.is_empty());
        // t=61s: dwell satisfied → fire.
        let out = engine
            .evaluate(&store, "pi", &values(86.0), 61_000)
            .unwrap();
        assert_eq!(out.fired.len(), 1);
        assert_eq!(out.fired[0].title, "SoC temperature above 80.0 °C");
        assert_eq!(out.fired[0].peak.v, 86.0);
        // A hotter reading refreshes the peak but does not fire again.
        let out = engine
            .evaluate(&store, "pi", &values(91.0), 70_000)
            .unwrap();
        assert!(out.fired.is_empty());
        assert_eq!(
            store.open_alert_for_rule("r1").unwrap().unwrap().peak.v,
            91.0
        );
        // Back under → resolve.
        let out = engine
            .evaluate(&store, "pi", &values(60.0), 80_000)
            .unwrap();
        assert_eq!(out.resolved.len(), 1);
        assert!(store.open_alert_for_rule("r1").unwrap().is_none());

        let history = store.alerts(10).unwrap();
        assert_eq!(
            history.len(),
            1,
            "the alert stays in history after resolving"
        );
        assert_eq!(history[0].resolved_at, Some(80_000));
    }

    #[test]
    fn a_disabled_rule_never_fires() {
        let store = Store::in_memory(15_000).unwrap();
        let mut r = rule("above", 80.0, 0.0);
        r.enabled = false;
        store.upsert_rule(&r).unwrap();
        let mut engine = Engine::new();
        let out = engine.evaluate(&store, "pi", &values(99.0), 1_000).unwrap();
        assert!(out.fired.is_empty() && out.resolved.is_empty());
        assert!(store.alerts(10).unwrap().is_empty());
    }

    #[test]
    fn a_missing_value_is_skipped_rather_than_treated_as_zero() {
        let store = Store::in_memory(15_000).unwrap();
        // A "below" rule would fire instantly if a missing metric read as 0.
        store
            .upsert_rule(&Rule {
                series_key: "disk.used_pct".into(),
                op: "below".into(),
                threshold: 10.0,
                dwell_s: 0.0,
                ..rule("below", 10.0, 0.0)
            })
            .unwrap();
        let mut engine = Engine::new();
        let out = engine.evaluate(&store, "pi", &values(50.0), 1_000).unwrap();
        assert!(
            out.fired.is_empty(),
            "no sample for disk.used_pct → no decision"
        );
    }

    #[test]
    fn only_one_alert_is_open_per_rule_at_a_time() {
        let store = Store::in_memory(15_000).unwrap();
        store.upsert_rule(&rule("above", 80.0, 0.0)).unwrap();
        let mut engine = Engine::new();
        engine.evaluate(&store, "pi", &values(85.0), 1_000).unwrap();
        engine.evaluate(&store, "pi", &values(85.0), 2_000).unwrap();
        engine.evaluate(&store, "pi", &values(85.0), 3_000).unwrap();
        assert_eq!(store.alerts(10).unwrap().len(), 1);
    }

    #[test]
    fn backtest_reads_the_stores_real_samples() {
        let store = Store::in_memory(15_000).unwrap();
        for i in 0..20 {
            let mut v = Values::new();
            v.insert(
                "cpu.temp_c".into(),
                if (5..15).contains(&i) { 90.0 } else { 50.0 },
            );
            store.push(crate::store::Snapshot {
                produced_at: i * 10_000,
                stale_after: 15_000,
                very_stale_after: 60_000,
                values: v,
            });
        }
        store.flush().unwrap();
        let spans = backtest(&store, "cpu.temp_c", "above", 80.0, 60.0, 0, 200_000).unwrap();
        assert_eq!(
            spans,
            vec![FiredSpan {
                from: 50_000,
                to: 150_000
            }]
        );
    }
}
