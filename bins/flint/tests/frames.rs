//! The program as Flint runs it: a child with frames on its input and answers on descriptor 3.
#![cfg(unix)]
#![allow(
    clippy::disallowed_methods,
    reason = "the client and the servers are the test's own, not the core's dials"
)]

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{Ipv4Addr, TcpListener, TcpStream};
use std::os::fd::AsRawFd;
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Child, ChildStdin, Command, ExitStatus, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use concord_test_support::port_to_bind_later;
use serde_json::{Value, json};

const BINARY: &str = env!("CARGO_BIN_EXE_concord-flint");
const TRACE: &str = "h=trace\nip=203.0.113.7\nloc=nl\n";

struct Core {
    child: Child,
    input: Option<ChildStdin>,
    answers: BufReader<std::io::PipeReader>,
}

impl Core {
    fn start(home: &Path, extra: &[&str]) -> Core {
        let (answers, verdicts) = std::io::pipe().unwrap();
        let descriptor = verdicts.as_raw_fd();
        let mut command = Command::new(BINARY);
        command.arg("-home").arg(home).args(["-verdicts", "3"]);
        command
            .args(extra)
            .stdin(Stdio::piped())
            .stdout(Stdio::null());
        // SAFETY: `dup2` is async-signal-safe, and `verdicts` stays open until the child runs.
        #[allow(unsafe_code, reason = "std hands a child no descriptor past the third")]
        unsafe {
            command.pre_exec(move || match libc::dup2(descriptor, 3) {
                3 => Ok(()),
                _ => Err(std::io::Error::last_os_error()),
            });
        }
        let mut child = command.spawn().unwrap();
        Core {
            input: child.stdin.take(),
            child,
            answers: BufReader::new(answers),
        }
    }

    fn ask(&mut self, kind: u8, body: &[u8]) -> Value {
        let mut frame = (body.len() as u32 + 1).to_be_bytes().to_vec();
        frame.push(kind);
        frame.extend_from_slice(body);
        self.input.as_mut().unwrap().write_all(&frame).unwrap();
        let mut line = String::new();
        self.answers.read_line(&mut line).unwrap();
        serde_json::from_str(&line).unwrap()
    }

    fn config(&mut self, config: &Value) -> Value {
        self.ask(b'c', config.to_string().as_bytes())
    }

