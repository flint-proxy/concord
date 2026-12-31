//! What a profile with `geodata-mode: true` gets from its `GeoIP.dat`.

use std::net::IpAddr;
use std::sync::Arc;

use concord_common::{Address, Network, Refresh};
use concord_test_support::geo::geoip_dat;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, UdpSocket};

use super::tests::{bare_engine, minimal_mmdb_bytes, setup_request};
use super::*;

/// What a server answers each request with, and the paths it was asked for.
#[derive(Default)]
struct Served {
    body: StdMutex<Vec<u8>>,
    asked: StdMutex<Vec<String>>,
}

struct Rig {
    engine: Arc<Engine>,
    home: tempfile::TempDir,
    served: Arc<Served>,
    urls: String,
}

async fn answer(listener: TcpListener, served: Arc<Served>) {
    while let Ok((mut stream, _)) = listener.accept().await {
        let mut head = Vec::new();
        while !head.ends_with(b"\r\n\r\n") {
            match stream.read_u8().await {
                Ok(byte) => head.push(byte),
                Err(_) => break,
            }
        }
        let head = String::from_utf8(head).unwrap();
        lock(&served.asked).extend(head.split(' ').nth(1).map(str::to_owned));
        let body = lock(&served.body).clone();
        let head = format!(
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            body.len()
        );
        let _ = stream.write_all(&[head.as_bytes(), &body].concat()).await;
        let _ = stream.shutdown().await;
    }
}

impl Rig {
    async fn new() -> Rig {
        let home = tempfile::tempdir().unwrap();
        let engine = bare_engine();
        engine
            .init_async(home.path().to_str().unwrap(), 0)
            .await
            .unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let at = listener.local_addr().unwrap();
        let served = Arc::new(Served::default());
        tokio::spawn(answer(listener, served.clone()));
        Rig {
            engine,
            home,
            served,
            urls: format!("geox-url: {{geoip: 'http://{at}/dat', mmdb: 'http://{at}/mmdb'}}\n"),
        }
    }

    fn dat(&self) -> std::path::PathBuf {
        self.home.path().join("GeoIP.dat")
    }

    async fn apply(&self, profile: &str) -> Result<(), Failure> {
        let text = format!("mixed-port: 0\n{}{profile}", self.urls);
        std::fs::write(self.home.path().join("config.yaml"), text).unwrap();
        self.engine.host_setup(setup_request()).await
    }

    async fn found(&self, host: &str) -> (Vec<String>, Option<IpAddr>) {
        let target = Address::new(host, 443);
        let found = self.engine.match_route(target, Network::Tcp).await.unwrap();
        (
            found.chains.iter().map(ToString::to_string).collect(),
            found.ip,
        )
    }

    /// The target of the rule that takes a connection to each address.
    async fn targets(&self, hosts: &[&str]) -> Vec<String> {
        let mut targets = Vec::new();
        for host in hosts {
            targets.extend(self.found(host).await.0.pop());
        }
        targets
    }

