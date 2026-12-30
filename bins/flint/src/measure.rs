use std::net::IpAddr;
use std::time::Duration;

use concord_engine::{Engine, LinkError, NodeLink};
use http::Method;
use tokio::time::Instant;

use crate::frame::{Exit, Measure};
use crate::say::Say;
use crate::server;

const SAMPLES: usize = 3;
const BODY_LIMIT: u64 = 16 << 10;

/// The first request pays for the handshakes; the answer is the middle of the ones after it, over
/// the same connection, in milliseconds.
pub async fn delay(engine: &Engine, asked: Measure) -> Result<u64, Say> {
    let work = async |link: &mut NodeLink| {
        link.request(Method::HEAD, BODY_LIMIT).await?;
        let mut samples = [Duration::ZERO; SAMPLES];
        for sample in &mut samples {
            let started = Instant::now();
            link.request(Method::HEAD, BODY_LIMIT).await?;
            *sample = started.elapsed();
        }
        samples.sort_unstable();
        let middle = samples.get(SAMPLES / 2).copied().unwrap_or_default();
        // Zero would read as no answer.
        Ok(u64::try_from(middle.as_millis()).unwrap_or(u64::MAX).max(1))
    };
    through(engine, asked, work).await
}

pub async fn exit(engine: &Engine, asked: Measure) -> Result<Exit, Say> {
    let work = async |link: &mut NodeLink| link.request(Method::GET, BODY_LIMIT).await;
    let answer = through(engine, asked, work).await?;
    let exit = parse_trace(&String::from_utf8_lossy(&answer.body));
    exit.filter(|_| answer.status == 200)
        .ok_or(Say::NoAddress(answer.status))
}

async fn through<T>(
    engine: &Engine,
    asked: Measure,
    work: impl AsyncFnOnce(&mut NodeLink) -> Result<T, LinkError>,
) -> Result<T, Say> {
    if let Some(why) = server::refusal(&asked.proxy) {
        return Err(Say::ServerRefused(why));
    }
    let deadline = Instant::now() + Duration::from_millis(asked.timeout_ms);
    let whole = async {
        let mut link = engine
            .link_through(asked.proxy, &asked.url, deadline)
            .await?;
        work(&mut link).await
    };
    match tokio::time::timeout_at(deadline, whole).await {
        Ok(Ok(done)) => Ok(done),
        Ok(Err(LinkError::Node(why))) => Err(Say::ServerRefused(why)),
        Ok(Err(err)) if Instant::now() < deadline => Err(Say::Other(err.to_string())),
        Ok(Err(_)) | Err(_) => Err(Say::NoAnswer(asked.timeout_ms)),
    }
}

fn parse_trace(body: &str) -> Option<Exit> {
    let field = |name: &str| {
        let mut lines = body.lines().filter_map(|line| line.trim().split_once('='));
        lines.find(|(key, _)| *key == name).map(|(_, value)| value)
    };
    let ip: IpAddr = field("ip")?.parse().ok()?;
    // XX and T1 mean the country is not known.
    let country = field("loc").filter(|code| code.len() == 2 && !matches!(*code, "XX" | "T1"));
    Some(Exit {
        ip: ip.to_string(),
        country: country.unwrap_or_default().to_ascii_uppercase(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_trace_page_gives_the_address_and_a_known_country() {
        let exit = |ip: &str, country: &str| {
            Some(Exit {
                ip: ip.into(),
                country: country.into(),
            })
        };
        for (body, read) in [
            (
                "fl=1f2\nip=203.0.113.7\nts=1\nloc=nl\n",
                exit("203.0.113.7", "NL"),
            ),
            ("ip=2001:db8::1\r\nloc=XX\r\n", exit("2001:db8::1", "")),
            ("<html>blocked</html>", None),
            ("ip=not-an-address\nloc=NL\n", None),
        ] {
            assert_eq!(parse_trace(body), read, "{body:?}");
        }
    }
}
