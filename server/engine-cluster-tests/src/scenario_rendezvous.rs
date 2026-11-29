use std::time::Duration;
use tokio::{sync::watch, time::timeout};

/// Hold two distinct operations at a checkpoint until both have arrived.
#[derive(Debug)]
pub(super) struct Rendezvous {
    progress: watch::Sender<Progress>,
}

#[derive(Clone, Copy, Debug)]
enum Progress {
    WaitingForFirst,
    OneWaiting(usize),
    Released,
    TimedOut,
}

impl Rendezvous {
    pub(super) fn new() -> Self {
        Self {
            progress: watch::channel(Progress::WaitingForFirst).0,
        }
    }

    pub(super) fn released(&self) -> bool {
        matches!(*self.progress.borrow(), Progress::Released)
    }

    pub(super) async fn arrive(&self, participant: usize, deadline: Duration) -> bool {
        let mut progress = self.progress.subscribe();
        self.progress.send_if_modified(|progress| {
            *progress = match *progress {
                Progress::WaitingForFirst => Progress::OneWaiting(participant),
                Progress::OneWaiting(other) if other != participant => Progress::Released,
                _ => return false,
            };
            true
        });

        let wait =
            progress.wait_for(|state| matches!(state, Progress::Released | Progress::TimedOut));
        if timeout(deadline, wait).await.is_err() {
            // A late arrival must fail too, even if the first waiter has exited.
            self.progress.send_if_modified(|progress| {
                if matches!(progress, Progress::OneWaiting(_)) {
                    *progress = Progress::TimedOut;
                    true
                } else {
                    false
                }
            });
        }
        self.released()
    }
}
