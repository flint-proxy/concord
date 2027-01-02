use std::any::Any;
use std::future::Future;
use std::io;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures_util::future::BoxFuture;
use tokio::sync::watch;

use crate::dial::{bounded, inherit};
use crate::idle::{IdlePool, IdleSet};
use crate::resets::{Resets, Ticket, overtaken};
use crate::sync::lock;
use crate::{DialCx, IdleConnections, Initiator, Tasks, shared};

type Outcome<T> = Option<Result<Arc<T>, Arc<io::Error>>>;

/// A node's one shared connection. A barred dial never reads or fills it.
/// Its users hold the `Arc`, and dropping the last one has to close it.
pub struct SessionSlot<T> {
    held: Arc<Mutex<Held<T>>>,
    dialing: tokio::sync::Mutex<()>,
}

struct Held<T> {
    resets: Resets,
    /// One at most.
    conn: IdleSet<T>,
    detached: Option<watch::Receiver<Outcome<T>>>,
}

impl<T> Default for SessionSlot<T> {
    fn default() -> Self {
        SessionSlot {
            held: Arc::new(Mutex::new(Held {
                resets: Resets::default(),
                conn: IdleSet::default(),
                detached: None,
            })),
            dialing: tokio::sync::Mutex::default(),
        }
    }
}

impl<T> Held<T> {
    fn usable(&self, usable: impl Fn(&T) -> bool) -> Option<Arc<T>> {
        self.conn.iter().find(|conn| usable(conn))
    }

    fn hold(&mut self, conn: &Arc<T>) -> Option<Arc<T>> {
        let replaced = self.take();
        self.conn.push(conn);
        replaced
    }

    fn take(&mut self) -> Option<Arc<T>> {
        self.conn.take().pop()
    }
}

/// Holds `conn` unless a reset ran since `ticket`, which hands it to `discard`.
fn adopt<T>(
    held: &Mutex<Held<T>>,
    ticket: &Ticket,
    conn: Arc<T>,
    discard: impl FnOnce(Arc<T>),
) -> io::Result<Arc<T>> {
    let replaced = {
        let mut held = lock(held);
        ticket.current().then(|| held.hold(&conn))
    };
    if replaced.is_none() {
        discard(conn);
        return Err(overtaken());
    }
    Ok(conn)
}

impl<T> SessionSlot<T> {
    pub fn get(&self, usable: impl Fn(&T) -> bool) -> Option<Arc<T>> {
        lock(&self.held).usable(usable)
    }

    pub fn ticket(&self) -> Ticket {
        lock(&self.held).resets.ticket()
    }

