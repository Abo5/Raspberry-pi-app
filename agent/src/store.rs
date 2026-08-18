//! Phase-2 time-series store: SQLite, per planning/08-DATA-MODEL.md §3 (option A).
//!
//! Three things this file is careful about, because the product promises them:
//!
//! * **Never invent data.** Samples are stored as taken. Queries return the
//!   samples that exist plus the *coverage* intervals the agent actually sampled,
//!   so a client can draw a gap as a gap instead of a straight line (§1).
//! * **Stats exclude gaps** and say how much time they excluded (§5) — an average
//!   over missing minutes is a lie.
//! * **SD endurance** (§8, TC-7): samples are buffered in memory and written in
//!   one batched transaction; compaction runs on a schedule, not per sample.
//!
//! Unflushed samples are merged into query results, so a chart is live even
//! though the writer only touches the card every `flush_interval`.

use std::collections::HashMap;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::Result;
use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};

use crate::metrics::Values;

pub fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

const DAY_MS: i64 = 86_400_000;

/// Rollup tiers: (tier id, bucket resolution in ms). Tier 0 is raw.
const TIERS: [(i64, i64); 3] = [(1, 60_000), (2, 600_000), (3, 3_600_000)];

fn tier_name(tier: i64) -> &'static str {
    match tier {
        1 => "1m",
        2 => "10m",
        3 => "1h",
        _ => "raw",
    }
}

// ---------------------------------------------------------------- value types

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Snapshot {
    pub produced_at: i64,
    pub stale_after: u64,
    pub very_stale_after: u64,
    pub values: Values,
}

#[derive(Clone, Debug, Serialize)]
pub struct Sample {
    pub t: i64,
    pub v: f64,
    /// Present only for rollup tiers, so a chart can draw the band it summarises.
    #[serde(rename = "vMin", skip_serializing_if = "Option::is_none")]
    pub v_min: Option<f64>,
    #[serde(rename = "vMax", skip_serializing_if = "Option::is_none")]
    pub v_max: Option<f64>,
}

impl Sample {
    fn raw(t: i64, v: f64) -> Self {
        Sample {
            t,
            v,
            v_min: None,
            v_max: None,
        }
    }
}

