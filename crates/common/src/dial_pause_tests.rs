use std::io;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;

use tokio::time::Instant;

use super::{Dial, DialPause};
use crate::CoreError;

fn failing(kind: io::ErrorKind) -> (Dial<()>, Arc<AtomicUsize>) {
    let dials = Arc::new(AtomicUsize::new(0));
    let count = dials.clone();
    let dial: Dial<()> = Arc::new(move || {
        count.fetch_add(1, Ordering::SeqCst);
        Box::pin(async move { Err(kind.into()) })
    });
    (dial, dials)
}

#[tokio::test(start_paused = true)]
async fn a_server_that_refuses_is_dialed_about_once_a_second() {
    let (dial, dials) = failing(io::ErrorKind::ConnectionRefused);
    let dial = Arc::<DialPause>::default().paced(dial);
    let end = Instant::now() + Duration::from_secs(20);
    while Instant::now() < end {
        dial().await.unwrap_err();
    }
    let dials = dials.load(Ordering::SeqCst);
    assert!((20..=30).contains(&dials), "{dials}");
}

#[tokio::test(start_paused = true)]
async fn only_a_server_that_turns_the_dial_away_earns_a_pause() {
    let pause = Arc::<DialPause>::default();
    let silent = pause.paced(failing(io::ErrorKind::TimedOut).0);
    let barred = pause.paced::<()>(Arc::new(|| {
        Box::pin(async { Err(CoreError::Loopback("1.1.1.1:80".into()).into()) })
    }));
    let began = Instant::now();
    for _ in 0..20 {
        silent().await.unwrap_err();
        barred().await.unwrap_err();
    }
    assert_eq!(began.elapsed(), Duration::ZERO);
}

#[tokio::test(start_paused = true)]
async fn refusals_of_dials_under_way_together_count_once() {
    let pause = Arc::<DialPause>::default();
    let dial: Dial<()> = Arc::new(|| {
        Box::pin(async {
            tokio::time::sleep(Duration::from_millis(5)).await;
            Err(io::ErrorKind::ConnectionRefused.into())
        })
    });
    let dial = pause.paced(dial);
    futures_util::future::join_all((0..16).map(|_| dial())).await;
    let began = Instant::now();
    pause.wait().await;
    assert_eq!(began.elapsed(), super::MIN_PAUSE);
}

#[tokio::test(start_paused = true)]
async fn a_success_or_a_reset_lets_the_waiting_dial_at_once() {
    let pause = Arc::<DialPause>::default();
    let back = Arc::new(AtomicBool::new(false));
    let dial: Dial<()> = Arc::new({
        let back = back.clone();
        move || {
            let refused = Err(io::ErrorKind::ConnectionRefused.into());
            let answer = if back.load(Ordering::SeqCst) {
                Ok(())
            } else {
                refused
            };
            Box::pin(async move { answer })
        }
    });
    let dial = pause.paced(dial);
    for _ in 0..10 {
        dial().await.unwrap_err();
    }
    back.store(true, Ordering::SeqCst);
    let began = Instant::now();
    let (waited, ()) = tokio::join!(dial(), async {
        tokio::time::sleep(Duration::from_millis(300)).await;
        pause.reset();
    });
    waited.unwrap();
    assert_eq!(began.elapsed(), Duration::from_millis(300));
    dial().await.unwrap();
    assert_eq!(began.elapsed(), Duration::from_millis(300));
}

#[tokio::test(start_paused = true)]
async fn a_dial_begun_before_a_reset_sets_no_pause_after_it() {
    let pause = Arc::<DialPause>::default();
    let old = pause.paced::<()>(Arc::new(|| {
        Box::pin(async {
            tokio::time::sleep(Duration::from_secs(1)).await;
            Err(io::ErrorKind::ConnectionReset.into())
        })
    }));
    let (ended, ()) = tokio::join!(old(), async { pause.reset() });
    ended.unwrap_err();
    let began = Instant::now();
    pause.wait().await;
    assert_eq!(began.elapsed(), Duration::ZERO);
}

#[tokio::test(start_paused = true)]
async fn a_dial_waits_for_one_pause_however_many_follow() {
    let pause = Arc::<DialPause>::default();
    let refused = pause.paced(failing(io::ErrorKind::ConnectionRefused).0);
    for _ in 0..10 {
        refused().await.unwrap_err();
    }
    let again = async {
        tokio::time::sleep(super::MAX_PAUSE / 2).await;
        pause.0.send_modify(|state| {
            state.refuse(Instant::now());
        });
    };
    let began = Instant::now();
    let (_, ()) = tokio::join!(pause.wait(), again);
    assert_eq!(began.elapsed(), super::MAX_PAUSE);
}
