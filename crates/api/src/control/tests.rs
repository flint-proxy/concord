use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use concord_common::Origin;
use concord_engine::{Engine, EngineConfig, Failure, ProfileSource, SetupRequest};
use concord_platform::NativePlatform;
use concord_proto::types::*;
use concord_test_support::port_to_bind_later;
use futures_util::StreamExt;

use super::{Control, ControlOptions, Reload};
use crate::bus::EventBus;
use crate::stream::{Delivery, EventStream};

mod peer_ports;
mod route;

fn embedded() -> Arc<Control> {
    control_with(ControlOptions::default())
}

fn control_with(options: ControlOptions) -> Arc<Control> {
    let bus = EventBus::new();
    let engine = Engine::new(EngineConfig {
        sink: bus.clone(),
        host: concord_engine::HostProfile::native(),
        platform: Arc::new(NativePlatform::new()),
    });
    Control::new(engine, bus, options)
}

async fn init(control: &Control, home: &Path) {
    control
        .core_init(CoreInitParams {
            home: home.to_str().unwrap().to_string(),
            sdk_int: None,
        })
        .await
        .unwrap();
}

/// A config the engine takes and then fails on: what it was accepted as cannot be saved over a
/// directory.
fn unsavable(home: &Path) -> ConfigApplyParams {
    let profile = home.join("profile.yaml");
    std::fs::write(&profile, "rules:\n  - MATCH,DIRECT\n").unwrap();
    std::fs::create_dir(home.join("accepted.json")).unwrap();
    ConfigApplyParams {
        keep_on_reject: false,
        source: ApplySource::Whole {
            sha256: None,
            path: profile.to_str().unwrap().to_string(),
            setup: ApplySetup::default(),
        },
        generation: None,
    }
}

/// The home's `config.yaml`, applied whole.
fn whole(home: &Path) -> ConfigApplyParams {
    whole_with(home, ApplySetup::default())
}

/// The home's `config.yaml`, applied whole with `setup`.
fn whole_with(home: &Path, setup: ApplySetup) -> ConfigApplyParams {
    ConfigApplyParams {
        keep_on_reject: false,
        source: ApplySource::Whole {
            sha256: None,
            path: home.join("config.yaml").to_str().unwrap().to_string(),
            setup,
        },
        generation: None,
    }
}