    /// As [`Self::targets`], once the rule sets have loaded, which an apply does not wait for.
    async fn settled(&self, hosts: &[&str], wanted: &[&str]) {
        let mut targets = Vec::new();
        for _ in 0..200 {
            targets = self.targets(hosts).await;
            if targets == wanted {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        assert_eq!(targets, wanted);
    }

    async fn updated(&self) -> Vec<(&'static str, String, Result<Refresh, Failure>)> {
        let ended = self.engine.geo_update_used().await;
        (ended.into_iter())
            .map(|update| (update.kind, update.file, update.outcome))
            .collect()
    }
}

const NODES: &str = "proxies:\n  - {name: A, type: direct}\n  - {name: B, type: direct}\n  \
                     - {name: C, type: direct}\n  - {name: D, type: direct}\n";

fn with(rules: &str) -> String {
    format!("geodata-mode: true\n{NODES}{rules}")
}

/// Every IPv4 address below 128.0.0.0 is Chinese in it.
fn mmdb() -> Vec<u8> {
    let mut mmdb = minimal_mmdb_bytes();
    mmdb[2] = 17;
    mmdb.splice(22..22, *b"\xe1\x47country\xe1\x48iso_code\x42CN");
    mmdb
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn every_rule_that_names_a_country_reads_the_dat() {
    let rig = Rig::new().await;
    let dat = geoip_dat(&[
        ("private", &["10.0.0.0/8"]),
        ("zkeenip", &["1.2.3.0/24", "2001:db8::/32"]),
        ("refilter", &["5.6.0.0/16", "5.7.0.0/16"]),
        ("only-set", &["8.8.0.0/16"]),
        ("cn", &["9.0.0.0/8"]),
    ]);
    std::fs::write(rig.home.path().join("GEOIP.dat"), dat).unwrap();
    std::fs::write(rig.home.path().join("geoip.metadb"), mmdb()).unwrap();
    rig.apply(&with(
        "rule-providers:\n  set: {type: inline, behavior: classical, payload: ['GEOIP,only-set']}\n\
         sub-rules:\n  sub: ['GEOIP,refilter,B']\n\
         rules:\n  - GEOIP,zkeenip,A,no-resolve\n  - SUB-RULE,(NETWORK,TCP),sub\n  \
         - RULE-SET,set,C\n  - AND,((GEOIP,!CN),(GEOIP,!private)),D\n  - MATCH,DIRECT\n",
    ))
    .await
    .unwrap();
    let hosts = [
        "1.2.3.4",
        "1.2.4.4",
        "2001:db8::1",
        "2001:db9::1",
        "5.7.255.255",
        "5.8.0.0",
        "8.8.8.8",
        "9.9.9.9",
        "10.1.1.1",
    ];
    let wanted = ["A", "D", "A", "D", "B", "D", "C", "DIRECT", "DIRECT"];
    rig.settled(&hosts, &wanted).await;
    assert!(lock(&rig.served.asked).is_empty());
    rig.engine.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_code_the_dat_does_not_have_fails_the_apply_and_is_named() {
    let rig = Rig::new().await;
    std::fs::write(rig.dat(), geoip_dat(&[("cn", &["1.0.0.0/8"])])).unwrap();
    let dns = "dns: {enable: true, nameserver: [127.0.0.1], fallback: [127.0.0.2], \
               fallback-filter: {geoip: true, geoip-code: zkeenip}}\n";
    for profile in [
        "rules: ['GEOIP,zkeenip,A']\n",
        "rules: ['GEOIP,!zkeenip,A']\n",
        dns,
    ] {
        let refused = rig.apply(&with(profile)).await.unwrap_err().to_string();
        assert!(
            refused.contains("country code zkeenip not found in GeoIP.dat"),
            "{profile}: {refused}"
        );
    }
    assert!(lock(&rig.served.asked).is_empty());
    rig.engine.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_dat_that_is_missing_or_damaged_is_downloaded_from_its_own_link() {
    let good = geoip_dat(&[
        ("cn", &["1.0.0.0/8"]),
        ("zkeenip", &["2.0.0.0/8", "3.0.0.0/8"]),
    ]);
    for on_disk in [None, Some(&good[..good.len() - 3]), Some(b"a web page")] {
        let rig = Rig::new().await;
        lock(&rig.served.body).clone_from(&good);
        if let Some(damaged) = on_disk {
            std::fs::write(rig.dat(), damaged).unwrap();
        }
        rig.apply(&with("rules: ['GEOIP,zkeenip,A', 'MATCH,B']\n"))
            .await
            .unwrap();
        assert_eq!(rig.targets(&["2.3.4.5", "1.3.4.5"]).await, ["A", "B"]);
        assert_eq!(*lock(&rig.served.asked), ["/dat"]);
        assert_eq!(std::fs::read(rig.dat()).unwrap(), good);
        rig.engine.shutdown().await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_update_replaces_the_dat_only_with_one_that_serves_the_rules() {
    let rig = Rig::new().await;
    std::fs::write(rig.dat(), geoip_dat(&[("zkeenip", &["1.0.0.0/8"])])).unwrap();
    rig.apply(&with("rules: ['GEOIP,zkeenip,A', 'MATCH,B']\n"))
        .await
        .unwrap();
    let hosts = ["1.1.1.1", "2.2.2.2"];
    assert_eq!(rig.targets(&hosts).await, ["A", "B"]);

    let new = geoip_dat(&[("us", &["7.0.0.0/8"]), ("zkeenip", &["2.0.0.0/8"])]);
    lock(&rig.served.body).clone_from(&new);
    let updated = rig.updated().await;
    let [("GEOIP", file, Ok(Refresh::Updated))] = updated.as_slice() else {
        panic!("{updated:?}");
    };
    assert_eq!(file, "GeoIP.dat");
    assert_eq!(rig.targets(&hosts).await, ["B", "A"]);

    // The last one is damaged in a category no rule names.
    let mut elsewhere = new.clone();
    elsewhere[7] = 0xff;
    let bad = [
        b"a web page".to_vec(),
        new[..new.len() - 1].to_vec(),
        geoip_dat(&[("us", &["1.0.0.0/8"])]),
        elsewhere,
    ];
    for bad in bad {
        lock(&rig.served.body).clone_from(&bad);
        let updated = rig.updated().await;
        assert!(
            matches!(updated.as_slice(), [("GEOIP", _, Err(_))]),
            "{updated:?}"
        );
        assert_eq!(rig.targets(&hosts).await, ["B", "A"]);
        assert_eq!(std::fs::read(rig.dat()).unwrap(), new);
    }
    assert!(lock(&rig.served.asked).iter().all(|path| path == "/dat"));
    rig.engine.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_profile_that_changes_the_mode_moves_to_the_other_file_and_back() {
    let rig = Rig::new().await;
    std::fs::write(rig.dat(), geoip_dat(&[("cn", &["200.0.0.0/8"])])).unwrap();
    std::fs::write(rig.home.path().join("geoip.metadb"), mmdb()).unwrap();
    let rules = "rule-providers:\n  set: {type: inline, behavior: classical, payload: ['GEOIP,cn']}\n\
                 rules: ['RULE-SET,set,A', 'GEOIP,cn,B', 'MATCH,C']\n";
    let by_dat = with(rules);
    let by_mmdb = by_dat.replace("geodata-mode: true", "geodata-mode: false");
    let unsaid = by_dat.replace("geodata-mode: true\n", "");
    for (profile, kind, wanted) in [
        (&unsaid, "MMDB", ["A", "C"]),
        (&by_dat, "GEOIP", ["C", "A"]),
        (&by_mmdb, "MMDB", ["A", "C"]),
        (&by_dat, "GEOIP", ["C", "A"]),
        (&unsaid, "MMDB", ["A", "C"]),
    ] {
        rig.apply(profile).await.unwrap();
        rig.settled(&["1.1.1.1", "200.1.1.1"], &wanted).await;
        let updated: Vec<_> = rig.updated().await.iter().map(|update| update.0).collect();
        assert_eq!(updated, [kind]);
        assert_eq!(rig.engine.geo_kinds(), [kind, "ASN", "GEOSITE"]);
    }
    rig.engine.shutdown().await;
}

/// A DNS server that answers every query for an address with `ip`.
#[expect(clippy::disallowed_methods, reason = "a server outside the core")]
async fn resolves_to(ip: [u8; 4]) -> u16 {
    let socket = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let port = socket.local_addr().unwrap().port();
    tokio::spawn(async move {
        let mut query = [0; 512];
        while let Ok((read, from)) = socket.recv_from(&mut query).await {
            let end = query[12..].iter().position(|&byte| byte == 0).unwrap() + 17;
            let answers = u8::from(query[end - 3] == 1);
            let mut reply = query[..end.min(read)].to_vec();
            reply[2..12].copy_from_slice(&[0x81, 0x80, 0, 1, 0, answers, 0, 0, 0, 0]);
            if answers == 1 {
                reply.extend_from_slice(&[0xc0, 12, 0, 1, 0, 1, 0, 0, 0, 60, 0, 4]);
                reply.extend_from_slice(&ip);
            }
            let _ = socket.send_to(&reply, from).await;
        }
    });
    port
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_fallback_filter_reads_the_dat() {
    let rig = Rig::new().await;
    std::fs::write(rig.dat(), geoip_dat(&[("zkeenip", &["1.0.0.0/8"])])).unwrap();
    let fallback = resolves_to([9, 9, 9, 9]).await;
    for (main, wanted) in [([1, 1, 1, 1], "1.1.1.1"), ([2, 2, 2, 2], "9.9.9.9")] {
        let main = resolves_to(main).await;
        rig.apply(&with(&format!(
            "dns: {{enable: true, nameserver: ['127.0.0.1:{main}'], fallback: ['127.0.0.1:{fallback}'], \
             fallback-filter: {{geoip: true, geoip-code: zkeenip}}}}\n\
             rules: ['IP-CIDR,0.0.0.0/0,A']\n"
        )))
        .await
        .unwrap();
        let (_, ip) = rig.found("name.test").await;
        assert_eq!(ip, Some(wanted.parse().unwrap()));
    }
    rig.engine.shutdown().await;
}
