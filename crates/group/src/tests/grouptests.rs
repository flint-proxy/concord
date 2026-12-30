use std::sync::Mutex;
use std::sync::atomic::Ordering;
use std::time::Duration;

use tokio::time::Instant;

use super::*;
use crate::GroupTests;

const NODES: &str = "proxies:
  - {name: a, type: direct}
  - {name: b, type: direct}
  - {name: c, type: direct}
proxy-groups:
";
const OWN_URL: &str = "http://own.test/x";

fn config(groups: &[&str]) -> String {
    let groups = groups.iter().map(|group| format!("  - {{{group}}}\n"));
    NODES.to_owned() + &groups.collect::<String>()
}

type Results = Vec<(String, String, i32)>;

async fn test(rig: &Rig, groups: &[&str]) -> Results {
    let groups: Vec<_> = groups.iter().map(|name| (*name).to_owned()).collect();
    let seen = Mutex::new(Vec::new());
    let tests = GroupTests::new(
        rig.out.clone(),
        &groups,
        crate::TestUrl::new(TEST_URL),
        Duration::from_secs(5),
    );
    let report = |r: concord_common::DelayResult| lock(&seen).push((r.name, r.url, r.value));
    tests.run(report).await;
    let seen = seen.into_inner().unwrap();
    assert!(seen.len() <= tests.most_results(), "{seen:?}");
    seen
}

/// What stands for each name at `url` once all is told.
fn last(results: &Results, url: &str) -> HashMap<String, i32> {
    let at_url = results.iter().filter(|(_, at, _)| at == url);
    at_url
        .map(|(name, _, value)| (name.clone(), *value))
        .collect()
}

fn delays(pairs: &[(&str, i32)]) -> HashMap<String, i32> {
    let pairs = pairs.iter();
    pairs
        .map(|(name, value)| ((*name).to_owned(), *value))
        .collect()
}

fn slow_down(rig: &Rig, pairs: &[(&str, u64)]) {
    for (name, millis) in pairs {
        rig.book.get(name).set_delay(*millis);
    }
}

#[tokio::test(start_paused = true)]
async fn every_member_is_told_as_it_answers_and_once_more_at_the_end() {
    let rig = Rig::new(&config(&["name: s, type: select, proxies: [a, b, c]"]));
    slow_down(&rig, &[("a", 300), ("b", 100)]);
    rig.book.get("c").fail.store(true, Ordering::SeqCst);
    let results = test(&rig, &["s"]).await;
    let names: Vec<_> = results.iter().map(|(name, ..)| name.as_str()).collect();
    assert_eq!(names, ["c", "b", "a", "a", "b", "c"]);
    let expected = delays(&[("a", 300), ("b", 100), ("c", -2)]);
    assert_eq!(last(&results, TEST_URL), expected);
}

#[tokio::test(start_paused = true)]
async fn a_dead_member_ends_at_the_callers_timeout_and_holds_nobody_back() {
    let rig = Rig::new(&config(&[
        "name: s, type: select, proxies: [a, b], url: 'http://own.test/x', timeout: 60000",
    ]));
    slow_down(&rig, &[("a", 100_000), ("b", 10)]);
    let started = Instant::now();
    let results = test(&rig, &["s"]).await;
    assert_eq!(started.elapsed(), Duration::from_secs(5));
    assert_eq!(results.first().unwrap().0, "b");
    assert_eq!(last(&results, OWN_URL), delays(&[("a", -1), ("b", 10)]));
}

#[tokio::test(start_paused = true)]
async fn a_group_is_tested_at_its_own_url_and_status() {
    let rig = Rig::new(&config(&[
        "name: own, type: select, proxies: [a], url: 'http://own.test/x', expected-status: '200'",
        "name: plain, type: select, proxies: [a]",
    ]));
    let results = test(&rig, &["own", "plain"]).await;
    assert_eq!(
        last(&results, OWN_URL),
        delays(&[("a", -2)]),
        "204 is not 200"
    );
    assert_eq!(last(&results, TEST_URL), delays(&[("a", 10)]));
}

#[tokio::test(start_paused = true)]
async fn a_url_of_the_config_stands_though_it_is_the_default() {
    let default = concord_common::DEFAULT_TEST_URL;
    let rig = Rig::new(&config(&[
        &format!("name: own, type: select, proxies: [a], url: '{default}'"),
        "name: plain, type: select, proxies: [b]",
    ]));
    let groups = ["own", "plain"].map(str::to_owned);
    let views = rig.out.views(&Excerpt::default(), None);
    let listed = |name: &str| match &views.proxies.iter().find(|(n, _)| **n == *name).unwrap().1 {
        crate::ProxyView::Group(view) => view.test_url.clone(),
        crate::ProxyView::Node(_) => panic!("{name} is a group"),
    };
    assert_eq!([listed("own"), listed("plain")], [default, ""]);
    let (asked, seen) = (crate::TestUrl::new(OWN_URL), Mutex::new(Vec::new()));
    let tests = GroupTests::new(rig.out.clone(), &groups, asked, Duration::from_secs(5));
    let report = |r: concord_common::DelayResult| lock(&seen).push((r.name, r.url, r.value));
    tests.run(report).await;
    let seen = seen.into_inner().unwrap();
    // The fake node speaks no TLS, which the default asks for: only the URL matters here.
    assert_eq!(last(&seen, default).into_keys().collect::<Vec<_>>(), ["a"]);
    assert_eq!(last(&seen, OWN_URL), delays(&[("b", 10)]));
}