#[derive(Clone, Copy, Debug, Serialize, PartialEq)]
pub struct Interval {
    pub from: i64,
    pub to: i64,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SeriesStats {
    pub min: f64,
    pub avg: f64,
    pub max: f64,
    pub p95: f64,
    pub n: usize,
    /// Milliseconds of the requested window with no coverage — excluded from the
    /// stats above and shown to the user rather than silently averaged over.
    pub excluded_ms: i64,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SeriesResult {
    pub key: String,
    /// Which tier answered: "raw" | "1m" | "10m" | "1h".
    pub rollup: &'static str,
    pub resolution_s: i64,
    pub samples: Vec<Sample>,
    pub coverage: Vec<Interval>,
    pub stats: Option<SeriesStats>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Rule {
    pub id: String,
    pub series_key: String,
    pub op: String, // above | below
    pub threshold: f64,
    pub dwell_s: f64,
    pub severity: String,
    pub enabled: bool,
    pub notify: bool,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
pub struct Peak {
    pub v: f64,
    pub t: i64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Alert {
    pub id: String,
    pub rule_id: String,
    pub agent_id: String,
    pub series_key: String,
    pub severity: String,
    pub title: String,
    pub fired_at: i64,
    pub resolved_at: Option<i64>,
    pub acknowledged_at: Option<i64>,
    pub snoozed_until: Option<i64>,
    pub peak: Peak,
}

#[derive(Clone, Copy, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ActionRun {
    pub at: i64,
    pub exit_code: i32,
    pub duration_s: f64,
}

/// Retention, in days per tier (0 = raw).
#[derive(Clone, Copy, Debug)]
pub struct Retention {
    pub raw_days: i64,
    pub t1_days: i64,
    pub t2_days: i64,
    pub t3_days: i64,
}

// --------------------------------------------------------------------- store

#[derive(Clone)]
pub struct Store {
    inner: Arc<Mutex<Inner>>,
}

struct Inner {
    conn: Connection,
    latest: Option<Snapshot>,
    pending: Vec<Snapshot>,
    series_ids: HashMap<String, i64>,
    /// A sample further from the previous one than this starts a new coverage
    /// interval: the agent demonstrably wasn't sampling in between.
    gap_tolerance_ms: i64,
}

impl Store {
    /// Open (creating if needed) the database at `path`.
    pub fn open(path: &Path, gap_tolerance_ms: i64) -> Result<Store> {
        if let Some(dir) = path.parent() {
            if !dir.as_os_str().is_empty() {
                std::fs::create_dir_all(dir)?;
            }
        }
        let conn = Connection::open(path)?;
        Store::from_conn(conn, gap_tolerance_ms)
    }

    pub fn in_memory(gap_tolerance_ms: i64) -> Result<Store> {
        Store::from_conn(Connection::open_in_memory()?, gap_tolerance_ms)
    }

    fn from_conn(conn: Connection, gap_tolerance_ms: i64) -> Result<Store> {
        // WAL + NORMAL keeps the write pattern append-ish, which is what the SD
        // card wants; losing the last sample on a power cut is acceptable, a
        // corrupt database is not.
        let _ = conn.pragma_update(None, "journal_mode", "WAL");
        conn.pragma_update(None, "synchronous", "NORMAL")?;
        conn.execute_batch(SCHEMA)?;
        Ok(Store {
            inner: Arc::new(Mutex::new(Inner {
                conn,
                latest: None,
                pending: Vec::new(),
                series_ids: HashMap::new(),
                gap_tolerance_ms,
            })),
        })
    }

    // ----------------------------------------------------------------- writes

    /// Record a snapshot. Kept in memory; `flush` writes it.
    pub fn push(&self, snap: Snapshot) {
        let mut g = self.inner.lock().unwrap();
        g.latest = Some(snap.clone());
        g.pending.push(snap);
    }

    pub fn pending_len(&self) -> usize {
        self.inner.lock().unwrap().pending.len()
    }

    /// Write every buffered snapshot in one transaction and update coverage.
    pub fn flush(&self) -> Result<usize> {
        let mut g = self.inner.lock().unwrap();
        if g.pending.is_empty() {
            return Ok(0);
        }
        let pending = std::mem::take(&mut g.pending);
        let gap = g.gap_tolerance_ms;
        let Inner {
            conn, series_ids, ..
        } = &mut *g;

        let tx = conn.unchecked_transaction()?;
        let mut written = 0usize;
        for snap in &pending {
            for (key, v) in &snap.values {
                let id = series_id(&tx, series_ids, key)?;
                tx.execute(
                    "INSERT OR REPLACE INTO sample_raw(series_id, t, v) VALUES (?1, ?2, ?3)",
                    params![id, snap.produced_at, v],
                )?;
                written += 1;
            }
            extend_coverage(&tx, snap.produced_at, gap)?;
        }
        tx.commit()?;
        Ok(written)
    }

    pub fn latest(&self) -> Option<Snapshot> {
        self.inner.lock().unwrap().latest.clone()
    }

    // ---------------------------------------------------------------- queries

    /// History for one series. Picks the finest tier whose point count fits in
    /// `max_points` and reports which tier that was, so the chart can state its
    /// own resolution instead of implying full fidelity.
    pub fn series(&self, key: &str, from: i64, to: i64, max_points: i64) -> Result<SeriesResult> {
        let g = self.inner.lock().unwrap();
        let span = (to - from).max(0);
        let max_points = max_points.max(1);

        let id: Option<i64> = g
            .conn
            .query_row("SELECT id FROM series WHERE key = ?1", params![key], |r| {
                r.get(0)
            })
            .optional()?;
        let coverage =
            coverage_including_pending(&g.conn, &g.pending, g.gap_tolerance_ms, from, to)?;

        let Some(id) = id else {
            // Never written yet — but it may still have been *sampled* in the
            // current unflushed batch, which is the normal state for the first
            // minute after start. Answer from the buffer rather than claiming
            // there is no data.
            let mut samples: Vec<Sample> = g
                .pending
                .iter()
                .filter(|s| s.produced_at >= from && s.produced_at <= to)
                .filter_map(|s| s.values.get(key).map(|v| Sample::raw(s.produced_at, *v)))
                .collect();
            samples.sort_by_key(|s| s.t);
            samples.dedup_by_key(|s| s.t);
            let stats = stats_over(&samples, from, to, &coverage);
            return Ok(SeriesResult {
                key: key.to_string(),
                rollup: "raw",
                resolution_s: 0,
                samples,
                coverage,
                stats,
            });
        };

        // Raw first; step up tiers only when raw would overflow max_points.
        let mut chosen_tier = 0i64;
        let mut resolution_ms = 0i64;
        let raw_count: i64 = g.conn.query_row(
            "SELECT COUNT(*) FROM sample_raw WHERE series_id = ?1 AND t BETWEEN ?2 AND ?3",
            params![id, from, to],
            |r| r.get(0),
        )?;
        if raw_count > max_points {
            for (tier, res) in TIERS {
                chosen_tier = tier;
                resolution_ms = res;
                if span / res <= max_points {
                    break;
                }
            }
        }

        let mut samples = if chosen_tier == 0 {
            let mut st = g.conn.prepare(
                "SELECT t, v FROM sample_raw WHERE series_id = ?1 AND t BETWEEN ?2 AND ?3 ORDER BY t",
            )?;
            let rows = st.query_map(params![id, from, to], |r| {
                Ok(Sample::raw(r.get(0)?, r.get(1)?))
            })?;
            rows.collect::<rusqlite::Result<Vec<_>>>()?
        } else {
            let mut st = g.conn.prepare(
                "SELECT t, v_avg, v_min, v_max FROM sample_rollup
                 WHERE series_id = ?1 AND tier = ?2 AND t BETWEEN ?3 AND ?4 ORDER BY t",
            )?;
            let rows = st.query_map(params![id, chosen_tier, from, to], |r| {
                Ok(Sample {
                    t: r.get(0)?,
                    v: r.get(1)?,
                    v_min: r.get(2)?,
                    v_max: r.get(3)?,
                })
            })?;
            rows.collect::<rusqlite::Result<Vec<_>>>()?
        };

        // Merge samples taken since the last flush so the tail of a live chart is
        // current. Only meaningful for the raw tier.
        if chosen_tier == 0 {
            for snap in g.pending.iter() {
                if snap.produced_at < from || snap.produced_at > to {
                    continue;
                }
                if let Some(v) = snap.values.get(key) {
                    samples.push(Sample::raw(snap.produced_at, *v));
                }
            }
            samples.sort_by_key(|s| s.t);
            samples.dedup_by_key(|s| s.t);
        }

        let stats = stats_over(&samples, from, to, &coverage);
        Ok(SeriesResult {
            key: key.to_string(),
            rollup: tier_name(chosen_tier),
            resolution_s: resolution_ms / 1000,
            samples,
            coverage,
            stats,
        })
    }

    /// Raw samples only — what the rules engine backtests against.
    pub fn raw_samples(&self, key: &str, from: i64, to: i64) -> Result<Vec<Sample>> {
        let g = self.inner.lock().unwrap();
        let id: Option<i64> = g
            .conn
            .query_row("SELECT id FROM series WHERE key = ?1", params![key], |r| {
                r.get(0)
            })
            .optional()?;
        // A series that exists only in the unflushed buffer still has samples.
        let mut out: Vec<Sample> = match id {
            Some(id) => {
                let mut st = g.conn.prepare(
                    "SELECT t, v FROM sample_raw WHERE series_id = ?1 AND t BETWEEN ?2 AND ?3 ORDER BY t",
                )?;
                let rows = st.query_map(params![id, from, to], |r| {
                    Ok(Sample::raw(r.get(0)?, r.get(1)?))
                })?;
                rows.collect::<rusqlite::Result<Vec<_>>>()?
            }
            None => vec![],
        };
        for snap in g.pending.iter() {
            if snap.produced_at >= from && snap.produced_at <= to {
                if let Some(v) = snap.values.get(key) {
                    out.push(Sample::raw(snap.produced_at, *v));
                }
            }
        }
        out.sort_by_key(|s| s.t);
        out.dedup_by_key(|s| s.t);
        Ok(out)
    }

    pub fn coverage(&self, from: i64, to: i64) -> Result<Vec<Interval>> {
        let g = self.inner.lock().unwrap();
        coverage_including_pending(&g.conn, &g.pending, g.gap_tolerance_ms, from, to)
    }

    pub fn series_keys(&self) -> Result<Vec<String>> {
        let g = self.inner.lock().unwrap();
        let mut st = g.conn.prepare("SELECT key FROM series ORDER BY key")?;
        let rows = st.query_map([], |r| r.get(0))?;
        Ok(rows.collect::<rusqlite::Result<Vec<String>>>()?)
    }

    // ------------------------------------------------------------------ rules

    pub fn rules(&self) -> Result<Vec<Rule>> {
        let g = self.inner.lock().unwrap();
        let mut st = g.conn.prepare(
            "SELECT id, series_key, op, threshold, dwell_s, severity, enabled, notify
             FROM rule ORDER BY id",
        )?;
        let rows = st.query_map([], |r| {
            Ok(Rule {
                id: r.get(0)?,
                series_key: r.get(1)?,
                op: r.get(2)?,
                threshold: r.get(3)?,
                dwell_s: r.get(4)?,
                severity: r.get(5)?,
                enabled: r.get::<_, i64>(6)? != 0,
                notify: r.get::<_, i64>(7)? != 0,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    pub fn upsert_rule(&self, rule: &Rule) -> Result<()> {
        let g = self.inner.lock().unwrap();
        g.conn.execute(
            "INSERT INTO rule(id, series_key, op, threshold, dwell_s, severity, enabled, notify)
             VALUES (?1,?2,?3,?4,?5,?6,?7,?8)
             ON CONFLICT(id) DO UPDATE SET
               series_key=excluded.series_key, op=excluded.op, threshold=excluded.threshold,
               dwell_s=excluded.dwell_s, severity=excluded.severity,
               enabled=excluded.enabled, notify=excluded.notify",
            params![
                rule.id,
                rule.series_key,
                rule.op,
                rule.threshold,
                rule.dwell_s,
                rule.severity,
                rule.enabled as i64,
                rule.notify as i64
            ],
        )?;
        Ok(())
    }

    pub fn delete_rule(&self, id: &str) -> Result<bool> {
        let g = self.inner.lock().unwrap();
        let n = g
            .conn
            .execute("DELETE FROM rule WHERE id = ?1", params![id])?;
        Ok(n > 0)
    }

    /// Seed the shipped default rules exactly once, so a rule the user deletes
    /// doesn't come back on the next restart.
    pub fn seed_rules_once(&self, rules: &[Rule]) -> Result<bool> {
        {
            let g = self.inner.lock().unwrap();
            let done: Option<String> = g
                .conn
                .query_row("SELECT v FROM meta WHERE k = 'rules_seeded'", [], |r| {
                    r.get(0)
                })
                .optional()?;
            if done.is_some() {
                return Ok(false);
            }
        }
        for r in rules {
            self.upsert_rule(r)?;
        }
        let g = self.inner.lock().unwrap();
        g.conn.execute(
            "INSERT OR REPLACE INTO meta(k, v) VALUES ('rules_seeded', '1')",
            [],
        )?;
        Ok(true)
    }

    // ----------------------------------------------------------------- alerts

    /// Newest first. Alert history is authoritative here and the client cannot
    /// delete it (data-model §7) — there is deliberately no `delete_alert`.
    pub fn alerts(&self, limit: i64) -> Result<Vec<Alert>> {
        let g = self.inner.lock().unwrap();
        let mut st = g.conn.prepare(
            "SELECT id, rule_id, agent_id, series_key, severity, title, fired_at, resolved_at,
                    acknowledged_at, snoozed_until, peak_v, peak_t
             FROM alert ORDER BY fired_at DESC LIMIT ?1",
        )?;
        let rows = st.query_map(params![limit], row_to_alert)?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    pub fn open_alert_for_rule(&self, rule_id: &str) -> Result<Option<Alert>> {
        let g = self.inner.lock().unwrap();
        let alert = g
            .conn
            .query_row(
                "SELECT id, rule_id, agent_id, series_key, severity, title, fired_at, resolved_at,
                        acknowledged_at, snoozed_until, peak_v, peak_t
                 FROM alert WHERE rule_id = ?1 AND resolved_at IS NULL
                 ORDER BY fired_at DESC LIMIT 1",
                params![rule_id],
                row_to_alert,
            )
            .optional()?;
        Ok(alert)
    }

    pub fn insert_alert(&self, a: &Alert) -> Result<()> {
        let g = self.inner.lock().unwrap();
        g.conn.execute(
            "INSERT INTO alert(id, rule_id, agent_id, series_key, severity, title, fired_at,
                               resolved_at, acknowledged_at, snoozed_until, peak_v, peak_t)
             VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12)",
            params![
                a.id,
                a.rule_id,
                a.agent_id,
                a.series_key,
                a.severity,
                a.title,
                a.fired_at,
                a.resolved_at,
                a.acknowledged_at,
                a.snoozed_until,
                a.peak.v,
                a.peak.t
            ],
        )?;
        Ok(())
    }

    pub fn update_peak(&self, id: &str, peak: Peak) -> Result<()> {
        let g = self.inner.lock().unwrap();
        g.conn.execute(
            "UPDATE alert SET peak_v = ?2, peak_t = ?3 WHERE id = ?1",
            params![id, peak.v, peak.t],
        )?;
        Ok(())
    }

    pub fn resolve_alert(&self, id: &str, at: i64) -> Result<()> {
        let g = self.inner.lock().unwrap();
        g.conn.execute(
            "UPDATE alert SET resolved_at = ?2 WHERE id = ?1 AND resolved_at IS NULL",
            params![id, at],
        )?;
        Ok(())
    }

    pub fn ack_alert(&self, id: &str, at: i64) -> Result<bool> {
        let g = self.inner.lock().unwrap();
        let n = g.conn.execute(
            "UPDATE alert SET acknowledged_at = ?2 WHERE id = ?1",
            params![id, at],
        )?;
        Ok(n > 0)
    }

    pub fn snooze_alert(&self, id: &str, until: i64) -> Result<bool> {
        let g = self.inner.lock().unwrap();
        let n = g.conn.execute(
            "UPDATE alert SET snoozed_until = ?2 WHERE id = ?1",
            params![id, until],
        )?;
        Ok(n > 0)
    }

    // ------------------------------------------------------------ action runs

    pub fn record_run(&self, action_id: &str, run: ActionRun) -> Result<()> {
        let g = self.inner.lock().unwrap();
        g.conn.execute(
            "INSERT INTO action_run(action_id, at, exit_code, duration_s) VALUES (?1,?2,?3,?4)
             ON CONFLICT(action_id) DO UPDATE SET at=excluded.at,
               exit_code=excluded.exit_code, duration_s=excluded.duration_s",
            params![action_id, run.at, run.exit_code, run.duration_s],
        )?;
        Ok(())
    }

    pub fn last_runs(&self) -> Result<HashMap<String, ActionRun>> {
        let g = self.inner.lock().unwrap();
        let mut st = g
            .conn
            .prepare("SELECT action_id, at, exit_code, duration_s FROM action_run")?;
        let rows = st.query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                ActionRun {
                    at: r.get(1)?,
                    exit_code: r.get(2)?,
                    duration_s: r.get(3)?,
                },
            ))
        })?;
        Ok(rows.collect::<rusqlite::Result<HashMap<_, _>>>()?)
    }

    // ------------------------------------------------- compaction & retention

    /// Roll complete buckets up a tier at a time (raw → 1m → 10m → 1h), then
    /// prune anything past its retention. Idempotent: re-running recomputes the
    /// same buckets rather than double-counting.
    pub fn compact(&self, now: i64, retention: Retention) -> Result<CompactReport> {
        let g = self.inner.lock().unwrap();
        let tx = g.conn.unchecked_transaction()?;
        let mut report = CompactReport::default();

        for (idx, (tier, res)) in TIERS.iter().enumerate() {
            // Only buckets that have certainly ended get rolled up.
            let cutoff = (now / res) * res;
            let rolled = if idx == 0 {
                tx.execute(
                    "INSERT INTO sample_rollup(series_id, tier, t, v_avg, v_min, v_max, n)
                     SELECT series_id, ?1, (t / ?2) * ?2, AVG(v), MIN(v), MAX(v), COUNT(*)
                     FROM sample_raw WHERE t < ?3
                     GROUP BY series_id, (t / ?2)
                     ON CONFLICT(series_id, tier, t) DO UPDATE SET
                       v_avg=excluded.v_avg, v_min=excluded.v_min,
                       v_max=excluded.v_max, n=excluded.n",
                    params![tier, res, cutoff],
                )?
            } else {
                let (lower, _) = TIERS[idx - 1];
                tx.execute(
                    "INSERT INTO sample_rollup(series_id, tier, t, v_avg, v_min, v_max, n)
                     SELECT series_id, ?1, (t / ?2) * ?2,
                            SUM(v_avg * n) / SUM(n), MIN(v_min), MAX(v_max), SUM(n)
                     FROM sample_rollup WHERE tier = ?4 AND t < ?3
                     GROUP BY series_id, (t / ?2)
                     ON CONFLICT(series_id, tier, t) DO UPDATE SET
                       v_avg=excluded.v_avg, v_min=excluded.v_min,
                       v_max=excluded.v_max, n=excluded.n",
                    params![tier, res, cutoff, lower],
                )?
            };
            report.rolled += rolled;
        }

        // Prune. Raw goes first because it is by far the biggest table.
        report.pruned_raw = tx.execute(
            "DELETE FROM sample_raw WHERE t < ?1",
            params![now - retention.raw_days * DAY_MS],
        )?;
        for (tier, days) in [
            (1i64, retention.t1_days),
            (2, retention.t2_days),
            (3, retention.t3_days),
        ] {
            report.pruned_rollup += tx.execute(
                "DELETE FROM sample_rollup WHERE tier = ?1 AND t < ?2",
                params![tier, now - days * DAY_MS],
            )?;
        }
        // Coverage is only useful as far back as the coarsest data we still keep.
        report.pruned_coverage = tx.execute(
            "DELETE FROM coverage WHERE to_t < ?1",
            params![now - retention.t3_days * DAY_MS],
        )?;
        tx.commit()?;
        Ok(report)
    }

    pub fn optimize(&self) -> Result<()> {
        let g = self.inner.lock().unwrap();
        g.conn.execute_batch("PRAGMA optimize;")?;
        Ok(())
    }

    /// Rows per table — feeds the Diagnostics screen and `--diagnostics`.
    pub fn counts(&self) -> Result<StoreCounts> {
        let g = self.inner.lock().unwrap();
        let one = |sql: &str| -> Result<i64> { Ok(g.conn.query_row(sql, [], |r| r.get(0))?) };
        Ok(StoreCounts {
            series: one("SELECT COUNT(*) FROM series")?,
            samples_raw: one("SELECT COUNT(*) FROM sample_raw")?,
            samples_rollup: one("SELECT COUNT(*) FROM sample_rollup")?,
            coverage_intervals: one("SELECT COUNT(*) FROM coverage")?,
            alerts: one("SELECT COUNT(*) FROM alert")?,
            oldest_sample_t: g.conn.query_row("SELECT MIN(t) FROM sample_raw", [], |r| {
                r.get::<_, Option<i64>>(0)
            })?,
        })
    }
}

#[derive(Clone, Copy, Debug, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CompactReport {
    pub rolled: usize,
    pub pruned_raw: usize,
    pub pruned_rollup: usize,
    pub pruned_coverage: usize,
}

#[derive(Clone, Copy, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct StoreCounts {
    pub series: i64,
    pub samples_raw: i64,
    pub samples_rollup: i64,
    pub coverage_intervals: i64,
    pub alerts: i64,
    pub oldest_sample_t: Option<i64>,
}

// ------------------------------------------------------------------ internals

fn row_to_alert(r: &rusqlite::Row) -> rusqlite::Result<Alert> {
    Ok(Alert {
        id: r.get(0)?,
        rule_id: r.get(1)?,
        agent_id: r.get(2)?,
        series_key: r.get(3)?,
        severity: r.get(4)?,
        title: r.get(5)?,
        fired_at: r.get(6)?,
        resolved_at: r.get(7)?,
        acknowledged_at: r.get(8)?,
        snoozed_until: r.get(9)?,
        peak: Peak {
            v: r.get(10)?,
            t: r.get(11)?,
        },
    })
}

fn series_id(conn: &Connection, cache: &mut HashMap<String, i64>, key: &str) -> Result<i64> {
    if let Some(id) = cache.get(key) {
        return Ok(*id);
    }
    conn.execute(
        "INSERT OR IGNORE INTO series(key) VALUES (?1)",
        params![key],
    )?;
    let id: i64 = conn.query_row("SELECT id FROM series WHERE key = ?1", params![key], |r| {
        r.get(0)
    })?;
    cache.insert(key.to_string(), id);
    Ok(id)
}

/// Extend the newest coverage interval, or start a new one if the agent clearly
/// wasn't sampling in between. This is what lets the client tell "the Pi had no
/// data" apart from "my phone was offline".
fn extend_coverage(conn: &Connection, t: i64, gap_tolerance_ms: i64) -> Result<()> {
    let last: Option<(i64, i64)> = conn
        .query_row(
            "SELECT id, to_t FROM coverage ORDER BY to_t DESC LIMIT 1",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    match last {
        Some((id, to_t)) if t >= to_t && t - to_t <= gap_tolerance_ms => {
            conn.execute(
                "UPDATE coverage SET to_t = ?2 WHERE id = ?1",
                params![id, t],
            )?;
        }
        _ => {
            conn.execute(
                "INSERT INTO coverage(from_t, to_t) VALUES (?1, ?1)",
                params![t],
            )?;
        }
    }
    Ok(())
}

fn coverage_in(conn: &Connection, from: i64, to: i64) -> Result<Vec<Interval>> {
    let mut st = conn.prepare(
        "SELECT from_t, to_t FROM coverage WHERE to_t >= ?1 AND from_t <= ?2 ORDER BY from_t",
    )?;
    let rows = st.query_map(params![from, to], |r| {
        let f: i64 = r.get(0)?;
        let t: i64 = r.get(1)?;
        Ok(Interval {
            from: f.max(from),
            to: t.min(to),
        })
    })?;
    Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
}

/// Coverage as the caller should see it: what's been written, plus what has been
/// sampled but not flushed yet.
///
/// Without the second half, the first minute after a start would return samples
/// while claiming no coverage — the stats would then report the whole window as
/// excluded, which is precisely the kind of quiet contradiction this store is
/// supposed to prevent.
fn coverage_including_pending(
    conn: &Connection,
    pending: &[Snapshot],
    gap_tolerance_ms: i64,
    from: i64,
    to: i64,
) -> Result<Vec<Interval>> {
    let mut ivs = coverage_in(conn, from, to)?;
    for iv in contiguous_runs(pending, gap_tolerance_ms) {
        if iv.to >= from && iv.from <= to {
            ivs.push(Interval {
                from: iv.from.max(from),
                to: iv.to.min(to),
            });
        }
    }
    Ok(merge_intervals(ivs, gap_tolerance_ms))
}

/// Group buffered snapshots into runs, splitting on the same gap rule the
/// persisted coverage uses.
fn contiguous_runs(pending: &[Snapshot], gap_tolerance_ms: i64) -> Vec<Interval> {
    let mut ts: Vec<i64> = pending.iter().map(|s| s.produced_at).collect();
    ts.sort_unstable();
    ts.dedup();
    let mut out: Vec<Interval> = Vec::new();
    for t in ts {
        match out.last_mut() {
            Some(last) if t - last.to <= gap_tolerance_ms => last.to = t,
            _ => out.push(Interval { from: t, to: t }),
        }
    }
    out
}

/// Merge intervals that overlap or sit within the gap tolerance of each other.
fn merge_intervals(mut ivs: Vec<Interval>, gap_tolerance_ms: i64) -> Vec<Interval> {
    ivs.sort_by_key(|i| i.from);
    let mut out: Vec<Interval> = Vec::new();
    for iv in ivs {
        match out.last_mut() {
            Some(last) if iv.from - last.to <= gap_tolerance_ms => last.to = last.to.max(iv.to),
            _ => out.push(iv),
        }
    }
    out
}

/// min/avg/max/p95 over the samples we actually have, plus the amount of the
/// window that had no coverage at all (data-model §5).
fn stats_over(
    samples: &[Sample],
    from: i64,
    to: i64,
    coverage: &[Interval],
) -> Option<SeriesStats> {
    if samples.is_empty() {
        return None;
    }
    let mut vs: Vec<f64> = samples.iter().map(|s| s.v).collect();
    vs.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    let n = vs.len();
    let sum: f64 = vs.iter().sum();
    let idx = (((n as f64) * 0.95).ceil() as usize)
        .saturating_sub(1)
        .min(n - 1);
    let covered: i64 = coverage.iter().map(|i| (i.to - i.from).max(0)).sum();
    Some(SeriesStats {
        min: vs[0],
        avg: sum / n as f64,
        max: vs[n - 1],
        p95: vs[idx],
        n,
        excluded_ms: ((to - from) - covered).max(0),
    })
}

const SCHEMA: &str = r#"
CREATE TABLE IF NOT EXISTS series (
  id   INTEGER PRIMARY KEY,
  key  TEXT NOT NULL UNIQUE,
  unit TEXT,
  kind TEXT
);
CREATE TABLE IF NOT EXISTS sample_raw (
  series_id INTEGER NOT NULL,
  t         INTEGER NOT NULL,
  v         REAL    NOT NULL,
  PRIMARY KEY (series_id, t)
) WITHOUT ROWID;
CREATE INDEX IF NOT EXISTS sample_raw_t ON sample_raw(t);
CREATE TABLE IF NOT EXISTS sample_rollup (
  series_id INTEGER NOT NULL,
  tier      INTEGER NOT NULL,
  t         INTEGER NOT NULL,
  v_avg     REAL    NOT NULL,
  v_min     REAL    NOT NULL,
  v_max     REAL    NOT NULL,
  n         INTEGER NOT NULL,
  PRIMARY KEY (series_id, tier, t)
) WITHOUT ROWID;
CREATE TABLE IF NOT EXISTS coverage (
  id     INTEGER PRIMARY KEY,
  from_t INTEGER NOT NULL,
  to_t   INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS rule (
  id         TEXT PRIMARY KEY,
  series_key TEXT NOT NULL,
  op         TEXT NOT NULL,
  threshold  REAL NOT NULL,
  dwell_s    REAL NOT NULL,
  severity   TEXT NOT NULL,
  enabled    INTEGER NOT NULL DEFAULT 1,
  notify     INTEGER NOT NULL DEFAULT 1
);
CREATE TABLE IF NOT EXISTS alert (
  id              TEXT PRIMARY KEY,
  rule_id         TEXT NOT NULL,
  agent_id        TEXT NOT NULL DEFAULT '',
  series_key      TEXT NOT NULL,
  severity        TEXT NOT NULL,
  title           TEXT NOT NULL,
  fired_at        INTEGER NOT NULL,
  resolved_at     INTEGER,
  acknowledged_at INTEGER,
  snoozed_until   INTEGER,
  peak_v          REAL NOT NULL,
  peak_t          INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS alert_fired ON alert(fired_at DESC);
CREATE TABLE IF NOT EXISTS action_run (
  action_id  TEXT PRIMARY KEY,
  at         INTEGER NOT NULL,
  exit_code  INTEGER NOT NULL,
  duration_s REAL NOT NULL
);
CREATE TABLE IF NOT EXISTS meta (k TEXT PRIMARY KEY, v TEXT NOT NULL);
"#;

#[cfg(test)]
mod tests {
    use super::*;

    const RET: Retention = Retention {
        raw_days: 90,
        t1_days: 90,
        t2_days: 365,
        t3_days: 730,
    };

    fn snap(t: i64, temp: f64) -> Snapshot {
        let mut values = Values::new();
        values.insert("cpu.temp_c".into(), temp);
        Snapshot {
            produced_at: t,
            stale_after: 15_000,
            very_stale_after: 60_000,
            values,
        }
    }

    fn store() -> Store {
        Store::in_memory(15_000).unwrap()
    }

    #[test]
    fn a_flushed_sample_comes_back_out() {
        let s = store();
        s.push(snap(1_000, 42.0));
        assert_eq!(s.flush().unwrap(), 1);
        let r = s.series("cpu.temp_c", 0, 2_000, 500).unwrap();
        assert_eq!(r.rollup, "raw");
        assert_eq!(r.samples.len(), 1);
        assert_eq!(r.samples[0].v, 42.0);
    }

    #[test]
    fn unflushed_samples_still_show_in_a_query() {
        let s = store();
        s.push(snap(1_000, 40.0));
        s.push(snap(6_000, 41.0));
        // No flush() — the chart must still be live.
        let r = s.series("cpu.temp_c", 0, 10_000, 500).unwrap();
        assert_eq!(r.samples.len(), 2);
        assert_eq!(s.pending_len(), 2);
    }

    #[test]
    fn a_flush_does_not_duplicate_merged_pending_samples() {
        let s = store();
        s.push(snap(1_000, 40.0));
        s.flush().unwrap();
        s.push(snap(1_000, 40.0)); // same instant re-pushed
        let r = s.series("cpu.temp_c", 0, 10_000, 500).unwrap();
        assert_eq!(r.samples.len(), 1, "dedup by timestamp");
    }

    #[test]
    fn an_unknown_series_is_empty_not_an_error() {
        let s = store();
        let r = s.series("nope.at.all", 0, 1_000, 100).unwrap();
        assert!(r.samples.is_empty());
        assert!(r.stats.is_none());
    }

    #[test]
    fn coverage_splits_on_a_real_gap_and_not_on_a_normal_cadence() {
        let s = store();
        for i in 0..5 {
            s.push(snap(i * 5_000, 40.0)); // every 5 s, inside the 15 s tolerance
        }
        s.push(snap(600_000, 40.0)); // ten minutes later: a genuine gap
        s.flush().unwrap();
        let cov = s.coverage(0, 700_000).unwrap();
        assert_eq!(cov.len(), 2, "one interval per contiguous run: {cov:?}");
        assert_eq!(
            cov[0],
            Interval {
                from: 0,
                to: 20_000
            }
        );
        assert_eq!(
            cov[1],
            Interval {
                from: 600_000,
                to: 600_000
            }
        );
    }

    #[test]
    fn buffered_samples_count_as_coverage_so_stats_do_not_contradict_them() {
        let s = store();
        for i in 0..10 {
            s.push(snap(i * 5_000, 50.0)); // sampled, deliberately not flushed
        }
        let r = s.series("cpu.temp_c", 0, 45_000, 500).unwrap();
        assert_eq!(r.samples.len(), 10);
        assert_eq!(
            r.coverage,
            vec![Interval {
                from: 0,
                to: 45_000
            }],
            "samples we hold must be reflected as coverage"
        );
        assert_eq!(
            r.stats.unwrap().excluded_ms,
            0,
            "returning 10 samples while claiming the window was empty would be a lie"
        );
    }

    #[test]
    fn flushed_and_buffered_coverage_join_into_one_interval() {
        let s = store();
        for i in 0..5 {
            s.push(snap(i * 5_000, 50.0)); // 0..20_000
        }
        s.flush().unwrap();
        for i in 5..10 {
            s.push(snap(i * 5_000, 50.0)); // 25_000..45_000, still buffered
        }
        let cov = s.coverage(0, 45_000).unwrap();
        assert_eq!(
            cov,
            vec![Interval {
                from: 0,
                to: 45_000
            }],
            "no phantom gap at the flush boundary"
        );
    }

    #[test]
    fn a_real_gap_inside_the_buffer_is_still_reported_as_a_gap() {
        let s = store();
        s.push(snap(0, 50.0));
        s.push(snap(5_000, 50.0));
        s.push(snap(600_000, 50.0)); // ten minutes later
        let cov = s.coverage(0, 700_000).unwrap();
        assert_eq!(
            cov.len(),
            2,
            "buffering must not paper over a genuine outage: {cov:?}"
        );
    }

    #[test]
    fn stats_report_the_uncovered_time_instead_of_averaging_over_it() {
        let s = store();
        for i in 0..3 {
            s.push(snap(i * 5_000, 50.0)); // covers 0..10_000
        }
        s.flush().unwrap();
        let r = s.series("cpu.temp_c", 0, 60_000, 500).unwrap();
        let st = r.stats.unwrap();
        assert_eq!(st.n, 3);
        assert_eq!(st.avg, 50.0);
        assert_eq!(
            st.excluded_ms, 50_000,
            "the 50 s with no samples is declared"
        );
    }

    #[test]
    fn p95_picks_the_high_end_without_inventing_a_value() {
        let s = store();
        for i in 0..100 {
            s.push(snap(i * 1_000, i as f64));
        }
        s.flush().unwrap();
        let r = s.series("cpu.temp_c", 0, 100_000, 1_000).unwrap();
        let st = r.stats.unwrap();
        assert_eq!(st.min, 0.0);
        assert_eq!(st.max, 99.0);
        assert_eq!(st.p95, 94.0); // ceil(100*0.95)-1 = index 94
    }

    #[test]
    fn compaction_rolls_raw_into_the_one_minute_tier() {
        let s = store();
        // Six samples inside one minute bucket, values 0..5 → avg 2.5.
        for i in 0..6 {
            s.push(snap(i * 10_000, i as f64));
        }
        s.flush().unwrap();
        let report = s.compact(120_000, RET).unwrap();
        assert!(report.rolled > 0);
        // Ask for a resolution too coarse for raw so the 1 m tier answers.
        let r = s.series("cpu.temp_c", 0, 60_000, 3).unwrap();
        assert_eq!(r.rollup, "1m");
        assert_eq!(r.resolution_s, 60);
        assert_eq!(r.samples.len(), 1);
        assert_eq!(r.samples[0].v, 2.5);
        assert_eq!(r.samples[0].v_min, Some(0.0));
        assert_eq!(r.samples[0].v_max, Some(5.0));
    }

    #[test]
    fn compaction_is_idempotent() {
        let s = store();
        for i in 0..6 {
            s.push(snap(i * 10_000, i as f64));
        }
        s.flush().unwrap();
        s.compact(120_000, RET).unwrap();
        s.compact(120_000, RET).unwrap();
        let r = s.series("cpu.temp_c", 0, 60_000, 3).unwrap();
        assert_eq!(
            r.samples.len(),
            1,
            "re-rolling must not duplicate the bucket"
        );
        assert_eq!(r.samples[0].v, 2.5, "nor double-count it");
    }

    #[test]
    fn higher_tiers_are_weighted_by_sample_count() {
        let s = store();
        // Minute 0: six samples of 0. Minute 1: one sample of 70.
        for i in 0..6 {
            s.push(snap(i * 10_000, 0.0));
        }
        s.push(snap(65_000, 70.0));
        s.flush().unwrap();
        s.compact(700_000, RET).unwrap();
        let r = s.series("cpu.temp_c", 0, 600_000, 1).unwrap();
        assert_eq!(r.rollup, "10m");
        // Weighted: (0*6 + 70*1) / 7 = 10, not the unweighted 35.
        assert!(
            (r.samples[0].v - 10.0).abs() < 1e-9,
            "got {}",
            r.samples[0].v
        );
    }

    #[test]
    fn retention_prunes_old_raw_but_keeps_the_rollup() {
        let s = store();
        let now = 100 * DAY_MS;
        s.push(snap(now - 95 * DAY_MS, 40.0)); // older than the 90-day raw retention
        s.push(snap(now - DAY_MS, 41.0));
        s.flush().unwrap();
        s.compact(now, RET).unwrap();
        let counts = s.counts().unwrap();
        assert_eq!(counts.samples_raw, 1, "the 95-day-old raw sample is gone");
        assert!(
            counts.samples_rollup >= 2,
            "but it survives as a rollup bucket"
        );
    }

    #[test]
    fn rules_round_trip_and_seed_only_once() {
        let s = store();
        let r = Rule {
            id: "temp".into(),
            series_key: "cpu.temp_c".into(),
            op: "above".into(),
            threshold: 75.0,
            dwell_s: 60.0,
            severity: "warning".into(),
            enabled: true,
            notify: true,
        };
        assert!(s.seed_rules_once(std::slice::from_ref(&r)).unwrap());
        assert_eq!(s.rules().unwrap().len(), 1);
        assert!(s.delete_rule("temp").unwrap());
        assert!(!s.seed_rules_once(std::slice::from_ref(&r)).unwrap());
        assert_eq!(s.rules().unwrap().len(), 0, "a deleted rule stays deleted");
    }

    #[test]
    fn an_alert_can_be_acked_and_resolved_but_never_deleted() {
        let s = store();
        let a = Alert {
            id: "al-1".into(),
            rule_id: "temp".into(),
            agent_id: "pi".into(),
            series_key: "cpu.temp_c".into(),
            severity: "warning".into(),
            title: "SoC temperature above 75 °C".into(),
            fired_at: 1_000,
            resolved_at: None,
            acknowledged_at: None,
            snoozed_until: None,
            peak: Peak { v: 80.0, t: 1_000 },
        };
        s.insert_alert(&a).unwrap();
        assert!(s.open_alert_for_rule("temp").unwrap().is_some());
        s.update_peak("al-1", Peak { v: 82.0, t: 2_000 }).unwrap();
        assert!(s.ack_alert("al-1", 2_500).unwrap());
        s.resolve_alert("al-1", 3_000).unwrap();
        assert!(s.open_alert_for_rule("temp").unwrap().is_none());
        let all = s.alerts(10).unwrap();
        assert_eq!(all.len(), 1);
        assert_eq!(all[0].peak.v, 82.0);
        assert_eq!(all[0].acknowledged_at, Some(2_500));
        assert_eq!(all[0].resolved_at, Some(3_000));
    }

    #[test]
    fn a_deleted_rule_keeps_its_alert_history() {
        let s = store();
        s.upsert_rule(&Rule {
            id: "temp".into(),
            series_key: "cpu.temp_c".into(),
            op: "above".into(),
            threshold: 70.0,
            dwell_s: 1.0,
            severity: "warning".into(),
            enabled: true,
            notify: true,
        })
        .unwrap();
        s.insert_alert(&Alert {
            id: "al-1".into(),
            rule_id: "temp".into(),
            agent_id: "pi".into(),
            series_key: "cpu.temp_c".into(),
            severity: "warning".into(),
            title: "t".into(),
            fired_at: 1,
            resolved_at: None,
            acknowledged_at: None,
            snoozed_until: None,
            peak: Peak { v: 1.0, t: 1 },
        })
        .unwrap();
        s.delete_rule("temp").unwrap();
        assert_eq!(s.alerts(10).unwrap().len(), 1);
    }

    #[test]
    fn action_runs_keep_only_the_latest_per_action() {
        let s = store();
        s.record_run(
            "reboot",
            ActionRun {
                at: 1,
                exit_code: 0,
                duration_s: 1.0,
            },
        )
        .unwrap();
        s.record_run(
            "reboot",
            ActionRun {
                at: 2,
                exit_code: 1,
                duration_s: 2.0,
            },
        )
        .unwrap();
        let runs = s.last_runs().unwrap();
        assert_eq!(runs.len(), 1);
        assert_eq!(runs["reboot"].at, 2);
        assert_eq!(runs["reboot"].exit_code, 1);
    }
}