    /// The held connection if `usable` says it still is, or the one `establish` makes. One dial
    /// runs at a time, so the callers that wait for it take what it made, and a reset ends it.
    pub async fn offer<F>(
        &self,
        cx: &DialCx<'_>,
        usable: impl Fn(&T) -> bool,
        establish: F,
        discard: impl FnOnce(Arc<T>),
    ) -> io::Result<Arc<T>>
    where
        F: AsyncFnOnce(&DialCx<'_>) -> io::Result<Arc<T>>,
    {
        self.offer_unless(cx.barred().is_some(), usable, establish(cx), discard)
            .await
    }

    pub async fn offer_unless(
        &self,
        barred: bool,
        usable: impl Fn(&T) -> bool,
        establish: impl Future<Output = io::Result<Arc<T>>>,
        discard: impl FnOnce(Arc<T>),
    ) -> io::Result<Arc<T>> {
        if barred {
            return establish.await;
        }
        if let Some(conn) = self.get(&usable) {
            return Ok(conn);
        }
        let _turn = self.dialing.lock().await;
        let (ticket, unusable) = {
            let mut held = lock(&self.held);
            if let Some(conn) = held.usable(&usable) {
                return Ok(conn);
            }
            // Emptied before the dial: a pool resets a slot that holds a dead connection, which
            // would end the dial.
            (held.resets.ticket(), held.take())
        };
        drop(unusable);
        let conn = ticket.dial(establish).await?;
        adopt(&self.held, &ticket, conn, discard)
    }

    /// Like `offer`, but the dial runs on `tasks` under `limit`, so a caller that stops waiting
    /// leaves it running for the next, as sing-quic's offer does.
    pub async fn offer_detached(
        &self,
        cx: &DialCx<'_>,
        tasks: &Tasks,
        limit: Duration,
        usable: impl Fn(&T) -> bool,
        establish: impl for<'a> FnOnce(&'a DialCx<'a>) -> BoxFuture<'a, io::Result<Arc<T>>>
        + Send
        + 'static,
        discard: impl FnOnce(Arc<T>) + Send + 'static,
    ) -> io::Result<Arc<T>>
    where
        T: Send + Sync + 'static,
    {
        if cx.barred().is_some() {
            let limit = cx.remaining().map_or(limit, |left| limit.min(left));
            return bounded(Some(limit), establish(cx)).await;
        }
        let env = cx.env.clone();
        let dial = async move {
            let cx = DialCx::new(&env, Initiator::Proxy, None);
            bounded(Some(limit), establish(&cx)).await
        };
        bounded(
            cx.remaining(),
            self.join(tasks, false, usable, |_| Box::pin(dial), discard),
        )
        .await
    }

    /// Like `offer_detached`, for a `dial` that limits itself. A reset fails only the caller that
    /// began the dial, and the others dial again on the new network.
    pub async fn offer_shared(
        &self,
        tasks: &Tasks,
        usable: impl Fn(&T) -> bool,
        dial: impl FnOnce(Ticket) -> BoxFuture<'static, io::Result<Arc<T>>>,
        discard: impl FnOnce(Arc<T>) + Send + 'static,
    ) -> io::Result<Arc<T>>
    where
        T: Send + Sync + 'static,
    {
        self.join(tasks, true, usable, dial, discard).await
    }

    async fn join(
        &self,
        tasks: &Tasks,
        redial: bool,
        usable: impl Fn(&T) -> bool,
        dial: impl FnOnce(Ticket) -> BoxFuture<'static, io::Result<Arc<T>>>,
        discard: impl FnOnce(Arc<T>) + Send + 'static,
    ) -> io::Result<Arc<T>>
    where
        T: Send + Sync + 'static,
    {
        let mut own = Some((dial, discard));
        loop {
            let (mut running, joined, unusable) = {
                let mut held = lock(&self.held);
                if let Some(conn) = held.usable(&usable) {
                    return Ok(conn);
                }
                let running = held.detached.clone();
                match running.filter(|running| running.has_changed().is_ok()) {
                    Some(running) => (running, Some(held.resets.ticket()), None),
                    None => {
                        let Some((dial, discard)) = own.take() else {
                            return Err(overtaken());
                        };
                        // As in `offer_unless`.
                        let unusable = held.take();
                        let dial = dial(held.resets.ticket());
                        let running = self.start(&mut held, tasks, dial, discard);
                        (running, None, unusable)
                    }
                }
            };
            drop(unusable);
            let settled = running.wait_for(Option::is_some).await;
            let made = match settled.ok().and_then(|settled| settled.clone()) {
                Some(made) => made.map_err(|err| shared(&err)),
                None => Err(io::Error::other("the shared dial was dropped")),
            };
            if !redial || joined.is_none_or(|ticket| ticket.current()) {
                return made;
            }
        }
    }

    fn start(
        &self,
        held: &mut Held<T>,
        tasks: &Tasks,
        dial: BoxFuture<'static, io::Result<Arc<T>>>,
        discard: impl FnOnce(Arc<T>) + Send + 'static,
    ) -> watch::Receiver<Outcome<T>>
    where
        T: Send + Sync + 'static,
    {
        let (done, running) = watch::channel(None);
        held.detached = Some(running.clone());
        // Weak, so that the dial ends with the slot, whose ticket is then no longer good.
        let (slot, ticket) = (Arc::downgrade(&self.held), held.resets.ticket());
        drop(tasks.spawn(inherit(async move {
            let made = ticket.dial(dial).await;
            let made = match slot.upgrade() {
                Some(slot) => {
                    let made = made.and_then(|conn| adopt(&slot, &ticket, conn, discard));
                    let mut held = lock(&slot);
                    if ticket.current() {
                        held.detached = None;
                    }
                    made
                }
                None => {
                    made.map(discard).ok();
                    Err(overtaken())
                }
            };
            done.send_replace(Some(made.map_err(Arc::new)));
        })));
        running
    }

    pub fn reset(&self) -> Option<Arc<T>> {
        let mut held = lock(&self.held);
        held.resets.bump();
        held.detached = None;
        held.take()
    }

    pub fn forget(&self, conn: &Arc<T>) {
        let forgotten = lock(&self.held)
            .conn
            .retain(|held| !Arc::ptr_eq(held, conn));
        drop(forgotten);
    }
}

impl<T: Send + Sync + 'static> IdleConnections for SessionSlot<T> {
    fn keep(&self, keep: bool) {
        self.held.keep(keep);
    }

    fn hold(&self) -> Option<Arc<dyn Any + Send + Sync>> {
        self.held.hold()
    }
}

impl<T: Send + Sync + 'static> IdlePool for Held<T> {
    type Conn = T;

    fn idle(&mut self) -> &mut IdleSet<T> {
        &mut self.conn
    }
}

#[cfg(test)]
#[path = "session_slot_tests.rs"]
mod tests;