#[tokio::test(start_paused = true)]
async fn an_unpinned_url_test_group_takes_the_fastest_whatever_the_tolerance() {
    let rig = Rig::new(&config(&[
        "name: u, type: url-test, proxies: [a, b, c], url: 'http://own.test/x', tolerance: 5000",
    ]));
    slow_down(&rig, &[("a", 100), ("b", 200), ("c", 300)]);
    test(&rig, &["u"]).await;
    assert_eq!(rig.leaf("u"), "a");
    slow_down(&rig, &[("a", 90), ("b", 80)]);
    test(&rig, &["u"]).await;
    assert_eq!(rig.leaf("u"), "b");

    // Within the tolerance it stays where the person's test put it.
    slow_down(&rig, &[("c", 10)]);
    for name in ["a", "b", "c"] {
        let node = rig.out.node(name).unwrap();
        let delay = lock(&rig.book.get(name).delay).as_millis() as u16;
        let history = crate::health::History::Configured;
        node.health()
            .record(history, &key(OWN_URL), completed(delay));
    }
    assert_eq!(rig.leaf("u"), "b");
}

#[tokio::test(start_paused = true)]
async fn a_pin_outlives_a_test_that_finds_a_faster_node() {
    let rig = Rig::new(&config(&[
        "name: u, type: url-test, proxies: [a, b], url: 'http://own.test/x'",
    ]));
    slow_down(&rig, &[("a", 10), ("b", 200)]);
    rig.out.select("u", "b").await.unwrap();
    test(&rig, &["u"]).await;
    assert_eq!(rig.leaf("u"), "b");
    rig.out.select("u", "").await.unwrap();
    test(&rig, &["u"]).await;
    assert_eq!(rig.leaf("u"), "a");
}

#[tokio::test(start_paused = true)]
async fn nothing_that_answers_leaves_the_pick() {
    let rig = Rig::new(&config(&[
        "name: u, type: url-test, proxies: [a, b], url: 'http://own.test/x'",
    ]));
    slow_down(&rig, &[("a", 200), ("b", 10)]);
    test(&rig, &["u"]).await;
    for name in ["a", "b"] {
        rig.book.get(name).fail.store(true, Ordering::SeqCst);
    }
    let results = test(&rig, &["u"]).await;
    assert_eq!(last(&results, OWN_URL), delays(&[("a", -2), ("b", -2)]));
}

#[tokio::test(start_paused = true)]
async fn a_parent_measures_what_the_group_inside_has_just_picked() {
    let rig = Rig::new(&config(&[
        "name: top, type: select, proxies: [u, c]",
        "name: u, type: url-test, proxies: [a, b], url: 'http://own.test/x', tolerance: 5000",
    ]));
    slow_down(&rig, &[("a", 100), ("b", 200), ("c", 30)]);
    test(&rig, &["top"]).await;
    assert_eq!(rig.leaf("top"), "a");
    slow_down(&rig, &[("a", 400)]);
    let results = test(&rig, &["top"]).await;
    assert_eq!(rig.leaf("top"), "b");
    assert_eq!(last(&results, TEST_URL), delays(&[("u", 200), ("c", 30)]));
    assert_eq!(last(&results, OWN_URL), delays(&[("a", 400), ("b", 200)]));
}

#[tokio::test(start_paused = true)]
async fn the_groups_inside_are_tested_once_and_before_their_parents() {
    let rig = Rig::new(&config(&[
        "name: top, type: select, proxies: [mid, low, a]",
        "name: mid, type: select, proxies: [low, b]",
        "name: low, type: select, proxies: [c]",
    ]));
    let results = test(&rig, &["top", "low", "mid", "top"]).await;
    let whole = last(&results, TEST_URL);
    let expected = delays(&[("mid", 10), ("low", 10), ("a", 10), ("b", 10), ("c", 10)]);
    assert_eq!(whole, expected);
    // c for itself, for low in mid, for low in top and for mid in top.
    assert_eq!(rig.book.get("c").connects.load(Ordering::SeqCst), 4);
}

#[tokio::test(start_paused = true)]
async fn load_balancing_has_no_single_node_to_tell_of() {
    let rig = Rig::new(&config(&[
        "name: top, type: select, proxies: [lb]",
        "name: lb, type: load-balance, proxies: [a, b], url: 'http://own.test/x'",
    ]));
    let results = test(&rig, &["top"]).await;
    assert_eq!(last(&results, TEST_URL), delays(&[("lb", 10)]));
    assert_eq!(last(&results, OWN_URL), delays(&[("a", 10), ("b", 10)]));
}

#[tokio::test(start_paused = true)]
async fn a_name_that_is_no_group_is_left_out() {
    let rig = Rig::new(&config(&["name: s, type: select, proxies: [a]"]));
    assert_eq!(test(&rig, &["nobody", "a"]).await, Results::new());
    let results = test(&rig, &["nobody", "s"]).await;
    assert_eq!(last(&results, TEST_URL), delays(&[("a", 10)]));
}

#[tokio::test(start_paused = true)]
async fn a_test_dropped_midway_leaves_nothing_waiting() {
    let rig = Rig::new(&config(&[
        "name: top, type: select, proxies: [low]",
        "name: low, type: select, proxies: [a]",
    ]));
    slow_down(&rig, &[("a", 1000)]);
    let cut = tokio::time::timeout(Duration::from_millis(100), test(&rig, &["top"])).await;
    assert!(cut.is_err());
    assert_eq!(rig.leaf("top"), "a");
    assert_eq!(test(&rig, &["top"]).await.last().unwrap().2, 1000);
}
