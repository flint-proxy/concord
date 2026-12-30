use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;

use concord_common::{Address, DelayResult, Network};
use futures_util::future::join_all;
use tokio_util::sync::CancellationToken;

use crate::TestUrl;
use crate::group::{Group, Members, Pick, Policy, Touch};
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
    url: TestUrl,
    timeout: Duration,
    /// A group after those inside it.
    order: Vec<(Arc<Group>, Arc<Members>)>,
    tested: HashMap<Arc<str>, (usize, CancellationToken)>,
}

impl GroupTests {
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
            .map(|(at, (group, _))| (group.name().clone(), (at, CancellationToken::new())))
            .collect();
        Self {
            url: url.unwrap_or_else(|| outbounds.shared.default_url.clone()),
            outbounds,
            timeout,
            order,
            tested,
        }
    }

    pub fn most_results(&self) -> usize {
        let members = self.order.iter().map(|(_, members)| members.nodes().len());
        members.map(|count| count.max(1) * 4).sum()
    }

    pub async fn run(&self, report: impl Fn(DelayResult) + Sync) {
        let (groups, report) = (self.order.iter().enumerate(), &report);
        join_all(groups.map(|(at, (group, members))| async move {
            let _done = self
                .tested
                .get(group.name())
                .map(|(_, tested)| tested.clone().drop_guard());
            self.test(at, group, members, report).await;
        }))
        .await;
    }

    async fn test(
        &self,
        at: usize,
        group: &Group,
        members: &Members,
        report: &(impl Fn(DelayResult) + Sync),
    ) {
        let nodes = group.listed(members);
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
        match group.names_url() {
            true => group.url().clone(),
            false => self.url.clone(),
        }
    }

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

fn alive(node: &Node, url: &TestUrl, value: i32) -> i32 {
    if value > 0 && !node.health().alive_for(url) {
        return Outcome::Failed.value();
    }
    value
}

fn children_first(roots: Vec<Arc<Group>>) -> Vec<(Arc<Group>, Arc<Members>)> {
    let (mut order, mut seen) = (Vec::new(), HashSet::new());
    let mut open: Vec<_> = roots.into_iter().rev().map(|root| (root, None)).collect();
    while let Some((group, inside_done)) = open.pop() {
        if let Some(members) = inside_done {
            order.push((group, members));
            continue;
        }
        if !seen.insert(group.name().clone()) {
            continue;
        }
        let members = group.members();
        open.push((group, Some(members.clone())));
        for node in members.nodes().iter().rev() {
            if let Node::Group(inside) = node {
                open.push((inside.clone(), None));
            }
        }
    }
    order
}