fn shown(control: &Control) -> (EngineState, Option<String>) {
    let status = control.state();
    (status.state, status.kind)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_config_the_engine_commits_clears_the_failure() {
    let home = tempfile::tempdir().unwrap();
    let control = embedded();
    init(&control, home.path()).await;
    control
        .config_apply_as(Origin::Host, unsavable(home.path()))
        .await
        .expect_err("what the apply was accepted as cannot be saved over a directory");
    assert_eq!(shown(&control).0, EngineState::Failed);

    std::fs::remove_dir(home.path().join("accepted.json")).unwrap();
    std::fs::write(
        home.path().join("config.yaml"),
        "rules:\n  - MATCH,DIRECT\n",
    )
    .unwrap();
    control
        .config_apply_as(Origin::Host, whole(home.path()))
        .await
        .unwrap();
    assert_eq!(
        shown(&control),
        (EngineState::Configured, None),
        "a config the engine committed left the failure shown"
    );
    control.shutdown().await;
}

async fn states(control: &Control) -> EventStream<EngineStatus> {
    let params = EngineStateParams::default();
    control.engine_state(params).await.unwrap().events
}

async fn next_state(states: &mut EventStream<EngineStatus>) -> EngineState {
    match tokio::time::timeout(Duration::from_secs(10), states.next()).await {
        Ok(Some(Delivery::Event { data, .. })) => data.state,
        _ => panic!("no state arrived"),
    }
}

/// The home is refused before anything is created: above the root on Unix, no path on Windows.
async fn fail_init(control: &Control) {
    let params = CoreInitParams {
        home: "/../\0".into(),
        sdk_int: None,
    };
    control.core_init(params).await.unwrap_err();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_shutdown_takes_back_the_failure_of_the_first_init() {
    let control = embedded();
    let mut states = states(&control).await;
    fail_init(&control).await;
    assert_eq!(next_state(&mut states).await, EngineState::Failed);
    control.shutdown().await;
    assert_eq!(next_state(&mut states).await, EngineState::Created);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_failed_init_of_a_closed_core_shows_failed_until_one_succeeds() {
    let home = tempfile::tempdir().unwrap();
    let control = embedded();
    init(&control, home.path()).await;
    control.shutdown().await;
    let mut states = states(&control).await;
    fail_init(&control).await;
    assert_eq!(next_state(&mut states).await, EngineState::Failed);
    init(&control, home.path()).await;
    assert_eq!(next_state(&mut states).await, EngineState::Initialized);
    control.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn core_info_shows_a_fault_that_came_up_after_the_apply() {
    let home = tempfile::tempdir().unwrap();
    let control = embedded();
    init(&control, home.path()).await;
    std::fs::write(
        home.path().join("config.yaml"),
        "rules:\n  - MATCH,DIRECT\n",
    )
    .unwrap();
    control
        .config_apply_as(Origin::Host, whole(home.path()))
        .await
        .unwrap();
    assert!(control.info().engine.faults.is_empty());
    control.engine.leave_fault(concord_engine::ServiceFault {
        service: concord_engine::Service::Mesh,
        address: String::new(),
        kind: std::io::ErrorKind::Other,
        message: "the node did not start".into(),
    });
    assert_eq!(control.info().engine.faults.len(), 1);
    control.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_patch_the_engine_refuses_leaves_the_log_level() {
    let home = tempfile::tempdir().unwrap();
    let control = embedded();
    init(&control, home.path()).await;
    std::fs::write(
        home.path().join("config.yaml"),
        "mixed-port: 0\nrules:\n  - MATCH,DIRECT\n",
    )
    .unwrap();
    control
        .config_apply_as(Origin::Host, whole(home.path()))
        .await
        .unwrap();
    let level = control.bus.gate().level();

    control
        .config_patch(ConfigPatchParams {
            log_level: Some(LogLevel::Debug),
            allow_lan: Some(true),
            lan_allowed_ips: Some(vec!["not-a-prefix".into()]),
            ..ConfigPatchParams::default()
        })
        .await
        .expect_err("the LAN list does not parse");
    assert_eq!(control.bus.gate().level(), level);
    assert!(
        !control.engine.general().await.unwrap().allow_lan,
        "the valid half of a refused patch took effect"
    );

    control
        .config_patch(ConfigPatchParams {
            log_level: Some(LogLevel::Debug),
            ..ConfigPatchParams::default()
        })
        .await
        .unwrap();
    assert_eq!(control.bus.gate().level(), concord_common::LogLevel::Debug);
    control.shutdown().await;
}

/// Asks the DNS listener for one name, which takes an address of the fake-IP pool.
#[expect(clippy::disallowed_methods, reason = "a client outside the core")]
fn ask_one_name(dns: u16) {
    let socket = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
    socket
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    let query = b"\0\x01\x01\0\0\x01\0\0\0\0\0\0\x07example\x03com\0\0\x01\0\x01";
    socket.send_to(query, ("127.0.0.1", dns)).unwrap();
    socket
        .recv(&mut [0; 512])
        .expect("the DNS listener did not answer");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_reload_publishes_its_new_secret_before_the_old_fake_ip_saver_writes() {
    let home = tempfile::tempdir().unwrap();
    let dns = port_to_bind_later();
    let profile = |secret: &str, level: &str| {
        format!(
            "secret: {secret}\nlog-level: {level}\nprofile:\n  store-fake-ip: true\n\
             dns:\n  enable: true\n  listen: 127.0.0.1:{dns}\n  enhanced-mode: fake-ip\n  \
             fake-ip-range: 198.18.0.1/16\n  nameserver: ['127.0.0.1:1']\n"
        )
    };
    let config = home.path().join("config.yaml");
    std::fs::write(&config, profile("old", "info")).unwrap();
    let control = control_with(ControlOptions {
        profile_controller: true,
        ..ControlOptions::default()
    });
    init(&control, home.path()).await;
    control
        .reload_profile_as(Origin::Host, Reload::Started)
        .await
        .unwrap();
    control.engine_start(Default::default()).await.unwrap();
    ask_one_name(dns);
    let cache = home.path().join("fake-ip.cache");
    assert!(
        !cache.exists(),
        "the saver wrote before it was told to stop"
    );

    std::fs::write(&config, profile("new", "debug")).unwrap();
    let settings = control.external_controller();
    // Publishing the next settings waits for this borrow, and the commit waits with it.
    let held = settings.borrow();
    let reloading = tokio::spawn({
        let control = control.clone();
        async move {
            control
                .reload_profile_as(Origin::Host, Reload::Started)
                .await
        }
    });
    // `settle` sets the log level just before it publishes. The poll leaves the runtime's
    // timers alone, which the worker blocked on the borrow may leave unfired.
    let deadline = Instant::now() + Duration::from_secs(30);
    while control.bus.gate().level() != concord_common::LogLevel::Debug {
        assert!(Instant::now() < deadline, "the reload never settled");
        std::thread::sleep(Duration::from_millis(1));
    }
    assert!(
        !cache.exists(),
        "the old saver wrote before the new secret was published"
    );
    drop(held);
    reloading.await.unwrap().unwrap();
    assert_eq!(settings.borrow().secret, "new");
    assert!(cache.exists(), "the old saver never wrote");
    control.shutdown().await;
}

#[tokio::test]
async fn config_fence_and_generation_enforce_monotonic_order() {
    let home = tempfile::tempdir().unwrap();
    let control = control_with(ControlOptions::default());
    init(&control, home.path()).await;
    let config_path = home.path().join("config.yaml");
    std::fs::write(&config_path, "mixed-port: 0\nrules:\n  - MATCH,DIRECT\n").unwrap();
    let whole = |generation| ConfigApplyParams {
        keep_on_reject: false,
        source: ApplySource::Whole {
            path: config_path.to_string_lossy().into_owned(),
            sha256: None,
            setup: ApplySetup::default(),
        },
        generation,
    };

    control
        .config_apply_as(Origin::Host, whole(Some(2)))
        .await
        .unwrap();

    let stale = control
        .config_apply_as(Origin::Host, whole(Some(2)))
        .await
        .expect_err("duplicate generation must be refused");
    assert!(
        stale.message.contains("stale generation 2 ≤ 2"),
        "unexpected error: {}",
        stale.message
    );

    let fenced = control
        .config_fence(ConfigFenceParams { generation: 5 })
        .await
        .unwrap();
    assert_eq!(fenced.applied, 2);
    assert_eq!(fenced.fenced, 5);

    let below_fence = control
        .config_patch(ConfigPatchParams {
            log_level: Some(LogLevel::Debug),
            generation: Some(4),
            ..ConfigPatchParams::default()
        })
        .await
        .expect_err("generation below fence must be refused");
    assert!(
        below_fence.message.contains("stale generation 4 < 5"),
        "unexpected error: {}",
        below_fence.message
    );

    control
        .config_patch(ConfigPatchParams {
            log_level: Some(LogLevel::Debug),
            generation: Some(5),
            ..ConfigPatchParams::default()
        })
        .await
        .unwrap();
    assert_eq!(
        control
            .config_fence(ConfigFenceParams { generation: 5 })
            .await
            .unwrap()
            .applied,
        5
    );

    // Unnumbered apply resets applied to 0 (matching libmihomo's configgen.go).
    control
        .config_apply_as(Origin::Host, whole(None))
        .await
        .unwrap();
    assert_eq!(
        control
            .config_fence(ConfigFenceParams { generation: 0 })
            .await
            .unwrap()
            .applied,
        0
    );

    control.shutdown().await;
}

#[tokio::test]
async fn config_fence_never_confirms_a_rejected_generation_whose_caller_is_gone() {
    let home = tempfile::tempdir().unwrap();
    let control = control_with(ControlOptions::default());
    init(&control, home.path()).await;
    let path = home.path().join("config.yaml");
    std::fs::write(&path, "rules:\n  - MATCH,NOWHERE\n").unwrap();
    let ticket = control.life_ticket().unwrap();
    let on_committed = control.on_committed(ticket, Some(7), None);
    let request = SetupRequest {
        source: ProfileSource::Whole {
            path: path.to_str().unwrap().to_string(),
            sha256: None,
        },
        selected: Default::default(),
        options: Default::default(),
    };
    // What a dropped `config.apply` leaves behind: the commit's own callback and nothing after it.
    let rejected = control
        .engine
        .setup(
            ticket,
            Origin::Host,
            request,
            None,
            Some(on_committed),
            Default::default(),
        )
        .await;
    assert!(matches!(rejected, Err(Failure::ConfigRejected { .. })));
    let fence = control
        .config_fence(ConfigFenceParams { generation: 7 })
        .await
        .unwrap();
    assert_eq!((fence.applied, fence.fenced), (0, 7));
    control.shutdown().await;
}

#[tokio::test]
async fn a_request_of_an_earlier_lifetime_leaves_the_fence_alone() {
    let home = tempfile::tempdir().unwrap();
    std::fs::write(
        home.path().join("config.yaml"),
        "rules:\n  - MATCH,DIRECT\n",
    )
    .unwrap();
    let control = embedded();
    init(&control, home.path()).await;
    let old = control.life_ticket().unwrap();
    let mut numbered = whole(home.path());
    numbered.generation = Some(3);
    control
        .config_apply_as(Origin::Host, numbered)
        .await
        .unwrap();
    control.shutdown().await;
    let ended = control
        .config_fence(ConfigFenceParams { generation: 4 })
        .await
        .unwrap();
    assert_eq!(ended.applied, 0);

    init(&control, home.path()).await;
    assert!(control.gate_for(old).await.is_err());
    let current = control.life_ticket().unwrap();
    assert!(control.gate_for(current).await.is_ok());
    control.shutdown().await;
}
