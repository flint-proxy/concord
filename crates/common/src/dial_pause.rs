use std::io;
use std::sync::Arc;
use std::time::Duration;

use futures_util::future::BoxFuture;
use tokio::sync::watch;
use tokio::time::{Instant, sleep_until};

use crate::CoreError;

const MIN_PAUSE: Duration = Duration::from_millis(10);
const MAX_PAUSE: Duration = Duration::from_secs(1);

type Dial<T> = Arc<dyn Fn() -> BoxFuture<'static, io::Result<T>> + Send + Sync>;

/// A node's pause between dials its server turns away. Callers wait for its end and do not fail.
#[derive(Default)]
pub struct DialPause(watch::Sender<State>);

#[derive(Default)]
struct State {
    /// Counts the resets: a dial begun before one says nothing of the network after it.
    network: u64,
    refused: Option<Refused>,
}

struct Refused {
    at: Instant,
    pause: Duration,
}

impl DialPause {
    async fn dial<T>(&self, dial: impl Future<Output = io::Result<T>>) -> io::Result<T> {
        let network = self.wait().await;
        let began = Instant::now();
        let made = dial.await;
        self.0.send_if_modified(|state| {
            if state.network != network {
                return false;
            }
            match &made {
                Ok(_) => state.refused.take().is_some(),
                Err(err) => turned_away(err) && state.refuse(began),
            }
        });
        made
    }

    pub fn paced<T: 'static>(self: &Arc<Self>, dial: Dial<T>) -> Dial<T> {
        let pause = self.clone();
        Arc::new(move || {
            let (pause, dial) = (pause.clone(), dial.clone());
            Box::pin(async move { pause.dial(async { dial().await }).await })
        })
    }

    pub fn reset(&self) {
        self.0.send_modify(|state| {
            state.network += 1;
            state.refused = None;
        });
    }

    async fn wait(&self) -> u64 {
        let mut changes = self.0.subscribe();
        let mut latest = None;
        loop {
            let (network, until) = {
                let state = changes.borrow_and_update();
                let refused = state.refused.as_ref();
                (state.network, refused.map(|last| last.at + last.pause))
            };
            // The next refusal must not hold one that has waited already.
            let until = until.map(|until| *latest.get_or_insert(until));
            let Some(until) = until.filter(|until| *until > Instant::now()) else {
                return network;
            };
            tokio::select! {
                () = sleep_until(until) => {}
                _ = changes.changed() => {}
            }
        }
    }
}

impl State {
    /// Dials under way together count once.
    fn refuse(&mut self, began: Instant) -> bool {
        let pause = match &self.refused {
            Some(last) if began < last.at => return false,
            Some(last) if began <= last.at + last.pause + MAX_PAUSE => {
                (last.pause * 2).min(MAX_PAUSE)
            }
            _ => MIN_PAUSE,
        };
        let at = Instant::now();
        self.refused = Some(Refused { at, pause });
        true
    }
}

/// A silent server has taken a whole dial timeout already.
fn turned_away(err: &io::Error) -> bool {
    let closed = matches!(
        err.kind(),
        io::ErrorKind::ConnectionRefused
            | io::ErrorKind::ConnectionReset
            | io::ErrorKind::UnexpectedEof
    );
    closed && CoreError::find(err).is_none()
}

#[cfg(test)]
#[path = "dial_pause_tests.rs"]
mod tests;
