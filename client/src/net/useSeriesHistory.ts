// One hook for chart history that is honest about its source: real samples from
// the Agent's /series when the current Pi has an endpoint, simulated samples for
// the demo Pi. Screens don't need to know which.
import { useEffect, useMemo, useState } from 'react';
import { useStore } from '../store/useStore';
import { Sample, SeriesKey } from '../types';
import { sampleSeries } from '../sim/metrics';
import { fetchSeriesResult, SeriesResult } from './localTransport';

/** What a chart needs in order to describe itself truthfully. */
export interface HistoryMeta {
  /** 'raw' when every stored sample is shown, otherwise the tier that answered. */
  rollup: string;
  /** Bucket width in seconds; 0 for raw. */
  resolutionS: number;
  /** Spans the Agent actually had data for. Everything else is a real gap. */
  coverage: { from: number; to: number }[];
  /** Milliseconds of the window with no data at all. */
  excludedMs: number;
  /**
   * Stats as the Agent computed them — over raw samples, with gaps excluded.
   * Prefer these to recomputing locally: a p95 over hourly averages is not the
   * p95 of the underlying data.
   */
  stats: { min: number; avg: number; max: number; p95: number; n: number } | null;
  /** True when this came from a real Pi rather than the demo generator. */
  real: boolean;
  /** True while the first fetch is outstanding. */
  loading: boolean;
}

const DEMO_META: HistoryMeta = {
  rollup: 'raw',
  resolutionS: 0,
  coverage: [],
  excludedMs: 0,
  stats: null,
  real: false,
  loading: false,
};

/**
 * History plus the metadata that keeps a chart honest.
 *
 * `maxPoints` is passed to the Agent so it can pick a rollup tier; the tier it
 * used comes back in `meta.rollup`, which the chart must show — a line of hourly
 * averages should not look like a line of raw samples.
 */
export function useSeriesHistoryWithMeta(
  key: SeriesKey,
  rangeMs: number,
  tick?: number,
  maxPoints = 600,
): { samples: Sample[]; meta: HistoryMeta } {
  const agentId = useStore((s) => s.currentAgentId);
  const endpoint = useStore((s) => (agentId ? s.endpoints[agentId] : undefined));
  const [real, setReal] = useState<SeriesResult | null>(null);
  const [loading, setLoading] = useState(!!endpoint);

  useEffect(() => {
    let alive = true;
    if (endpoint) {
      setLoading(true);
      const to = Date.now();
      fetchSeriesResult(endpoint, key, to - rangeMs, to, maxPoints).then((r) => {
        if (!alive) return;
        setReal(r);
        setLoading(false);
      });
    } else {
      setReal(null);
      setLoading(false);
    }
    return () => {
      alive = false;
    };
  }, [endpoint?.ip, endpoint?.port, key, rangeMs, maxPoints, tick]);

  return useMemo(() => {
    if (!endpoint) {
      const to = Date.now();
      return { samples: sampleSeries(key, to - rangeMs, to, 120), meta: DEMO_META };
    }
    return {
      samples: real?.samples ?? [],
      meta: {
        rollup: real?.rollup ?? 'raw',
        resolutionS: real?.resolutionS ?? 0,
        coverage: real?.coverage ?? [],
        excludedMs: real?.stats?.excludedMs ?? 0,
        stats: real?.stats
          ? {
              min: real.stats.min,
              avg: real.stats.avg,
              max: real.stats.max,
              p95: real.stats.p95,
              n: real.stats.n,
            }
          : null,
        real: true,
        loading,
      },
    };
  }, [endpoint, real, loading, key, rangeMs, tick]);
}

/** Samples only, for callers that don't render the metadata. */
export function useSeriesHistory(key: SeriesKey, rangeMs: number, tick?: number): Sample[] {
  return useSeriesHistoryWithMeta(key, rangeMs, tick).samples;
}

/**
 * The one line a chart should print under itself. `null` when there is nothing
 * worth saying (full-resolution real data with no gaps, or the demo).
 */
export function historyNote(meta: HistoryMeta, rangeMs: number): string | null {
  if (!meta.real) return null;
  if (meta.loading) return 'Loading history from the Pi…';
  const parts: string[] = [];
  if (meta.rollup !== 'raw') {
    const label =
      meta.resolutionS >= 3600
        ? `${Math.round(meta.resolutionS / 3600)}-hour`
        : meta.resolutionS >= 60
          ? `${Math.round(meta.resolutionS / 60)}-minute`
          : `${meta.resolutionS}-second`;
    parts.push(`${label} averages`);
  }
  // Only worth mentioning when it is a meaningful slice of the window.
  if (meta.excludedMs > Math.max(60_000, rangeMs * 0.02)) {
    const pct = Math.round((meta.excludedMs / rangeMs) * 100);
    parts.push(`no data for ${pct}% of this range`);
  }
  return parts.length ? parts.join(' · ') : null;
}
