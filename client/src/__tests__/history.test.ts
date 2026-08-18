// `historyNote` is the sentence that stops a chart from lying about itself: a
// line of hourly averages must not read as raw samples, and a range the Pi has
// no data for must say so.
import { historyNote, HistoryMeta } from '../net/useSeriesHistory';

const HOUR = 3_600_000;
const DAY = 24 * HOUR;

function meta(over: Partial<HistoryMeta> = {}): HistoryMeta {
  return {
    rollup: 'raw',
    resolutionS: 0,
    coverage: [],
    excludedMs: 0,
    stats: null,
    real: true,
    loading: false,
    ...over,
  };
}

describe('historyNote', () => {
  it('says nothing for full-resolution data with no gaps', () => {
    expect(historyNote(meta(), HOUR)).toBeNull();
  });

  it('says nothing for the demo Pi, whose data is generated', () => {
    expect(historyNote(meta({ real: false, rollup: '1h', resolutionS: 3600 }), DAY)).toBeNull();
  });

  it('reports that it is still loading rather than implying empty history', () => {
    expect(historyNote(meta({ loading: true }), HOUR)).toBe('Loading history from the Pi…');
  });

  it('names the rollup resolution the Agent used', () => {
    expect(historyNote(meta({ rollup: '1m', resolutionS: 60 }), HOUR)).toBe('1-minute averages');
    expect(historyNote(meta({ rollup: '10m', resolutionS: 600 }), 6 * HOUR)).toBe(
      '10-minute averages',
    );
    expect(historyNote(meta({ rollup: '1h', resolutionS: 3600 }), 7 * DAY)).toBe('1-hour averages');
  });

  it('reports missing coverage as a share of the range', () => {
    // Half of a 24 h window had no Agent running.
    expect(historyNote(meta({ excludedMs: 12 * HOUR }), DAY)).toBe('no data for 50% of this range');
  });

  it('ignores a trivial gap so the note stays meaningful', () => {
    // A few seconds missing from an hour is the sampling cadence, not an outage.
    expect(historyNote(meta({ excludedMs: 20_000 }), HOUR)).toBeNull();
  });

  it('combines resolution and missing coverage', () => {
    const note = historyNote(meta({ rollup: '1h', resolutionS: 3600, excludedMs: 6 * HOUR }), DAY);
    expect(note).toBe('1-hour averages · no data for 25% of this range');
  });
});
