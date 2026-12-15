//! What wakes a tray's worker: the poll timer, a daemon event, or a click.
//!
//! A click used to be queued on a plain channel that the worker drained only
//! after its select finished, so on a quiet desktop an "ask for more time"
//! could wait for the next 30-second poll. Both trays now select over the
//! click channel as well, through this one function, so a click wakes the
//! worker at once.

use std::future::Future;

use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender};
use tokio::time::Interval;

use crate::TrayAsk;

/// Clicks flow from the tray's UI thread (which cannot await) to the worker.
pub fn ask_channel() -> (UnboundedSender<TrayAsk>, UnboundedReceiver<TrayAsk>) {
    tokio::sync::mpsc::unbounded_channel()
}

/// What ended the wait.
#[derive(Debug)]
pub enum Wake<E> {
    /// The safety-net poll timer fired.
    Tick,
    /// The daemon event stream produced something (or closed or lagged).
    Event(E),
    /// The ward clicked an ask.
    Ask(TrayAsk),
}

/// Wait for the poll timer, the next daemon event or a click, whichever comes
/// first. All three are cancel-safe, so a losing branch loses nothing. A closed
/// click channel simply never wakes this branch again.
pub async fn next_wake<E, F>(
    tick: &mut Interval,
    event: F,
    asks: &mut UnboundedReceiver<TrayAsk>,
) -> Wake<E>
where
    F: Future<Output = E>,
{
    tokio::select! {
        _ = tick.tick() => Wake::Tick,
        ev = event => Wake::Event(ev),
        Some(ask) = asks.recv() => Wake::Ask(ask),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[tokio::test]
    async fn a_click_wakes_the_worker_without_the_timer_or_any_event() {
        // The first tick of an interval is immediate; consume it, as the loops
        // do, so only the 30 s cadence is left to (not) fire.
        let mut tick = tokio::time::interval(Duration::from_secs(30));
        tick.tick().await;
        let (tx, mut rx) = ask_channel();
        // A silent daemon: the event future never completes.
        let silent = std::future::pending::<()>();
        tx.send(TrayAsk::Device(15)).unwrap();
        let woke = tokio::time::timeout(
            Duration::from_secs(2),
            next_wake(&mut tick, silent, &mut rx),
        )
        .await
        .expect("a click must not wait for the poll timer");
        assert!(matches!(woke, Wake::Ask(TrayAsk::Device(15))), "{woke:?}");
    }

    #[tokio::test]
    async fn the_timer_still_wakes_a_worker_with_no_clicks() {
        let mut tick = tokio::time::interval(Duration::from_millis(20));
        tick.tick().await;
        let (_tx, mut rx) = ask_channel();
        let woke = next_wake(&mut tick, std::future::pending::<()>(), &mut rx).await;
        assert!(matches!(woke, Wake::Tick));
    }

    #[tokio::test]
    async fn a_closed_click_channel_does_not_spin_the_loop() {
        let mut tick = tokio::time::interval(Duration::from_millis(20));
        tick.tick().await;
        let (tx, mut rx) = ask_channel();
        drop(tx);
        let woke = next_wake(&mut tick, std::future::pending::<()>(), &mut rx).await;
        assert!(matches!(woke, Wake::Tick), "{woke:?}");
    }
}
