use std::sync::atomic::Ordering;
use std::time::Duration;

use concord_common::NodeDialer;

use super::*;
use crate::GroupError;

fn connects(rig: &Rig, name: &str) -> usize {
    rig.book.get(name).connects.load(Ordering::SeqCst)
}

async fn dial(rig: &Rig, name: &str) -> io::Result<BoxStream> {
    let env = rig.out.env();
    let cx = DialCx::new(&env, Initiator::Other, None);
    let Resolved::Route(Route { leaf, .. }) = rig.resolve(name) else {
        panic!("{name} does not resolve to a route");
    };
    leaf.connect(&cx, &Address::new("example.com", 80)).await
}

#[tokio::test(start_paused = true)]
async fn a_dialer_proxy_reaches_its_target_through_the_named_node() {
    let rig = Rig::new(
        "proxies:
  - {name: x, type: direct, dialer-proxy: y}
  - {name: y, type: direct}
",
    );
    assert!(dial(&rig, "x").await.is_ok());
    assert_eq!((connects(&rig, "x"), connects(&rig, "y")), (1, 1));
}

#[tokio::test(start_paused = true)]
async fn a_dialer_proxy_may_name_a_group_and_follows_its_pick() {
    let rig = Rig::new(
        "proxies:
  - {name: y, type: direct}
  - {name: z, type: direct}
proxy-providers:
  p:
    type: inline
    payload:
      - {name: x, type: direct, dialer-proxy: g}
proxy-groups:
  - {name: g, type: select, proxies: [y, z]}
",
    );
    rig.out.select("g", "z").await.unwrap();
    assert!(dial(&rig, "x").await.is_ok());
    assert_eq!((connects(&rig, "y"), connects(&rig, "z")), (0, 1));
}

#[tokio::test]
async fn pass_outbounds_return_a_typed_dial_error() {
    let rig = Rig::new("proxies: []\n");
    let env = rig.out.env();
    let cx = DialCx::new(&env, Initiator::Other, None);
    let dst = Address::new("example.com", 80);
    for name in ["PASS", "PASS-RULE"] {
        let dial = rig.out.dial_via(name, &cx, &dst).await.err().unwrap();
        let associate = rig.out.associate_via(name, &cx, &dst).await.err().unwrap();
        for err in [dial, associate] {
            assert_eq!(err.kind(), io::ErrorKind::Other);
            assert_eq!(err.to_string(), format!("{name} cannot be dialed"));
            let typed = err
                .get_ref()
                .and_then(|err| err.downcast_ref::<GroupError>());
            assert!(matches!(typed, Some(GroupError::CannotDial(node)) if node == name));
        }
    }
}

#[tokio::test(start_paused = true)]
async fn a_loop_through_a_group_is_refused_and_reported_at_most_every_three_seconds() {
    let rig = Rig::new(
        "proxies:
  - {name: y, type: direct}
proxy-providers:
  p:
    type: inline
    payload:
      - {name: x, type: direct, dialer-proxy: g}
proxy-groups:
  - {name: g, type: select, proxies: [y], use: [p]}
",
    );
    rig.out.select("g", "x").await.unwrap();
    let err = dial(&rig, "x").await.err().expect("a loop");
    assert!(err.to_string().contains("loop"), "{err}");
    assert_eq!(rig.events.loops(), ["x"]);
    assert!(dial(&rig, "x").await.is_err());
    assert_eq!(rig.events.loops().len(), 1);
    tokio::time::sleep(Duration::from_secs(4)).await;
    assert!(dial(&rig, "x").await.is_err());
    assert_eq!(rig.events.loops().len(), 2);
}

