//! When the widgets of a dashboard run: a bounded queue, a cap on how many run at once, a generation per widget so an answer
//! that was overtaken is dropped, and the refresh clock. Pure (the caller owns the tasks, the cancel flags and the time).
//!
//! * A run is requested for a widget ([`Scheduler::request`]); asking again while it waits changes nothing, asking while it runs
//!   supersedes it (the caller cancels the old run; its answer is stale when it ends).
//! * [`Scheduler::start_ready`] hands out the runs that may start now: never more than [`MAX_CONCURRENT`] at once, counting the
//!   superseded ones that have not ended yet.
//! * [`Scheduler::finished`] says whether the answer is still the one wanted.
//! * [`Scheduler::due`] lists the widgets whose own interval has passed; it lists none while the dashboard is not visible.

use std::collections::{HashMap, HashSet, VecDeque};

/// Widgets that run at once.
pub const MAX_CONCURRENT: usize = 4;

/// What the scheduler knows of one widget.
#[derive(Debug, Default)]
struct Slot {
    /// The newest run wanted; an older one that ends later is stale.
    generation: u64,
    /// When the newest run was requested (seconds on the caller's clock).
    requested_at: f64,
}

#[derive(Debug)]
pub struct Scheduler {
    cap: usize,
    slots: HashMap<String, Slot>,
    queue: VecDeque<String>,
    /// `(widget, generation)` of every run that has started and not ended, superseded ones included.
    running: HashSet<(String, u64)>,
}

impl Default for Scheduler {
    fn default() -> Self {
        Self::new(MAX_CONCURRENT)
    }
}

/// What asking for a run did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Requested {
    /// It waits in the queue (it was already there, or it was added).
    Queued,
    /// A run of the widget was in flight: the caller cancels it; a new one is queued.
    Superseded,
}

impl Scheduler {
    pub fn new(cap: usize) -> Self {
        Self { cap: cap.max(1), slots: HashMap::new(), queue: VecDeque::new(), running: HashSet::new() }
    }

    /// Asks for a run of `widget` as of `now`.
    pub fn request(&mut self, widget: &str, now: f64) -> Requested {
        let slot = self.slots.entry(widget.to_owned()).or_default();
        let queued = self.queue.iter().any(|queued| queued == widget);
        let in_flight = self.running.iter().any(|(running, generation)| running == widget && *generation == slot.generation);
        if queued {
            // Still waiting: the run that will start is the newest request already.
            slot.requested_at = now;
            return Requested::Queued;
        }
        slot.generation += 1;
        slot.requested_at = now;
        self.queue.push_back(widget.to_owned());
        if in_flight {
            Requested::Superseded
        } else {
            Requested::Queued
        }
    }

    /// The runs that may start now, oldest request first: `(widget, generation)`.
    pub fn start_ready(&mut self) -> Vec<(String, u64)> {
        let mut started = Vec::new();
        while self.running.len() < self.cap {
            let Some(widget) = self.queue.pop_front() else { break };
            // A widget removed while it waited has no slot.
            let Some(slot) = self.slots.get(&widget) else { continue };
            self.running.insert((widget.clone(), slot.generation));
            started.push((widget, slot.generation));
        }
        started
    }

    /// A run ended. `true` when it is the newest one wanted: its answer is shown; `false` when it was superseded or the widget is
    /// gone: its answer is dropped.
    pub fn finished(&mut self, widget: &str, generation: u64) -> bool {
        self.running.remove(&(widget.to_owned(), generation));
        self.slots.get(widget).is_some_and(|slot| slot.generation == generation)
    }

    /// The widget was removed: nothing of it is shown, queued or started again.
    pub fn forget(&mut self, widget: &str) {
        self.slots.remove(widget);
        self.queue.retain(|queued| queued != widget);
    }

    /// Stops what waits and makes every run in flight stale (the dashboard is closing, or its connection went). Returns the runs
    /// that were in flight, for the caller to cancel.
    pub fn stop_all(&mut self) -> Vec<(String, u64)> {
        self.queue.clear();
        for slot in self.slots.values_mut() {
            slot.generation += 1;
        }
        self.running.iter().cloned().collect()
    }

    /// Runs in flight or waiting.
    #[cfg(test)]
    pub fn busy(&self) -> usize {
        self.running.len() + self.queue.len()
    }

    #[cfg(test)]
    pub fn running(&self) -> usize {
        self.running.len()
    }

    #[cfg(test)]
    pub fn waiting(&self) -> usize {
        self.queue.len()
    }