    fn ended_within(&mut self, within: Duration) -> Option<ExitStatus> {
        let deadline = Instant::now() + within;
        while Instant::now() < deadline {
            if let Some(status) = self.child.try_wait().unwrap() {
                return Some(status);
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        None
    }
}

impl Drop for Core {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// What the sites behind the proxy saw.
#[derive(Default)]
struct Seen {
    connections: AtomicUsize,
    requests: AtomicUsize,
}

/// A SOCKS5 server that answers every connection itself, as a site that keeps it open.
fn socks_server() -> (u16, Arc<Seen>) {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let port = listener.local_addr().unwrap().port();
    let seen = Arc::new(Seen::default());
    let counted = seen.clone();
    std::thread::spawn(move || {
        for stream in listener.incoming().map_while(Result::ok) {
            let seen = counted.clone();
            std::thread::spawn(move || serve_socks(stream, &seen));
        }
    });
    (port, seen)
}

fn serve_socks(mut stream: TcpStream, seen: &Seen) -> std::io::Result<()> {
    let mut head = [0; 2];
    stream.read_exact(&mut head)?;
    stream.read_exact(&mut vec![0; head[1].into()])?;
    stream.write_all(&[5, 0])?;
    let mut request = [0; 5];
    stream.read_exact(&mut request)?;
    // A name of that length, or the rest of an IPv4 address; then the port.
    let rest = if request[3] == 3 {
        usize::from(request[4])
    } else {
        3
    };
    stream.read_exact(&mut vec![0; rest + 2])?;
    stream.write_all(&[5, 0, 0, 1, 0, 0, 0, 0, 0, 0])?;
    seen.connections.fetch_add(1, Ordering::SeqCst);
    let mut input = BufReader::new(stream.try_clone()?);
    loop {
        let mut line = String::new();
        let mut lines = Vec::new();
        while input.read_line(&mut line)? > 2 {
            lines.push(std::mem::take(&mut line));
        }
        let Some(first) = lines.first() else {
            return Ok(());
        };
        seen.requests.fetch_add(1, Ordering::SeqCst);
        let body = if first.starts_with("HEAD") { "" } else { TRACE };
        let length = TRACE.len();
        write!(
            stream,
            "HTTP/1.1 200 OK\r\nContent-Length: {length}\r\n\r\n{body}"
        )?;
    }
}

fn socks(name: &str, port: u16) -> Value {
    json!({"name": name, "type": "socks5", "server": "127.0.0.1", "port": port})
}

/// The config Flint makes for the local port, but for the server's type.
fn config(port: u16, server: Value) -> Value {
    json!({
        "mode": "rule", "log-level": "warning", "allow-lan": false, "bind-address": "127.0.0.1",
        "mixed-port": port, "geo-auto-update": false, "dns": {"enable": false},
        "profile": {"store-selected": false, "store-fake-ip": false},
        "proxy-groups": [{"name": "PROXY", "type": "select", "proxies": [server["name"]]}],
        "proxies": [server],
        "rules": ["DOMAIN,blocked.example,REJECT", "MATCH,PROXY"],
    })
}

fn measure(server: Value, extra: Value) -> Vec<u8> {
    let mut asked =
        json!({"proxy": server, "url": "http://site.example/trace", "timeout_ms": 5000});
    asked
        .as_object_mut()
        .unwrap()
        .extend(extra.as_object().unwrap().clone());
    asked.to_string().into_bytes()
}

/// Asks a site through the core's port and leaves the connection open.
fn visit(port: u16) -> TcpStream {
    let mut stream = TcpStream::connect((Ipv4Addr::LOCALHOST, port)).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    stream
        .write_all(b"CONNECT site.example:443 HTTP/1.1\r\nHost: site.example:443\r\n\r\n")
        .unwrap();
    let mut input = BufReader::new(stream.try_clone().unwrap());
    let mut line = String::new();
    input.read_line(&mut line).unwrap();
    assert!(line.contains(" 200 "), "{line}");
    while input.read_line(&mut line).unwrap() > 2 {}
    stream
}

fn error(answer: &Value) -> &str {
    answer["error"].as_str().unwrap_or_default()
}

#[test]
fn a_config_opens_the_port_and_its_connections_are_shown_and_closed() {
    let home = tempfile::tempdir().unwrap();
    let (server, _) = socks_server();
    let port = port_to_bind_later();
    let mut core = Core::start(home.path(), &[]);
    assert_eq!(core.config(&config(port, socks("far", server))), json!({}));
    assert!(
        !home.path().join("config.yaml").exists(),
        "a login stays on disk"
    );

    let mut open = visit(port);
    open.write_all(b"GET / HTTP/1.1\r\n\r\n").unwrap();
    let mut answered = [0; 16];
    open.read_exact(&mut answered).unwrap();
    let stats = &core.ask(b's', b"")["stats"];
    assert_eq!(stats["open"], 1);
    let shown = &stats["connections"][0];
    for (key, value) in [
        ("host", json!("site.example")),
        ("port", json!(443)),
        ("network", json!("tcp")),
        ("via", json!("far")),
        ("rule", json!("Match")),
    ] {
        assert_eq!(shown[key], value, "{shown}");
    }
    assert!(stats["upTotal"].as_u64().unwrap() > 0 && stats["downTotal"].as_u64().unwrap() > 0);

    let id = shown["id"].as_str().unwrap().to_owned();
    // The form Flint's helper lets through.
    assert!(
        id.len() >= 8 && id.chars().all(|c| c.is_ascii_hexdigit() || c == '-'),
        "{id}"
    );
    assert_eq!(core.ask(b'k', id.as_bytes()), json!({}));
    let mut rest = Vec::new();
    let _ = open.read_to_end(&mut rest);
    assert_eq!(
        error(&core.ask(b'k', id.as_bytes())),
        "the connection is gone already"
    );
    assert_eq!(error(&core.ask(b'?', b"")), "unknown frame");
}

#[test]
fn a_refused_config_leaves_the_running_one_and_says_why() {
    let home = tempfile::tempdir().unwrap();
    let (server, _) = socks_server();
    let port = port_to_bind_later();
    let mut core = Core::start(home.path(), &["-lang", "ru"]);
    assert_eq!(core.config(&config(port, socks("far", server))), json!({}));

    let mut unknown = socks("odd", server);
    unknown["type"] = json!("sudoku");
    let set_aside = core.config(&config(port, unknown));
    assert!(
        error(&set_aside).starts_with("ядро не приняло сервер: "),
        "{set_aside}"
    );
    let mut extra = socks("extra", server);
    extra["no-such-key"] = json!(1);
    assert!(error(&core.config(&config(port, extra))).contains("no-such-key"));
    let mut rules = config(port, socks("far", server));
    rules["rules"] = json!(["MATCH,NOWHERE"]);
    assert!(error(&core.config(&rules)).starts_with("ядро не приняло конфигурацию: "));
    let taken = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let busy = config(taken.local_addr().unwrap().port(), socks("far", server));
    assert!(error(&core.config(&busy)).starts_with("ядро не приняло конфигурацию: "));

    drop(visit(port));
    let moved = port_to_bind_later();
    assert_eq!(core.config(&config(moved, socks("far", server))), json!({}));
    drop(visit(moved));
    assert!(TcpStream::connect((Ipv4Addr::LOCALHOST, port)).is_err());
}

#[test]
fn a_server_outside_the_config_is_measured_over_one_connection() {
    let home = tempfile::tempdir().unwrap();
    let (running, unasked) = socks_server();
    let (other, seen) = socks_server();
    let mut core = Core::start(home.path(), &[]);
    let port = port_to_bind_later();
    assert_eq!(core.config(&config(port, socks("far", running))), json!({}));

    let delay = core.ask(b'd', &measure(socks("other", other), json!({})));
    assert!(delay["delay"].as_u64().is_some_and(|ms| ms >= 1), "{delay}");
    assert_eq!(seen.connections.load(Ordering::SeqCst), 1);
    assert_eq!(seen.requests.load(Ordering::SeqCst), 4);
    let exit = core.ask(b'x', &measure(socks("other", other), json!({})));
    assert_eq!(
        exit,
        json!({"exit": {"ip": "203.0.113.7", "country": "NL"}})
    );
    assert_eq!(unasked.connections.load(Ordering::SeqCst), 0);
    assert_eq!(core.ask(b's', b"")["stats"]["open"], 0);
}

#[test]
fn a_server_that_does_not_answer_fails_by_the_deadline_in_the_language_asked() {
    let home = tempfile::tempdir().unwrap();
    let silent = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let port = silent.local_addr().unwrap().port();
    let mut core = Core::start(home.path(), &[]);
    let local = port_to_bind_later();
    assert_eq!(core.config(&config(local, socks("far", port))), json!({}));
    let started = Instant::now();
    let asked = measure(socks("far", port), json!({"timeout_ms": 300, "lang": "ru"}));
    assert_eq!(error(&core.ask(b'd', &asked)), "нет ответа за 300 мс");
    assert!(started.elapsed() < Duration::from_secs(3));
}

#[test]
fn a_closed_input_ends_the_core_even_at_work() {
    let silent = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let server = silent.local_addr().unwrap().port();
    for busy in [false, true] {
        let home = tempfile::tempdir().unwrap();
        let port = port_to_bind_later();
        let mut core = Core::start(home.path(), &[]);
        assert_eq!(core.config(&config(port, socks("far", server))), json!({}));
        if busy {
            let body = measure(socks("far", server), json!({"timeout_ms": 60000}));
            let mut frame = (body.len() as u32 + 1).to_be_bytes().to_vec();
            frame.push(b'd');
            frame.extend(body);
            core.input.as_mut().unwrap().write_all(&frame).unwrap();
            silent.accept().unwrap();
        }
        drop(core.input.take());
        // Flint's supervisor kills it after 5 seconds.
        let status = core.ended_within(Duration::from_millis(4500));
        assert!(
            status.is_some_and(|status| status.success()),
            "busy {busy}: {status:?}"
        );
        assert!(TcpStream::connect((Ipv4Addr::LOCALHOST, port)).is_err());
    }
}

fn once(mode: &str, input: &[u8]) -> Value {
    let mut child = Command::new(BINARY)
        .arg(mode)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(input).unwrap();
    let output = child.wait_with_output().unwrap();
    assert!(output.status.success());
    let text = String::from_utf8(output.stdout).unwrap();
    assert_eq!(text.lines().count(), 1, "{text}");
    serde_json::from_str(&text).unwrap()
}

#[test]
fn the_one_shot_modes_answer_on_standard_output_alone() {
    let (server, _) = socks_server();
    let delay = once("-delay", &measure(socks("n", server), json!({})));
    assert!(delay["delay"].as_u64().is_some(), "{delay}");
    let exit = once("-exit", &measure(socks("n", server), json!({})));
    assert_eq!(exit["exit"]["ip"], "203.0.113.7");
    let refused = once(
        "-delay",
        &measure(json!({"name": "n", "type": "sudoku"}), json!({})),
    );
    assert!(
        error(&refused).starts_with("the core refused the server: "),
        "{refused}"
    );
    assert!(error(&once("-exit", b"nonsense")).starts_with("bad request: "));

    let version = once("-version", b"");
    assert_eq!(
        (&version["line"], &version["api"]),
        (&json!("concord"), &json!(1))
    );
    let keys: Vec<_> = version.as_object().unwrap().keys().collect();
    assert_eq!(keys, ["build", "api", "serial", "line", "mihomo"]);
}