#[tokio::test(start_paused = true)]
async fn repeated_dial_failures_make_the_group_test_its_members() {
    let rig = Rig::new(&format!(
        "proxies:
  - {{name: a, type: direct}}
  - {{name: b, type: direct}}
proxy-groups:
  - {{name: f, type: fallback, proxies: [a, b], url: '{TEST_URL}', max-failed-times: 2}}
"
    ));
    let chain: Vec<Arc<str>> = vec![Arc::from("a"), Arc::from("f")];
    let err = io::Error::new(io::ErrorKind::TimedOut, "i/o timeout");
    rig.out
        .note_dial_failed(&chain, OutboundKind::Shadowsocks, &err);
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert_eq!(connects(&rig, "a"), 0);
    rig.out
        .note_dial_failed(&chain, OutboundKind::Shadowsocks, &err);
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert_eq!((connects(&rig, "a"), connects(&rig, "b")), (1, 1));
}

#[tokio::test(start_paused = true)]
async fn a_refused_connection_and_a_success_are_counted_differently() {
    let rig = Rig::new(&format!(
        "proxies:
  - {{name: a, type: direct}}
proxy-groups:
  - {{name: f, type: fallback, proxies: [a], url: '{TEST_URL}', max-failed-times: 3}}
"
    ));
    let chain: Vec<Arc<str>> = vec![Arc::from("a"), Arc::from("f")];
    let timeout = io::Error::new(io::ErrorKind::TimedOut, "i/o timeout");
    rig.out
        .note_dial_failed(&chain, OutboundKind::Shadowsocks, &timeout);
    rig.out.note_dial_succeeded(&chain);
    rig.out
        .note_dial_failed(&chain, OutboundKind::Shadowsocks, &timeout);
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert_eq!(connects(&rig, "a"), 0);
    let refused = refused_by_the_system();
    assert_eq!(
        refused.kind(),
        io::ErrorKind::ConnectionRefused,
        "{refused}"
    );
    rig.out
        .note_dial_failed(&chain, OutboundKind::Shadowsocks, &refused);
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert_eq!(connects(&rig, "a"), 1);
    rig.out
        .note_dial_failed(&chain, OutboundKind::Direct, &refused);
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert_eq!(connects(&rig, "a"), 1);
}

#[tokio::test(start_paused = true)]
async fn a_dial_kept_off_a_node_says_nothing_about_the_members() {
    let rig = Rig::new(&format!(
        "proxies:
  - {{name: a, type: direct}}
proxy-groups:
  - {{name: f, type: fallback, proxies: [a], url: '{TEST_URL}', max-failed-times: 2}}
  - {{name: u, type: url-test, proxies: [a], url: '{TEST_URL}', max-failed-times: 2}}
"
    ));
    let barred = || io::Error::from(concord_common::CoreError::BarredNode("a".into()));
    let wrapped = || concord_common::error::context(barred(), "ws handshake");
    for group in ["f", "u"] {
        let chain: Vec<Arc<str>> = vec![Arc::from("a"), Arc::from(group)];
        for err in [barred(), wrapped()] {
            for _ in 0..3 {
                rig.out
                    .note_dial_failed(&chain, OutboundKind::Shadowsocks, &err);
            }
        }
    }
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert_eq!(connects(&rig, "a"), 0);
}

#[tokio::test(start_paused = true)]
async fn running_out_of_descriptors_says_nothing_about_the_members() {
    let rig = Rig::new(&format!(
        "proxies:
  - {{name: a, type: direct}}
  - {{name: b, type: direct}}
proxy-groups:
  - {{name: f, type: fallback, proxies: [a, b], url: '{TEST_URL}', max-failed-times: 2}}
"
    ));
    let chain: Vec<Arc<str>> = vec![Arc::from("a"), Arc::from("f")];
    let pressure = || io::Error::from(concord_common::CoreError::FdPressure);
    for err in [
        pressure(),
        io::Error::other(pressure()),
        io::Error::from(io::ErrorKind::OutOfMemory),
    ] {
        rig.out
            .note_dial_failed(&chain, OutboundKind::Shadowsocks, &err);
        rig.out
            .note_dial_failed(&chain, OutboundKind::Shadowsocks, &err);
    }
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert_eq!(connects(&rig, "a"), 0);
    let timeout = io::Error::other(io::Error::new(io::ErrorKind::TimedOut, "i/o timeout"));
    rig.out
        .note_dial_failed(&chain, OutboundKind::Shadowsocks, &timeout);
    rig.out
        .note_dial_failed(&chain, OutboundKind::Shadowsocks, &timeout);
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert_eq!((connects(&rig, "a"), connects(&rig, "b")), (1, 1));
}

