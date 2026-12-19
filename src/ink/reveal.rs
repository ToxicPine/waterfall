//! A typewriter timeline covers a suffix of the card's immutable shaped lines.
//! Sampling is read-only so every output can paint the same instant independently.
use super::text::{LineReveal, ShapedLine};
use std::time::{Duration, Instant};

// About one shaped cluster per frame for short labels. Longer replies
// accelerate to fit the same two-second budget.
const CHARS_PER_SECOND: f64 = 40.0;
const MAX_REVEAL: Duration = Duration::from_secs(2);

#[derive(Clone, Copy, Debug)]
struct LineSchedule {
    start: Instant,
    end: Instant,
}

#[derive(Default)]
pub(super) struct Reveal {
    first_line: usize,
    schedule: Vec<LineSchedule>,
}

impl Reveal {
    pub(super) fn append(&mut self, lines: &[ShapedLine], from: usize, now: Instant) {
        // Turning animation back on must never hide already displayed text.
        if self.schedule.is_empty() {
            self.first_line = from;
        }
        let lines = &lines[self.first_line..];
        let from = from - self.first_line;

        self.schedule.resize(
            lines.len(),
            LineSchedule {
                start: now,
                end: now,
            },
        );
        // Keep lines that have already started revealing untouched so visible glyphs never jump back.
        let retime_from = self.schedule[..from].partition_point(|s| s.start < now);
        let mut cursor = if retime_from == 0 {
            now
        } else {
            self.schedule[retime_from - 1].end.max(now)
        };
        let pending_lines = &lines[retime_from..];
        let total_clusters: usize = pending_lines.iter().map(|line| line.clusters.len()).sum();
        if total_clusters <= 1 {
            for schedule in &mut self.schedule[retime_from..] {
                *schedule = LineSchedule {
                    start: cursor,
                    end: cursor,
                };
            }
            return;
        }
        let deadline = now + MAX_REVEAL;
        let budget = deadline.saturating_duration_since(cursor);
        let rate = if budget.is_zero() {
            f64::INFINITY
        } else {
            CHARS_PER_SECOND.max(total_clusters as f64 / budget.as_secs_f64())
        };
        for (line, schedule) in pending_lines.iter().zip(&mut self.schedule[retime_from..]) {
            let start = cursor;
            if !line.clusters.is_empty() && rate.is_finite() {
                cursor += Duration::from_secs_f64(line.clusters.len() as f64 / rate);
            }
            *schedule = LineSchedule { start, end: cursor };
        }
    }

    pub(super) fn end(&self, now: Instant) -> Option<Instant> {
        let end = self.schedule.last()?.end;
        (now < end).then_some(end)
    }

    pub(super) fn line(
        &self,
        index: usize,
        clusters: &[usize],
        now: Option<Instant>,
    ) -> LineReveal {
        let Some(now) = now else {
            return LineReveal::All;
        };
        let Some(&schedule) = index
            .checked_sub(self.first_line)
            .and_then(|i| self.schedule.get(i))
        else {
            return LineReveal::All;
        };
        if now >= schedule.end {
            return LineReveal::All;
        }
        if now < schedule.start {
            return LineReveal::None;
        }
        if clusters.is_empty() {
            return LineReveal::All;
        }
        let total = schedule
            .end
            .saturating_duration_since(schedule.start)
            .as_secs_f64();
        if total <= 0.0 {
            return LineReveal::All;
        }
        let elapsed = now.saturating_duration_since(schedule.start).as_secs_f64();
        let progress = (elapsed / total).clamp(0.0, 1.0);
        // Paint the first cluster with the card so it never flashes empty.
        let index = (progress * (clusters.len() - 1) as f64).floor() as usize;
        LineReveal::UpToStart(clusters[index])
    }
}
