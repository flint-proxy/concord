use std::cmp::Reverse;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, UNIX_EPOCH};

use concord_common::{ConnRecord, CoreEvent, EventSink, Origin};
use concord_engine::{
    Engine, EngineConfig, Failure, HostProfile, Outcome, PeerAdmission, ProfileSource, SetupRequest,
};

use crate::frame::{Connection, Stats};
use crate::log;
use crate::say::Say;
use crate::server;

const LISTED: usize = 300;
/// Flint kills a core 5 seconds after it closed its input (`Supervisor.halt`); the TUN and its
/// routes go first in a shutdown, and the runtime needs its share of what is left.
const SHUTDOWN: Duration = Duration::from_secs(3);
const BARE: &str = "mixed-port: 0\ndns: {enable: false}\nrules: ['MATCH,DIRECT']\n";

struct Unheard;

impl EventSink for Unheard {
    fn enabled(&self) -> bool {
        false
    }

    fn publish(&self, _: CoreEvent) {}
}

pub struct Core {
    pub engine: Arc<Engine>,
    home: PathBuf,
    /// The config in force, to go back to when the next one does not open what it should.
    held: Option<Vec<u8>>,
}

impl Core {
    pub async fn open(home: &Path) -> Result<Core, Failure> {
        let mut dir = std::fs::DirBuilder::new();
        dir.recursive(true);
        #[cfg(unix)]
        std::os::unix::fs::DirBuilderExt::mode(&mut dir, 0o700);
        dir.create(home)?;
        let engine = Engine::new(EngineConfig {
            sink: Arc::new(Unheard),
            host: HostProfile::native(),
            platform: Arc::new(concord_platform::NativePlatform::new()),
        });
        // A config refused while another runs then leaves that one running.
        engine.set_profile_controller(true);
        engine.keep_wintun_in(home.to_owned());
        let core = Core {
            engine,
            home: home.to_owned(),
            held: None,
        };
        core.forget_config();
        core.engine.init_async(&home.to_string_lossy(), 0).await?;
        Ok(core)
    }

    pub async fn bare(home: &Path) -> Result<Core, Failure> {
        let core = Core::open(home).await?;
        core.install(BARE.into()).await?;
        Ok(core)
    }

    /// The engine keeps the config it runs in a file, with the login of the server in it. Flint
    /// sends the config at every start, so nothing reads that file.
    fn forget_config(&self) {
        let _ = std::fs::remove_file(self.home.join("config.yaml"));
    }

    pub async fn apply(&mut self, config: Vec<u8>) -> Result<(), Say> {
        self.check(&config).await?;
        let refused = |failure: Failure| Say::ConfigRefused(failure.to_string());
        self.install(config.clone()).await.map_err(refused)?;
        if self.held.is_none() {
            let ticket = self.engine.life_ticket().map_err(refused)?;
            let started = self.engine.start_listeners_with(ticket, None).await;
            started.map_err(refused)?;
        }
        if let Some(fault) = self.fault() {
            if let Some(held) = self.held.clone() {
                self.install(held).await.map_err(refused)?;
            }
            return Err(Say::ConfigRefused(fault));
        }
        self.held = Some(config);
        Ok(())
    }

    /// The engine runs a config with a node it cannot run, which then fails; here that is a refusal.
    async fn check(&self, config: &[u8]) -> Result<(), Say> {
        let raw =
            concord_config::parse_raw(config).map_err(|err| Say::ConfigRefused(err.to_string()))?;
        if let Some(why) = raw.proxies.iter().find_map(server::refusal) {
            return Err(Say::ServerRefused(why));
        }
        let issues = self.engine.validate_proxies(raw.proxies).await;
        match issues
            .map_err(|err| Say::ConfigRefused(err.to_string()))?
            .pop()
        {
            Some(issue) => Err(Say::ServerRefused(issue.message)),
            None => Ok(()),
        }
    }

    async fn install(&self, config: Vec<u8>) -> Result<(), Failure> {
        let ticket = self.engine.life_ticket()?;
        let request = SetupRequest {
            source: ProfileSource::Text(config),
            selected: Default::default(),
            options: Default::default(),
        };
        let level = Box::new(|outcome: Outcome<'_>| {
            if let Outcome::Installed { general, .. } = outcome {
                log::set_level(general.log_level);
            }
        });
        let admission = PeerAdmission::default();
        let installed = self
            .engine
            .setup(ticket, Origin::Host, request, None, Some(level), admission)
            .await;
        self.forget_config();
        installed.map(drop)
    }

    fn fault(&self) -> Option<String> {
        let mut faults = self.engine.read_standing().faults.into_iter();
        faults.next().map(|fault| fault.message)
    }

    /// Returns once a port or the TUN of the config in force is gone: a core without it only
    /// looks alive, and Flint brings back one that ended.
    pub async fn broken(&self) -> String {
        let mut standing = self.engine.standing();
        loop {
            if self.held.is_some()
                && let Some(fault) = self.fault()
            {
                return fault;
            }
            if standing.changed().await.is_err() {
                std::future::pending::<()>().await;
            }
        }
    }

    pub fn stats(&self) -> Stats {
        let (up, down) = self.engine.traffic_now(false);
        let (up_total, down_total) = self.engine.traffic_total(false);
        let mut open = self.engine.connections();
        let count = open.len();
        open.sort_unstable_by_key(|record| Reverse(record.seq));
        open.truncate(LISTED);
        Stats {
            up,
            down,
            up_total,
            down_total,
            connections: open.iter().map(|record| connection(record)).collect(),
            open: count,
        }
    }

    pub fn close(&self, id: &str) -> bool {
        let open = self.engine.connections();
        let found = open.iter().find(|record| record.id == id);
        if let Some(record) = found {
            self.engine.close_connections_by_seq(&[record.seq]);
        }
        found.is_some()
    }

    pub async fn shut_down(&self) {
        let stopped = tokio::time::timeout(SHUTDOWN, self.engine.shutdown()).await;
        if stopped.is_err() {
            tracing::error!("the core did not finish shutting down in {SHUTDOWN:?}");
        }
        self.forget_config();
    }
}

fn connection(record: &ConnRecord) -> Connection {
    use std::sync::atomic::Ordering::Relaxed;
    let meta = &record.meta;
    let names = [&meta.host, &meta.sniff_host];
    let name = names.into_iter().find(|name| !name.is_empty());
    let host = match (name, meta.dst_ip) {
        (Some(name), _) => name.to_string(),
        (None, Some(ip)) => ip.to_string(),
        (None, None) => String::new(),
    };
    let mut rule = record.rule.to_string();
    if !record.rule_payload.is_empty() {
        rule = format!("{rule},{}", record.rule_payload);
    }
    let start = record.start.duration_since(UNIX_EPOCH);
    Connection {
        id: record.id.clone(),
        host,
        port: meta.dst_port,
        network: meta.network.as_str(),
        via: record
            .chains
            .first()
            .map(ToString::to_string)
            .unwrap_or_default(),
        rule,
        upload: record.upload.load(Relaxed),
        download: record.download.load(Relaxed),
        start: start.map_or(0, |since| since.as_secs()),
    }
}