struct Pending(tokio::io::DuplexStream);

impl tokio::io::AsyncRead for Pending {
    fn poll_read(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &mut tokio::io::ReadBuf<'_>,
    ) -> std::task::Poll<io::Result<()>> {
        std::pin::Pin::new(&mut self.0).poll_read(cx, buf)
    }
}

impl tokio::io::AsyncWrite for Pending {
    fn poll_write(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        data: &[u8],
    ) -> std::task::Poll<io::Result<usize>> {
        std::pin::Pin::new(&mut self.0).poll_write(cx, data)
    }

    fn poll_flush(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<io::Result<()>> {
        std::pin::Pin::new(&mut self.0).poll_flush(cx)
    }

    fn poll_shutdown(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<io::Result<()>> {
        std::pin::Pin::new(&mut self.0).poll_shutdown(cx)
    }
}

impl concord_common::Stream for Pending {
    fn needs_handshake(&self) -> bool {
        true
    }
}

fn counting_rig(kind: &str) -> Rig {
    counting_rig_with(kind, 2)
}

fn counting_rig_with(kind: &str, max_failed: u32) -> Rig {
    Rig::new(&format!(
        "proxies:
  - {{name: a, type: direct}}
  - {{name: b, type: direct}}
proxy-groups:
  - {{name: inner, type: select, proxies: [a]}}
  - {{name: f, type: {kind}, proxies: [a, b], url: '{TEST_URL}', max-failed-times: {max_failed}}}
  - {{name: outer, type: fallback, proxies: [inner], url: '{TEST_URL}', max-failed-times: 1}}
"
    ))
}

fn chain(names: &[&str]) -> Vec<Arc<str>> {
    names.iter().map(|name| Arc::from(*name)).collect()
}

#[tokio::test(start_paused = true)]
async fn failures_count_for_every_group_that_tests_its_members() {
    let err = io::Error::new(io::ErrorKind::TimedOut, "i/o timeout");
    for kind in ["url-test", "fallback", "load-balance"] {
        let rig = counting_rig(kind);
        let chain = chain(&["a", "f"]);
        for _ in 0..2 {
            rig.out
                .note_dial_failed(&chain, OutboundKind::Shadowsocks, &err);
        }
        tokio::time::sleep(Duration::from_secs(1)).await;
        assert_eq!(connects(&rig, "a"), 1, "{kind}");
    }
}

#[tokio::test(start_paused = true)]
async fn a_failed_association_counts_for_a_fallback() {
    let rig = counting_rig("fallback");
    let env = rig.out.env();
    let cx = DialCx::new(&env, Initiator::Other, None);
    let hint = Address::new("example.com", 53);
    for _ in 0..2 {
        assert!(rig.out.associate_via("f", &cx, &hint).await.is_err());
    }
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert_eq!(connects(&rig, "a"), 1);
}

#[tokio::test(start_paused = true)]
async fn only_the_direct_child_decides_the_exemption() {
    let rig = counting_rig("fallback");
    let err = io::Error::new(io::ErrorKind::TimedOut, "i/o timeout");
    for _ in 0..3 {
        rig.out
            .note_dial_failed(&chain(&["a", "f"]), OutboundKind::Direct, &err);
    }
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert_eq!(connects(&rig, "a"), 0);
    for _ in 0..2 {
        rig.out
            .note_dial_failed(&chain(&["a", "inner", "outer"]), OutboundKind::Direct, &err);
    }
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert_eq!(connects(&rig, "a"), 1);
}

#[tokio::test(start_paused = true)]
async fn a_plain_connect_does_not_reset_the_count_but_a_first_write_does() {
    let rig = counting_rig("fallback");
    let chain = chain(&["a", "f"]);
    let err = io::Error::new(io::ErrorKind::TimedOut, "i/o timeout");
    let kind = OutboundKind::Shadowsocks;

    rig.out.note_dial_failed(&chain, kind, &err);
    let (plain, _far) = tokio::io::duplex(64);
    let mut plain = rig.out.watch_first_write(&chain, kind, Box::new(plain));
    plain.write_all(b"x").await.unwrap();
    rig.out.note_dial_failed(&chain, kind, &err);
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert_eq!(connects(&rig, "a"), 1);

    let rig = counting_rig("fallback");
    rig.out.note_dial_failed(&chain, kind, &err);
    let (near, _far) = tokio::io::duplex(64);
    let mut lazy = rig
        .out
        .watch_first_write(&chain, kind, Box::new(Pending(near)));
    tokio::time::sleep(Duration::from_secs(1)).await;
    lazy.write_all(b"x").await.unwrap();
    rig.out.note_dial_failed(&chain, kind, &err);
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert_eq!(connects(&rig, "a"), 0);
}

#[tokio::test(start_paused = true)]
async fn a_failed_first_write_counts_as_a_failed_dial() {
    let rig = counting_rig("fallback");
    let chain = chain(&["a", "f"]);
    let kind = OutboundKind::Shadowsocks;
    for _ in 0..2 {
        let (near, far) = tokio::io::duplex(64);
        drop(far);
        let mut lazy = rig
            .out
            .watch_first_write(&chain, kind, Box::new(Pending(near)));
        assert!(lazy.write_all(b"x").await.is_err());
    }
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert_eq!(connects(&rig, "a"), 1);
}

#[tokio::test(start_paused = true)]
async fn the_providers_of_a_group_are_tested_together() {
    let rig = Rig::new(&format!(
        "proxy-providers:
  p:
    type: inline
    payload:
      - {{name: n1, type: direct}}
proxies:
  - {{name: a, type: direct}}
proxy-groups:
  - {{name: f, type: fallback, proxies: [a], use: [p], url: '{TEST_URL}', max-failed-times: 1}}
"
    ));
    rig.book.get("a").set_delay(5000);
    rig.book.get("n1").set_delay(5000);
    let refused = refused_by_the_system();
    rig.out
        .note_dial_failed(&chain(&["a", "f"]), OutboundKind::Shadowsocks, &refused);
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert_eq!((connects(&rig, "a"), connects(&rig, "n1")), (1, 1));
}

#[tokio::test(start_paused = true)]
async fn a_reject_variant_is_built_in_and_keeps_its_name() {
    let rig = Rig::new(
        "proxy-groups:
  - {name: ads, type: select, proxies: [REJECT-TINYGIF, DIRECT]}
",
    );
    for name in concord_config::builtin::REJECT_REPLIES {
        let Resolved::Route(Route { leaf, chain, .. }) = rig.resolve(name) else {
            panic!("{name} does not resolve to a route");
        };
        assert_eq!(leaf.info().kind, OutboundKind::Reject);
        assert_eq!(&*leaf.info().name, name);
        assert_eq!(chain.first().map(|exit| &**exit), Some(name));
    }
    let Resolved::Route(Route { chain, .. }) = rig.resolve("ads") else {
        panic!("ads does not resolve to a route");
    };
    assert_eq!(&*chain[0], "REJECT-TINYGIF");
}

#[tokio::test(start_paused = true)]
async fn a_link_change_reaches_every_node_and_a_session_reset_none() {
    let rig = Rig::new(
        "proxies:
  - {name: a, type: direct}
  - {name: b, type: direct}
proxy-groups:
  - {name: g, type: select, proxies: [a, b]}
",
    );
    let links = |name: &str| rig.book.get(name).links.load(Ordering::SeqCst);
    rig.out.reset_sessions();
    assert_eq!((links("a"), links("b")), (0, 0));
    rig.out.link_changed();
    assert_eq!((links("a"), links("b")), (1, 1));
}

/// How long after the first failure each of `gaps` reports one, and when the group tested `a`.
async fn first_check_after(gaps: &[u64], options: &str) -> Option<Duration> {
    let rig = Rig::new(&format!(
        "proxies:
  - {{name: a, type: direct}}
  - {{name: b, type: direct}}
proxy-groups:
  - {{name: f, type: fallback, proxies: [a, b], url: '{TEST_URL}'{options}}}
"
    ));
    let chain: Vec<Arc<str>> = vec![Arc::from("a"), Arc::from("f")];
    let err = io::Error::new(io::ErrorKind::TimedOut, "timed out");
    let mut waited = Duration::ZERO;
    for gap in gaps {
        let gap = Duration::from_millis(*gap);
        tokio::time::sleep(gap).await;
        waited += gap;
        rig.out.note_dial_failed(&chain, OutboundKind::Vless, &err);
        tokio::time::sleep(Duration::from_millis(1)).await;
        if connects(&rig, "a") > 0 {
            return Some(waited);
        }
    }
    None
}

/// A dead node fails a dial only after the dial timeout, so a device with little traffic never
/// gathers `max-failed-times` failures within the shorter test window.
#[tokio::test(start_paused = true)]
async fn slow_failures_without_a_success_make_the_group_test_its_members() {
    let seen = [
        0, 7_034, 2_198, 5_016, 1_799, 4_253, 5_010, 3_750, 1_258, 19_758, 41_329, 5_007,
    ];
    let checked = first_check_after(&seen, ", timeout: 3000").await;
    assert_eq!(checked, Some(Duration::from_millis(7_034)));
}

#[tokio::test(start_paused = true)]
async fn failures_far_apart_are_not_one_run() {
    assert_eq!(
        first_check_after(&[0, 60_000, 60_000, 60_000], "").await,
        None
    );
}

#[tokio::test(start_paused = true)]
async fn the_failure_after_an_expired_window_counts() {
    let checked = first_check_after(&[0, 60_000, 100], ", max-failed-times: 2").await;
    assert_eq!(checked, Some(Duration::from_millis(60_100)));
}

/// The outer fallback leaves the inner group once its nodes are dead.
#[tokio::test(start_paused = true)]
async fn slow_failures_move_a_nested_group_to_its_spare() {
    let rig = Rig::new(&format!(
        "proxies:
  - {{name: a, type: direct}}
  - {{name: b, type: direct}}
  - {{name: spare, type: direct}}
proxy-groups:
  - {{name: inner, type: url-test, proxies: [a, b], url: '{TEST_URL}', interval: 300, lazy: true}}
  - {{name: outer, type: fallback, proxies: [inner, spare], url: '{TEST_URL}', interval: 300, timeout: 3000, lazy: true}}
"
    ));
    let leaf = |rig: &Rig| match rig.resolve("outer") {
        Resolved::Route(Route { leaf, .. }) => leaf.info().name.to_string(),
        _ => panic!("outer does not resolve to a route"),
    };
    assert_eq!(leaf(&rig), "a");
    for name in ["a", "b"] {
        rig.book.get(name).fail.store(true, Ordering::SeqCst);
    }
    let chain: Vec<Arc<str>> = ["a", "inner", "outer"].map(Arc::from).to_vec();
    let err = io::Error::new(io::ErrorKind::TimedOut, "timed out");
    for gap in [0, 61_372, 198, 6_099] {
        tokio::time::sleep(Duration::from_millis(gap)).await;
        rig.out.note_dial_failed(&chain, OutboundKind::Vless, &err);
    }
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert_eq!(leaf(&rig), "spare");
}

#[tokio::test(start_paused = true)]
async fn a_dial_that_went_through_ends_a_run_of_failures() {
    for lazy in [false, true] {
        let rig = counting_rig("fallback");
        let chain = chain(&["a", "f"]);
        let err = io::Error::new(io::ErrorKind::TimedOut, "timed out");
        let kind = OutboundKind::Vless;
        rig.out.note_dial_failed(&chain, kind, &err);
        let (near, _far) = tokio::io::duplex(64);
        let near: BoxStream = if lazy {
            Box::new(Pending(near))
        } else {
            Box::new(near)
        };
        let mut stream = rig.out.watch_first_write(&chain, kind, near);
        stream.write_all(b"x").await.unwrap();
        tokio::time::sleep(Duration::from_secs(7)).await;
        rig.out.note_dial_failed(&chain, kind, &err);
        tokio::time::sleep(Duration::from_secs(1)).await;
        assert_eq!(connects(&rig, "a"), 0, "lazy: {lazy}");
    }
}

#[tokio::test(start_paused = true)]
async fn an_outage_does_not_make_the_group_test_all_the_time() {
    let rig = counting_rig_with("fallback", 5);
    let chain = chain(&["a", "f"]);
    let err = io::Error::new(io::ErrorKind::TimedOut, "timed out");
    let mut tests = Vec::new();
    for _ in 0..12 {
        rig.out.note_dial_failed(&chain, OutboundKind::Vless, &err);
        tokio::time::sleep(Duration::from_secs(7)).await;
        tests.push(connects(&rig, "a"));
    }
    assert_eq!(tests, [0, 1, 1, 1, 1, 1, 2, 2, 2, 2, 2, 3]);

    let (near, _far) = tokio::io::duplex(64);
    drop(
        rig.out
            .watch_first_write(&chain, OutboundKind::Vless, Box::new(near)),
    );
    for _ in 0..2 {
        rig.out.note_dial_failed(&chain, OutboundKind::Vless, &err);
        tokio::time::sleep(Duration::from_secs(7)).await;
    }
    assert_eq!(
        connects(&rig, "a"),
        4,
        "a new outage is noticed early again"
    );
}

/// Dials begun on the dead node before the group left it fail after the test is over.
#[tokio::test(start_paused = true)]
async fn late_failures_of_the_old_node_do_not_repeat_the_test() {
    let rig = counting_rig_with("fallback", 5);
    let chain = chain(&["a", "f"]);
    let err = io::Error::new(io::ErrorKind::TimedOut, "timed out");
    for gap in [0, 7_000, 1_000, 2_000, 1_500] {
        tokio::time::sleep(Duration::from_millis(gap)).await;
        rig.out.note_dial_failed(&chain, OutboundKind::Vless, &err);
    }
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert_eq!(connects(&rig, "a"), 1);
}

#[tokio::test(start_paused = true)]
async fn a_run_begins_after_the_success_and_not_with_the_window() {
    let rig = counting_rig_with("fallback", 5);
    let chain = chain(&["a", "f"]);
    let err = io::Error::new(io::ErrorKind::TimedOut, "timed out");
    let fail = || rig.out.note_dial_failed(&chain, OutboundKind::Vless, &err);
    fail();
    tokio::time::sleep(Duration::from_secs(3)).await;
    let (near, _far) = tokio::io::duplex(64);
    drop(
        rig.out
            .watch_first_write(&chain, OutboundKind::Vless, Box::new(near)),
    );
    tokio::time::sleep(Duration::from_secs(1)).await;
    fail();
    tokio::time::sleep(Duration::from_millis(1_100)).await;
    fail();
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert_eq!(connects(&rig, "a"), 0);
}

#[tokio::test(start_paused = true)]
async fn a_rejected_dial_does_not_end_a_run() {
    let rig = counting_rig_with("fallback", 5);
    let chain = chain(&["a", "f"]);
    let err = io::Error::new(io::ErrorKind::TimedOut, "timed out");
    rig.out.note_dial_failed(&chain, OutboundKind::Vless, &err);
    let (near, _far) = tokio::io::duplex(64);
    drop(
        rig.out
            .watch_first_write(&chain, OutboundKind::Reject, Box::new(near)),
    );
    tokio::time::sleep(Duration::from_secs(7)).await;
    rig.out.note_dial_failed(&chain, OutboundKind::Vless, &err);
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert_eq!(connects(&rig, "a"), 1);
}

#[tokio::test(start_paused = true)]
async fn a_run_allows_ten_seconds_between_failures() {
    for (gap, checked) in [(10_000, true), (10_001, false)] {
        let after = first_check_after(&[0, gap - 1], "").await;
        assert_eq!(after.is_some(), checked, "{gap}");
    }
}
