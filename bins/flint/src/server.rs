//! Whether this core runs a server exactly as Flint describes it.

use std::str::FromStr;

use concord_config::proxy::{ProxyKind, deprecated_fingerprint};
use concord_config::{Capabilities, Map, parse_proxy};
use concord_tls::ClientFingerprint;
use serde_json::Value;

/// Why the server may not run. The engine keeps a node it cannot run as unavailable and passes over
/// a key it does not know; Flint promises never to connect without a setting it was given.
pub fn refusal(proxy: &Map) -> Option<String> {
    let def = match parse_proxy(proxy, &Capabilities::full()) {
        Ok(def) => def,
        Err(err) => return Some(err.to_string()),
    };
    if let ProxyKind::Unavailable(why) = &def.kind {
        return Some(why.reason.to_string());
    }
    if let Some(ignored) = def.ignored.first() {
        return Some(ignored.to_string());
    }
    let download = proxy
        .get("xhttp-opts")
        .and_then(|opts| opts.get("download-settings"))
        .and_then(Value::as_object);
    [Some(proxy), download]
        .into_iter()
        .flatten()
        .filter_map(|side| side.get("client-fingerprint")?.as_str())
        .find(|name| !is_known(name))
        .map(|name| format!("this core has no fingerprint {name}"))
}

fn is_known(fingerprint: &str) -> bool {
    matches!(fingerprint, "" | "none")
        || deprecated_fingerprint(fingerprint).is_some()
        || ClientFingerprint::from_str(fingerprint).is_ok()
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn vless(extra: Value) -> Map {
        let mut proxy = json!({
            "name": "n", "type": "vless", "server": "a.example", "port": 443,
            "uuid": "11111111-2222-3333-4444-555555555555", "udp": true, "tls": true,
        });
        let map = proxy.as_object_mut().unwrap();
        map.extend(extra.as_object().unwrap().clone());
        map.clone()
    }

    #[test]
    fn the_fingerprints_flint_writes_are_known() {
        for name in [
            "chrome155",
            "firefox",
            "firefox120",
            "safari",
            "ios",
            "android",
            "edge",
            "qq",
            "360",
            "random",
            "randomized",
        ] {
            assert_eq!(
                refusal(&vless(json!({"client-fingerprint": name}))),
                None,
                "{name}"
            );
        }
    }

    #[test]
    fn what_the_engine_would_pass_over_is_refused_by_name() {
        for (extra, named) in [
            (json!({"client-fingerprint": "chrome999"}), "chrome999"),
            (
                json!({"network": "xhttp", "xhttp-opts": {"path": "/",
                    "download-settings": {"client-fingerprint": "chrome999"}}}),
                "chrome999",
            ),
            (json!({"no-such-key": 1}), "no-such-key"),
            (json!({"network": "mkcp"}), "mkcp"),
            (json!({"type": "sudoku"}), "sudoku"),
        ] {
            let why = refusal(&vless(extra)).unwrap_or_default();
            assert!(why.contains(named), "{named}: {why:?}");
        }
    }
}
