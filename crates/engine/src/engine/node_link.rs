use std::io;
use std::sync::Arc;

use ::http::Method;
use bytes::Bytes;
use concord_common::{DialCx, Initiator, Outbound};
use concord_config::{Capabilities, Map, parse_proxy};
use concord_download::http::{self, HttpError, Target, TlsSettings};
use concord_proxy::build_outbound;
use tokio::time::Instant;

use super::{Engine, NOT_INITIALIZED};
use crate::apply;
use crate::error::Failure;
use crate::ops;

#[derive(Debug, thiserror::Error)]
pub enum LinkError {
    #[error("{0}")]
    Node(String),
    #[error(transparent)]
    Http(#[from] HttpError),
    #[error(transparent)]
    Dial(#[from] io::Error),
    #[error(transparent)]
    Core(#[from] Failure),
}

/// One connection through a node, neither listed nor counted in the traffic.
pub struct NodeLink {
    node: Arc<dyn Outbound>,
    connection: http::Connection,
}

pub struct LinkAnswer {
    pub status: u16,
    pub body: Vec<u8>,
}

impl NodeLink {
    pub async fn request(&mut self, method: Method, limit: u64) -> Result<LinkAnswer, LinkError> {
        let mut answer = self
            .connection
            .open(method, &[], Bytes::new(), limit)
            .await?;
        let mut body = Vec::new();
        while let Some(chunk) = answer.chunk().await? {
            body.extend_from_slice(&chunk);
        }
        Ok(LinkAnswer {
            status: answer.status,
            body,
        })
    }
}

impl Drop for NodeLink {
    fn drop(&mut self) {
        self.node.reset_sessions();
    }
}

impl Engine {
    /// Connects to the host of `url` through the node `proxy` describes, dialed as the nodes of
    /// the config in force are: past a running TUN and with their resolver.
    pub async fn link_through(
        &self,
        proxy: Map,
        url: &str,
        deadline: Instant,
    ) -> Result<NodeLink, LinkError> {
        let target = Target::parse(url)?;
        let home = self.home().ok_or_else(|| Failure::core(NOT_INITIALIZED))?;
        let runtime = self
            .runtime()
            .ok_or_else(|| Failure::core("no config is in force"))?;
        let trust = self.resources.fetcher().identity.load().trust.clone();
        let env = runtime.outbounds.env();
        let ctx = apply::node_ctx(&self.env, &home, runtime.dns.outside_mesh(), &trust);
        ctx.underlay.bind(&env);
        let tasks = ctx.tasks.clone();
        let capabilities = Capabilities::of_build(self.env.host.platform);
        let built = ops::blocking(move || {
            let def = parse_proxy(&proxy, &capabilities).map_err(|err| err.to_string())?;
            let node = build_outbound(&def, &ctx).map_err(|err| err.to_string())?;
            match node.unavailable() {
                Some(why) => Err(why.reason.to_string()),
                None => Ok(node),
            }
        });
        let node = built.await?.map_err(LinkError::Node)?;
        let cx = DialCx::new(&env, Initiator::Other, Some(deadline));
        let stream = node.connect(&cx, &target.address()).await?;
        let settings = TlsSettings {
            trust,
            skip_cert_verify: false,
            alpn: Vec::new(),
        };
        let connection = http::connect(stream, &target, &settings, &tasks).await?;
        Ok(NodeLink { node, connection })
    }
}
