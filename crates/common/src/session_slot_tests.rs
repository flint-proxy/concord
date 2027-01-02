use std::net::{IpAddr, SocketAddr};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use async_trait::async_trait;
use tokio::net::{TcpStream, UdpSocket};

use super::*;
use crate::mesh::TAILSCALE;
use crate::{
    Address, BoxStream, DialEnv, HostResolver, IpVersion, LookupIps, NodeDialer, NullSink,
    PacketSession, SockOpts, SocketFactory,
};

/// An environment the slot passes on and never dials with.
struct Nowhere;

#[async_trait]
impl SocketFactory for Nowhere {
    async fn connect_tcp(&self, _: SocketAddr, _: &SockOpts) -> io::Result<TcpStream> {
        Err(io::ErrorKind::Unsupported.into())
    }

    fn bind_udp(&self, _: IpAddr, _: &SockOpts) -> io::Result<UdpSocket> {
        Err(io::ErrorKind::Unsupported.into())
    }
}

#[async_trait]
impl HostResolver for Nowhere {
    async fn lookup(&self, _: &str, _: IpVersion, _: Initiator) -> io::Result<LookupIps> {
        Err(io::ErrorKind::Unsupported.into())
    }
}

#[async_trait]
impl NodeDialer for Nowhere {
    async fn dial_via(&self, _: &str, _: &DialCx<'_>, _: &Address) -> io::Result<BoxStream> {
        Err(io::ErrorKind::Unsupported.into())
    }

    async fn associate_via(
        &self,
        _: &str,
        _: &DialCx<'_>,
        _: &Address,
    ) -> io::Result<Arc<dyn PacketSession>> {
        Err(io::ErrorKind::Unsupported.into())
    }
}

fn env() -> DialEnv {
    DialEnv {
        sockets: Arc::new(Nowhere),
        resolver: Arc::new(Nowhere),
        nodes: Arc::new(Nowhere),
        events: Arc::new(NullSink),
        sock_opts: SockOpts::default(),
        tcp_concurrent: false,
        ipv6: true,
        mesh: None,
    }
}

const LIMIT: Duration = Duration::from_secs(5);

async fn hold(slot: &SessionSlot<u8>, value: u8) -> Arc<u8> {
    let made = async move { Ok(Arc::new(value)) };
    slot.offer_unless(false, |_| false, made, |_| {})
        .await
        .unwrap()
}

#[tokio::test]
async fn forgetting_takes_out_only_the_connection_named() {
    let slot = SessionSlot::default();
    let first = hold(&slot, 1).await;
    slot.forget(&Arc::new(1));
    assert!(slot.get(|_| true).is_some());
    assert!(slot.get(|value| *value != 1).is_none());
    slot.forget(&first);
    assert!(slot.get(|_| true).is_none());
}

