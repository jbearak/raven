//! One batch of watched-file work at a time.
//!
//! A `workspace/didChangeWatchedFiles` batch reads the changed files, settles
//! them against the whole workspace and commits under one compare-and-swap.
//! Two batches at once make each other stale, and recording a new event makes
//! any batch in flight stale. So a burst of notifications, each with a batch
//! of its own, costs the square of its length, and a steady trickle can keep
//! every batch from committing.
//!
//! [`WatchedLane`] prevents both. A batch holds the lane's one
//! [`WatchedTurn`]. While it does, a notification's events are only buffered,
//! unprocessed: nothing they would touch changes under the batch. When the
//! turn is free, one [`WatchedDrainer`] takes everything buffered and handles
//! it as if the client had sent one notification. A burst therefore costs the
//! batch in flight plus one more.
//!
//! The buffer holds raw events, not work derived from them. Work derived on
//! arrival would describe the graph as it was before the batch in flight.
//!
//! Turns are granted in order, so a delayed retry, or a handler that has to do
//! its own work, waits for the batches ahead of it and no longer. The owner of
//! a turn never waits for the LSP dispatch loop, which may itself be waiting
//! for a turn.

use std::collections::HashMap;
use std::sync::Arc;

use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use tower_lsp::lsp_types::{FileChangeType, FileEvent, Url};

pub(crate) struct WatchedLane {
    turn: Arc<Semaphore>,
    buffer: parking_lot::Mutex<Buffer>,
}

#[derive(Default)]
struct Buffer {
    /// At most one event per file, in order of first arrival.
    events: Vec<FileEvent>,
    positions: HashMap<Url, usize>,
    /// A [`WatchedDrainer`] exists and will look at `events` again.
    draining: bool,
}

impl Buffer {
    /// Add an event. The type of an earlier event for the same file is
    /// replaced: the batch reads the file from disk whichever it was. But a new
    /// file that is written again at once stays new, because scripts can be
    /// waiting for it.
    fn push(&mut self, event: FileEvent) {
        if let Some(&position) = self.positions.get(&event.uri) {
            let known = &mut self.events[position];
            if known.typ != FileChangeType::CREATED || event.typ != FileChangeType::CHANGED {
                *known = event;
            }
        } else {
            self.positions.insert(event.uri.clone(), self.events.len());
            self.events.push(event);
        }
    }

    fn take(&mut self) -> Vec<FileEvent> {
        self.positions.clear();
        std::mem::take(&mut self.events)
    }

    fn retain(&mut self, keep: impl Fn(&Url) -> bool) {
        for event in self.take() {
            if keep(&event.uri) {
                self.push(event);
            }
        }
    }
}

/// The right to run watched-file work. Dropping it lets the next owner in.
pub(crate) struct WatchedTurn {
    lane: Arc<WatchedLane>,
    _permit: OwnedSemaphorePermit,
}

impl WatchedTurn {
    /// End the turn and name the drainer for what arrived during it, if
    /// anything did and none is waiting already.
    pub(crate) fn finish(self) -> Option<WatchedDrainer> {
        let lane = Arc::clone(&self.lane);
        drop(self);
        lane.start_draining()
    }
}

impl Default for WatchedLane {
    fn default() -> Self {
        Self {
            turn: Arc::new(Semaphore::new(1)),
            buffer: parking_lot::Mutex::default(),
        }
    }
}

impl WatchedLane {
    /// Take the turn if nobody has it or waits for it.
    pub(crate) fn try_turn(self: &Arc<Self>) -> Option<WatchedTurn> {
        let permit = Arc::clone(&self.turn).try_acquire_owned().ok()?;
        Some(WatchedTurn {
            lane: Arc::clone(self),
            _permit: permit,
        })
    }

    /// Wait for a turn.
    pub(crate) async fn turn(self: &Arc<Self>) -> WatchedTurn {
        let permit = Arc::clone(&self.turn)
            .acquire_owned()
            .await
            .expect("the watched lane is never closed");
        WatchedTurn {
            lane: Arc::clone(self),
            _permit: permit,
        }
    }

    /// Whether some batch has the turn, so events that arrive are buffered
    /// for the next one.
    pub(crate) fn is_taken(&self) -> bool {
        self.turn.available_permits() == 0
    }

    /// Buffer newly arrived events. Call [`Self::start_draining`] afterwards.
    pub(crate) fn hold(&self, events: impl IntoIterator<Item = FileEvent>) {
        let mut buffer = self.buffer.lock();
        for event in events {
            buffer.push(event);
        }
    }

    /// Buffer again the events of files a batch gave up on. They are older
    /// than anything buffered since, so a buffered event for the same file
    /// wins.
    pub(crate) fn put_back(&self, events: impl IntoIterator<Item = FileEvent>) {
        let mut buffer = self.buffer.lock();
        let newer = buffer.take();
        for event in events.into_iter().chain(newer) {
            buffer.push(event);
        }
    }

    /// Forget the buffered events of other files, whose workspace folder is gone.
    pub(crate) fn retain(&self, keep: impl Fn(&Url) -> bool) {
        self.buffer.lock().retain(keep);
    }

    /// Everything buffered, for an owner that handles it with its own events.
    pub(crate) fn take(&self) -> Vec<FileEvent> {
        self.buffer.lock().take()
    }

