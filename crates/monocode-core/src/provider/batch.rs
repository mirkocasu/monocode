//! Events wait here between deliveries, so a consumer gets at most one batch
//! per tick however fast the provider streams.
use super::*;

const BATCH_BYTES: usize = 64 * 1024;
const TICK: Duration = Duration::from_millis(16);
/// How often a quiet turn looks at Stop, the controls and its own timers.
/// Neither Stop nor a control can wake a turn loop, so it checks them on this
/// beat rather than on every tick.
pub(super) const POLL: Duration = Duration::from_millis(50);

pub(super) struct Batch {
    events: Vec<Event>,
    bytes: usize,
    last: Instant,
}

impl Batch {
    pub(super) fn new() -> Self {
        Self {
            events: Vec::new(),
            bytes: 0,
            last: Instant::now(),
        }
    }

    /// Add an event from the provider stream. A tool snapshot replaces a
    /// queued snapshot of the same call where that one stands, so the call
    /// keeps its place in the batch.
    pub(super) fn push(&mut self, event: Event) {
        self.bytes += match &event {
            Event::Text(text) | Event::Reasoning(text) | Event::Status(text) => text.len(),
            Event::Tool(tool) => tool.input.len() + tool.output.len(),
            Event::Approval(approval) => approval.detail.len(),
            Event::Question(question) => question.items.iter().map(|q| q.prompt.len()).sum(),
            _ => 64,
        };
        let Event::Tool(tool) = event else {
            self.events.push(event);
            return;
        };
        let queued = self
            .events
            .iter_mut()
            .rev()
            .find_map(|queued| match queued {
                Event::Tool(old) if old.id == tool.id => Some(old),
                _ => None,
            });
        match queued {
            Some(old) => *old = tool,
            None => self.events.push(Event::Tool(tool)),
        }
    }

    /// Add the turn's own events (readiness, follow-ups, timers), which are
    /// never coalesced.
    pub(super) fn extend(&mut self, events: impl IntoIterator<Item = Event>) {
        self.events.extend(events);
    }

    pub(super) fn is_empty(&self) -> bool {
        self.events.is_empty()
    }

    pub(super) fn due(&self) -> bool {
        !self.events.is_empty() && (self.last.elapsed() >= TICK || self.bytes >= BATCH_BYTES)
    }

    pub(super) fn take(&mut self) -> Vec<Event> {
        self.bytes = 0;
        self.last = Instant::now();
        std::mem::take(&mut self.events)
    }

    /// How long the turn loop may wait for the provider before this batch is
    /// due or the next poll.
    pub(super) fn wait(&self) -> Duration {
        if self.events.is_empty() {
            POLL
        } else {
            (self.last + TICK)
                .saturating_duration_since(Instant::now())
                .min(POLL)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_burst_of_stream_events_is_delivered_in_one_or_two_batches() {
        let mut batch = Batch::new();
        let (mut delivered, mut deliveries) = (0, 0);
        for _ in 0..500 {
            batch.push(Event::Text("token ".into()));
            if batch.due() {
                delivered += batch.take().len();
                deliveries += 1;
            }
        }
        delivered += batch.take().len();
        deliveries += 1;
        assert_eq!(delivered, 500);
        assert!(deliveries <= 2, "{deliveries}");
    }
}