#[tokio::test]
async fn callers_that_wait_take_what_the_one_dial_made() {
    let slot = SessionSlot::default();
    let dials = AtomicUsize::new(0);
    let dial = || async {
        dials.fetch_add(1, Ordering::SeqCst);
        tokio::task::yield_now().await;
        Ok(Arc::new(7u8))
    };
    let (first, second) = tokio::join!(
        slot.offer_unless(false, |_| true, dial(), |_| {}),
        slot.offer_unless(false, |_| true, dial(), |_| {}),
    );
    assert!(Arc::ptr_eq(&first.unwrap(), &second.unwrap()));
    assert_eq!(dials.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn a_dial_a_reset_overtook_is_discarded() {
    let slot = SessionSlot::default();
    let discarded = AtomicBool::new(false);
    let overtaking = async {
        slot.reset();
        Ok(Arc::new(1u8))
    };
    let discard = |_| discarded.store(true, Ordering::SeqCst);
    let made = slot.offer_unless(false, |_| true, overtaking, discard);
    assert_eq!(
        made.await.unwrap_err().kind(),
        io::ErrorKind::ConnectionAborted
    );
    assert!(discarded.load(Ordering::SeqCst));
    assert!(slot.get(|_| true).is_none());
}

#[tokio::test]
async fn a_detached_dial_outlives_the_caller_that_gave_up_and_serves_the_next() {
    let slot = SessionSlot::default();
    let (env, tasks) = (
        env(),
        Tasks::current(Default::default(), Default::default()),
    );
    let (release, released) = tokio::sync::oneshot::channel::<()>();
    let soon = tokio::time::Instant::now() + Duration::from_millis(10);
    let hurried = DialCx::new(&env, Initiator::Other, Some(soon));
    let gave_up = slot.offer_detached(
        &hurried,
        &tasks,
        LIMIT,
        |_| true,
        move |_| {
            Box::pin(async move {
                let _ = released.await;
                Ok(Arc::new(3u8))
            })
        },
        |_| {},
    );
    assert_eq!(gave_up.await.unwrap_err().kind(), io::ErrorKind::TimedOut);
    let cx = DialCx::new(&env, Initiator::Other, None);
    let waiting = slot.offer_detached(
        &cx,
        &tasks,
        LIMIT,
        |_| true,
        |_| panic!("a second dial started"),
        |_| {},
    );
    let _ = release.send(());
    assert_eq!(*waiting.await.unwrap(), 3);
    assert_eq!(slot.get(|_| true).as_deref(), Some(&3));
}

#[tokio::test]
async fn a_reset_ends_a_detached_dial_and_fails_its_callers() {
    let slot = Arc::new(SessionSlot::<u8>::default());
    let (started, running) = tokio::sync::oneshot::channel();
    let waiting = tokio::spawn({
        let slot = slot.clone();
        async move {
            let (env, tasks) = (
                env(),
                Tasks::current(Default::default(), Default::default()),
            );
            slot.offer_detached(
                &DialCx::new(&env, Initiator::Other, None),
                &tasks,
                LIMIT,
                |_| true,
                move |_| {
                    let _ = started.send(());
                    Box::pin(std::future::pending())
                },
                |_| {},
            )
            .await
        }
    });
    running.await.unwrap();
    slot.reset();
    let err = waiting.await.unwrap().unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::ConnectionAborted);
    assert!(slot.get(|_| true).is_none());
}

#[tokio::test]
async fn a_barred_caller_bypasses_and_never_seeds_the_shared_slot() {
    let slot = SessionSlot::default();
    let (env, tasks) = (
        env(),
        Tasks::current(Default::default(), Default::default()),
    );
    let barred = DialCx::new(&env, Initiator::Other, None).barring(TAILSCALE);
    for held in [None, Some(9u8)] {
        if let Some(value) = held {
            hold(&slot, value).await;
        }
        let own = slot.offer(&barred, |_| true, async |_| Ok(Arc::new(7)), |_| {});
        assert_eq!(*own.await.unwrap(), 7);
        let detached = slot.offer_detached(
            &barred,
            &tasks,
            LIMIT,
            |_| true,
            |cx| {
                assert_eq!(cx.barred(), Some(TAILSCALE));
                Box::pin(async { Ok(Arc::new(11)) })
            },
            |_| {},
        );
        assert_eq!(*detached.await.unwrap(), 11);
        assert_eq!(slot.get(|_| true).as_deref().copied(), held);
    }
}

#[tokio::test(start_paused = true)]
async fn everyone_who_waited_for_a_shared_dial_takes_its_failure() {
    let slot = SessionSlot::<u8>::default();
    let tasks = Tasks::current(Default::default(), Default::default());
    let dials = Arc::new(AtomicUsize::new(0));
    let offer = || {
        let dials = dials.clone();
        let dial = async move {
            dials.fetch_add(1, Ordering::SeqCst);
            tokio::time::sleep(LIMIT).await;
            Err(io::ErrorKind::TimedOut.into())
        };
        slot.offer_shared(&tasks, |_| true, |_| Box::pin(dial), |_| {})
    };
    let gives_up = tokio::time::timeout(LIMIT / 2, offer());
    let waiting = futures_util::future::join_all((0..50).map(|_| offer()));
    let (gave_up, waited) = tokio::join!(gives_up, waiting);
    assert!(gave_up.is_err());
    for outcome in waited {
        assert_eq!(outcome.unwrap_err().kind(), io::ErrorKind::TimedOut);
    }
    assert_eq!(dials.load(Ordering::SeqCst), 1);
    offer().await.unwrap_err();
    assert_eq!(dials.load(Ordering::SeqCst), 2);
}

#[tokio::test(start_paused = true)]
async fn a_reset_fails_all_of_a_detached_dial_and_only_the_first_of_a_shared_one() {
    let tasks = Tasks::current(Default::default(), Default::default());
    let (env, slot) = (env(), SessionSlot::<u8>::default());
    let cx = DialCx::new(&env, Initiator::Other, None);
    let made = async || {
        tokio::time::sleep(LIMIT / 4).await;
        Ok(Arc::new(1))
    };
    let reset = async || {
        tokio::time::sleep(LIMIT / 8).await;
        slot.reset();
    };
    let detached = || {
        slot.offer_detached(
            &cx,
            &tasks,
            LIMIT,
            |_| true,
            move |_| Box::pin(made()),
            |_| {},
        )
    };
    let (first, second, ()) = tokio::join!(detached(), detached(), reset());
    assert!(first.is_err() && second.is_err());
    let shared = || slot.offer_shared(&tasks, |_| true, |_| Box::pin(made()), |_| {});
    let (first, second, ()) = tokio::join!(shared(), shared(), reset());
    assert_eq!(first.unwrap_err().kind(), io::ErrorKind::ConnectionAborted);
    assert_eq!(*second.unwrap(), 1);
}

#[tokio::test(start_paused = true)]
async fn a_shared_dial_ends_with_its_slot() {
    let tasks = Tasks::current(Default::default(), Default::default());
    let (running, ended) = tokio::sync::oneshot::channel::<()>();
    let dial = async move {
        let _running = running;
        std::future::pending().await
    };
    let slot = SessionSlot::<u8>::default();
    let offer = slot.offer_shared(&tasks, |_| true, |_| Box::pin(dial), |_| {});
    tokio::time::timeout(LIMIT, offer).await.unwrap_err();
    drop(slot);
    let ended = tokio::time::timeout(LIMIT, ended).await;
    assert!(ended.expect("the dial outlived its slot").is_err());
}