    /// Whether nothing runs, waits or is buffered.
    #[cfg(test)]
    pub(crate) fn is_idle(&self) -> bool {
        let buffer = self.buffer.lock();
        !self.is_taken() && !buffer.draining && buffer.events.is_empty()
    }

    /// The duty to handle what is buffered, if anything is and nobody has it.
    pub(crate) fn start_draining(self: &Arc<Self>) -> Option<WatchedDrainer> {
        let mut buffer = self.buffer.lock();
        if buffer.draining || buffer.events.is_empty() {
            return None;
        }
        buffer.draining = true;
        Some(WatchedDrainer {
            lane: Arc::clone(self),
            on_duty: true,
        })
    }
}

/// The one task that handles buffered events. Dropping it, also by a panic or
/// at shutdown, lets [`WatchedLane::start_draining`] name another.
pub(crate) struct WatchedDrainer {
    lane: Arc<WatchedLane>,
    /// Cleared once [`Self::next`] ends the duty, so that a late drop does not
    /// end a successor's.
    on_duty: bool,
}

impl WatchedDrainer {
    pub(crate) fn lane(&self) -> &Arc<WatchedLane> {
        &self.lane
    }

    /// The next batch of events, or `None` when there are none, which also
    /// ends the duty. Both happen under the lock that adds events, so an
    /// event is either in this batch or finds no drainer and starts one.
    pub(crate) fn next(&mut self) -> Option<Vec<FileEvent>> {
        let mut buffer = self.lane.buffer.lock();
        if buffer.events.is_empty() {
            buffer.draining = false;
            self.on_duty = false;
            return None;
        }
        Some(buffer.take())
    }
}

impl Drop for WatchedDrainer {
    fn drop(&mut self) {
        if self.on_duty {
            self.lane.buffer.lock().draining = false;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tower_lsp::lsp_types::FileChangeType;

    fn event(name: &str, typ: FileChangeType) -> FileEvent {
        FileEvent {
            uri: Url::parse(&format!("file:///w/{name}")).unwrap(),
            typ,
        }
    }

    fn names(events: &[FileEvent]) -> Vec<(&str, FileChangeType)> {
        events
            .iter()
            .map(|event| (event.uri.path().strip_prefix("/w/").unwrap(), event.typ))
            .collect()
    }

    #[test]
    fn the_buffer_keeps_the_last_event_of_each_file() {
        let lane = WatchedLane::default();
        lane.hold([
            event("a.R", FileChangeType::CREATED),
            event("b.R", FileChangeType::CHANGED),
        ]);
        lane.hold([event("a.R", FileChangeType::DELETED)]);
        assert_eq!(
            names(&lane.take()),
            [
                ("a.R", FileChangeType::DELETED),
                ("b.R", FileChangeType::CHANGED)
            ]
        );
        assert!(lane.take().is_empty());
    }

    #[test]
    fn an_event_put_back_does_not_replace_a_newer_one() {
        let lane = WatchedLane::default();
        lane.hold([event("a.R", FileChangeType::DELETED)]);
        lane.put_back([
            event("a.R", FileChangeType::CHANGED),
            event("b.R", FileChangeType::CHANGED),
        ]);
        assert_eq!(
            names(&lane.take()),
            [
                ("a.R", FileChangeType::DELETED),
                ("b.R", FileChangeType::CHANGED)
            ]
        );
    }

    /// Every event is seen by exactly one drainer, whenever it arrives.
    #[test]
    fn a_held_event_is_drained_or_starts_a_drainer() {
        let lane = Arc::new(WatchedLane::default());
        assert!(lane.start_draining().is_none(), "nothing to drain");
        lane.hold([event("a.R", FileChangeType::CHANGED)]);
        let mut first = lane.start_draining().expect("the first event");
        lane.hold([event("b.R", FileChangeType::CHANGED)]);
        assert!(lane.start_draining().is_none(), "one drainer is enough");
        assert_eq!(first.next().unwrap().len(), 2);
        lane.hold([event("c.R", FileChangeType::CHANGED)]);
        assert_eq!(first.next().unwrap().len(), 1);
        assert!(first.next().is_none(), "the duty ends with the buffer");

        lane.hold([event("d.R", FileChangeType::CHANGED)]);
        let second = lane.start_draining().expect("nobody drains any more");
        drop(first);
        assert!(
            lane.start_draining().is_none(),
            "a finished drainer's drop must not end its successor's duty"
        );
        drop(second);
        let mut third = lane
            .start_draining()
            .expect("a drainer that stopped early leaves its events");
        assert_eq!(third.next().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn a_finished_turn_goes_to_the_next_in_line() {
        let lane = Arc::new(WatchedLane::default());
        let turn = lane.try_turn().expect("free");
        assert!(lane.is_taken() && lane.try_turn().is_none());
        let mut waiter = Box::pin(lane.turn());
        assert!(futures_util::poll!(&mut waiter).is_pending());
        assert!(turn.finish().is_none(), "nothing arrived during the turn");
        assert!(
            lane.try_turn().is_none(),
            "a turn someone waits for is not free"
        );
        let turn = waiter.await;
        lane.hold([event("a.R", FileChangeType::CHANGED)]);
        assert!(turn.finish().is_some(), "an event arrived during the turn");
        assert!(lane.try_turn().is_some());
    }
}
