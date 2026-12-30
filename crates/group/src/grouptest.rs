use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;

use concord_common::{Address, DelayResult, Network};
use futures_util::future::join_all;
use tokio_util::sync::CancellationToken;

use crate::TestUrl;
use crate::group::{Group, Pick, Policy, Touch};
use crate::health::Outcome;
use crate::node::Node;
use crate::outbounds::{Outbounds, dummy_flow};
use crate::urltest::{DelayTarget, DelayTest};

/// Whole groups tested for a person watching: every member at its group's own URL, and with them
/// the groups inside. A parent tests such a group only once that has picked again, so the delay
/// it shows is of the node that carries the traffic. An unpinned url-test group then takes its
/// fastest member, whatever the tolerance.
pub struct GroupTests {
    outbounds: Arc<Outbounds>,
    /// For a group whose config names none.
    url: TestUrl,
    timeout: Duration,
    /// Each once, a group after those inside it.
    order: Vec<Arc<Group>>,
    /// Where a group is in `order`, cancelled once it is tested.
    tested: HashMap<Arc<str>, (usize, CancellationToken)>,
}

impl GroupTests {
    /// A name that is no group is left out.
    pub fn new(
        outbounds: Arc<Outbounds>,
        names: &[String],
        url: Option<TestUrl>,
        timeout: Duration,
    ) -> Self {
        let roots = names.iter().filter_map(|name| outbounds.group(name));
        let order = children_first(roots.collect());
        let places = order.iter().enumerate();
        let tested = places
            .map(|(at, group)| (group.name().clone(), (at, CancellationToken::new())))
            .collect();
        Self {
            url: url.unwrap_or_else(|| outbounds.shared.default_url.clone()),
            outbounds,
            timeout,
            order,
            tested,
        }
    }

    /// The most results `run` reports: each member twice, and with it what a group inside picked.
    pub fn most_results(&self) -> usize {
        let members = self.order.iter().map(|group| group.members().nodes().len());
        members.map(|count| count.max(1) * 4).sum()
    }

    /// Reports each member as soon as its test ends, and all of a group once more when it is
    /// done: a node may be tested by several groups, and what counts is where that left it.
    pub async fn run(&self, report: impl Fn(DelayResult) + Sync) {
        let (groups, report) = (self.order.iter().enumerate(), &report);
        join_all(groups.map(|(at, group)| async move {
            // Also when dropped, so no parent waits for a test that will not end.
            let _done = self
                .tested
                .get(group.name())
                .map(|(_, tested)| tested.clone().drop_guard());
            self.test(at, group, report).await;
        }))
        .await;
    }

    async fn test(&self, at: usize, group: &Arc<Group>, report: &(impl Fn(DelayResult) + Sync)) {
        let members = group.members();
        let nodes = group.listed(&members);
        let url = self.url_of(group);
        let test = DelayTest::new(
            Some(self.outbounds.clone()),
            url.clone(),
            group.expected().clone(),
            self.timeout,
        );
        let measured = join_all(nodes.iter().map(|node| async {
            if let Node::Group(inside) = node
                && let Some((place, tested)) = self.tested.get(inside.name())
                && *place < at
            {
                tested.cancelled().await;
            }
            let target = DelayTarget::Exact(node.clone());
            let value = test.run(&target, node.name()).await.value;
            self.report(node, &url, alive(node, &url, value), report);
            value
        }))
        .await;
        // Another group may have tested the same node at the same URL meanwhile.
        let delays: Vec<i32> = nodes
            .iter()
            .zip(measured)
            .map(|(node, value)| alive(node, &url, value))
            .collect();
        if matches!(group.policy(), Policy::UrlTest { .. }) {
            let answered = nodes.iter().zip(&delays).filter(|(_, delay)| **delay > 0);
            if let Some((fastest, _)) = answered.min_by_key(|(_, delay)| **delay) {
                group.seat(fastest);
            }
        }
        for (node, delay) in nodes.iter().zip(&delays) {
            report(result(node.name(), &url, *delay));
        }
        // Last, so where the pick of a group inside is a member too, the group's delay stands.
        for (node, delay) in nodes.iter().zip(&delays) {
            if let Some((leaf, url)) = self.leaf(node) {
                report(result(&leaf, &url, *delay));
            }
        }
    }

    fn report(&self, node: &Node, url: &TestUrl, delay: i32, report: &impl Fn(DelayResult)) {
        report(result(node.name(), url, delay));
        if let Some((leaf, url)) = self.leaf(node) {
            report(result(&leaf, &url, delay));
        }
    }

    fn url_of(&self, group: &Group) -> TestUrl {
        if group.url() == &self.outbounds.shared.default_url {
            self.url.clone()
        } else {
            group.url().clone()
        }
    }

    /// The node a group's pick leads to through the groups inside, with the URL of the last of
    /// them; `None` for a node, and where no single node is picked.
    fn leaf(&self, node: &Node) -> Option<(Arc<str>, TestUrl)> {
        let Node::Group(group) = node else {
            return None;
        };
        let flow = dummy_flow(Address::new("", 0), Network::Tcp);
        let (mut group, mut seen) = (group.clone(), HashSet::new());
        while !group.is_load_balance() && seen.insert(group.name().clone()) {
            match group.pick(&flow, None, Touch::No) {
                Pick::Node(Node::Group(next)) => group = next,
                Pick::Node(Node::Leaf(leaf)) => {
                    return Some((leaf.name().clone(), self.url_of(&group)));
                }
                Pick::Rejected { .. } => return None,
            }
        }
        None
    }
}

fn result(name: &Arc<str>, url: &TestUrl, value: i32) -> DelayResult {
    DelayResult {
        name: name.to_string(),
        url: url.to_string(),
        value,
    }
}

/// An answer outside the expected statuses is a failure to the groups that pick by it.
fn alive(node: &Node, url: &TestUrl, value: i32) -> i32 {
    if value > 0 && !node.health().alive_for(url) {
        return Outcome::Failed.value();
    }
    value
}

fn children_first(roots: Vec<Arc<Group>>) -> Vec<Arc<Group>> {
    let (mut order, mut seen) = (Vec::new(), HashSet::new());
    let mut open: Vec<_> = roots.into_iter().rev().map(|root| (root, false)).collect();
    while let Some((group, inside_done)) = open.pop() {
        if inside_done {
            order.push(group);
            continue;
        }
        if !seen.insert(group.name().clone()) {
            continue;
        }
        open.push((group.clone(), true));
        for node in group.members().nodes().iter().rev() {
            if let Node::Group(inside) = node {
                open.push((inside.clone(), false));
            }
        }
    }
    order
}
