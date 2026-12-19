//! Plan a card's reveal once. Each output can sample it independently and
//! sleep until the next visible change, even if it missed several steps.
use super::text::ShapedLine;
use std::time::{Duration, Instant};

const STEP: Duration = Duration::from_millis(80);
const MAX_REVEAL: Duration = Duration::from_secs(2);

#[derive(Clone, Copy)]
pub(super) struct Cut {
    pub line: usize,
    pub end: usize,
}

#[derive(Default)]
pub(super) struct Reveal {
    steps: Vec<(Instant, Cut)>,
}

impl Reveal {
    pub(super) fn append(&mut self, lines: &mut [ShapedLine], from: usize, now: Instant) {
        // Keep the current step and any queued text when a reply is stacked.
        // Completed lines need no timeline once another reply arrives.
        if self.next(now).is_none() {
            self.steps.clear();
        }
        let deadline = now + MAX_REVEAL;
        let start = self
            .steps
            .last()
            .map_or(now, |(at, _)| (*at + STEP).min(deadline));
        let slots = 1 + ((deadline - start).as_millis() / STEP.as_millis()) as usize;
        let count: usize = lines[from..].iter().map(|line| line.chunk_ends.len()).sum();
        let chunks = lines
            .iter_mut()
            .enumerate()
            .skip(from)
            .flat_map(|(line, shaped)| {
                std::mem::take(&mut shaped.chunk_ends)
                    .into_iter()
                    .map(move |end| Cut { line, end })
            });
        // Distribute long replies across the available frames. Retain only
        // each frame's final cut, so the renderer never wakes for a partial batch.
        let frames = count.min(slots);
        for (i, cut) in chunks.enumerate() {
            let frame = i * frames / count;
            let at = start + STEP * frame as u32;
            if let Some((last, previous)) = self.steps.last_mut()
                && *last == at
            {
                *previous = cut;
            } else {
                self.steps.push((at, cut));
            }
        }
    }

    pub(super) fn next(&self, now: Instant) -> Option<Instant> {
        let shown = self.steps.partition_point(|(at, _)| *at <= now);
        self.steps.get(shown).map(|(at, _)| *at)
    }

    pub(super) fn visible(&self, now: Instant) -> Option<Cut> {
        let shown = self.steps.partition_point(|(at, _)| *at <= now);
        if shown == self.steps.len() {
            return None;
        }
        Some(self.steps[shown.saturating_sub(1)].1)
    }
}