    /// The widgets whose interval has passed at `now`. `intervals` is `(widget, seconds)` for each widget that reloads on its own.
    /// Nothing is due while `visible` is false (the tab is not shown, or the app is in the background); a widget that is waiting
    /// or running is not due again.
    pub fn due<'a>(&self, now: f64, visible: bool, intervals: impl IntoIterator<Item = (&'a str, u64)>) -> Vec<String> {
        if !visible {
            return Vec::new();
        }
        intervals
            .into_iter()
            .filter(|(widget, seconds)| {
                let Some(slot) = self.slots.get(*widget) else { return true };
                let waiting = self.queue.iter().any(|queued| queued == widget);
                let running = self.running.iter().any(|(running, generation)| running == widget && *generation == slot.generation);
                !waiting && !running && now - slot.requested_at >= *seconds as f64
            })
            .map(|(widget, _)| widget.to_owned())
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ids(started: &[(String, u64)]) -> Vec<&str> {
        started.iter().map(|(widget, _)| widget.as_str()).collect()
    }

    #[test]
    fn no_more_than_the_cap_runs_at_once_and_the_rest_start_as_runs_end() {
        let mut scheduler = Scheduler::default();
        for index in 0..12 {
            assert_eq!(scheduler.request(&format!("w{index}"), 0.0), Requested::Queued);
        }
        let first = scheduler.start_ready();
        assert_eq!(ids(&first), ["w0", "w1", "w2", "w3"]);
        assert!(scheduler.start_ready().is_empty(), "the cap is full");
        assert_eq!((scheduler.running(), scheduler.waiting()), (4, 8));
        assert!(scheduler.finished("w1", first[1].1));
        assert_eq!(ids(&scheduler.start_ready()), ["w4"]);
        for (widget, generation) in &first {
            scheduler.finished(widget, *generation);
        }
        assert_eq!(ids(&scheduler.start_ready()), ["w5", "w6", "w7"]);
        assert!(scheduler.running() <= MAX_CONCURRENT);
    }

    #[test]
    fn asking_again_while_it_waits_changes_nothing_and_while_it_runs_supersedes_the_run() {
        let mut scheduler = Scheduler::default();
        assert_eq!(scheduler.request("a", 0.0), Requested::Queued);
        assert_eq!(scheduler.request("a", 1.0), Requested::Queued);
        let started = scheduler.start_ready();
        assert_eq!(started, [("a".to_owned(), 1)]);
        // It runs: the new request supersedes it.
        assert_eq!(scheduler.request("a", 2.0), Requested::Superseded);
        // The old run still holds a place until it ends.
        let again = scheduler.start_ready();
        assert_eq!(again, [("a".to_owned(), 2)]);
        assert_eq!(scheduler.running(), 2);
        // The old answer arrives late: stale, dropped. The new one is current.
        assert!(!scheduler.finished("a", 1));
        assert!(scheduler.finished("a", 2));
        assert_eq!(scheduler.busy(), 0);
    }

    #[test]
    fn a_stale_answer_is_dropped_even_when_it_arrives_after_the_newer_one() {
        let mut scheduler = Scheduler::default();
        scheduler.request("a", 0.0);
        scheduler.start_ready();
        scheduler.request("a", 1.0);
        scheduler.start_ready();
        assert!(scheduler.finished("a", 2));
        assert!(!scheduler.finished("a", 1));
    }

    #[test]
    fn a_removed_widget_is_not_started_and_its_answer_is_dropped() {
        let mut scheduler = Scheduler::default();
        scheduler.request("a", 0.0);
        scheduler.request("b", 0.0);
        scheduler.forget("a");
        assert_eq!(ids(&scheduler.start_ready()), ["b"]);
        scheduler.request("c", 0.0);
        let started = scheduler.start_ready();
        scheduler.forget("c");
        assert!(!scheduler.finished("c", started[0].1));
    }

    #[test]
    fn stopping_all_cancels_what_runs_and_makes_its_answers_stale() {
        let mut scheduler = Scheduler::default();
        for widget in ["a", "b", "c", "d", "e"] {
            scheduler.request(widget, 0.0);
        }
        let started = scheduler.start_ready();
        let mut stopped = scheduler.stop_all();
        stopped.sort();
        assert_eq!(stopped.len(), 4);
        assert_eq!(scheduler.waiting(), 0);
        for (widget, generation) in started {
            assert!(!scheduler.finished(&widget, generation));
        }
        assert_eq!(scheduler.busy(), 0);
    }

    #[test]
    fn a_widget_is_due_when_its_interval_has_passed_and_nothing_is_due_while_hidden() {
        let mut scheduler = Scheduler::default();
        scheduler.request("fast", 0.0);
        scheduler.request("slow", 0.0);
        scheduler.start_ready();
        scheduler.finished("fast", 1);
        scheduler.finished("slow", 1);
        let intervals = [("fast", 30), ("slow", 300), ("new", 30)];
        // A widget that never ran is due at once; one that ran is due after its interval.
        assert_eq!(scheduler.due(10.0, true, intervals), ["new"]);
        assert_eq!(scheduler.due(30.0, true, intervals), ["fast", "new"]);
        assert_eq!(scheduler.due(300.0, true, intervals), ["fast", "slow", "new"]);
        // Hidden or in the background: nothing runs, however overdue.
        assert!(scheduler.due(10_000.0, false, intervals).is_empty());
        // Back on screen: what is overdue runs once.
        assert_eq!(scheduler.due(10_000.0, true, intervals), ["fast", "slow", "new"]);
    }

    #[test]
    fn a_widget_that_waits_or_runs_is_not_due_again() {
        let mut scheduler = Scheduler::default();
        scheduler.request("a", 0.0);
        assert!(scheduler.due(100.0, true, [("a", 30)]).is_empty(), "it waits");
        scheduler.start_ready();
        assert!(scheduler.due(100.0, true, [("a", 30)]).is_empty(), "it runs");
        scheduler.finished("a", 1);
        assert_eq!(scheduler.due(100.0, true, [("a", 30)]), ["a"]);
    }
}
