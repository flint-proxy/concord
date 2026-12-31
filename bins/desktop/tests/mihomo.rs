//! What a script that starts `mihomo` sees when this executable is in its place.
#![cfg(unix)]
#![allow(
    clippy::disallowed_methods,
    reason = "the clients and the origin are the test's own, not the core's dials"
)]

use std::io::{Cursor, Read, Write};
use std::net::{Ipv4Addr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration, Instant};

use concord_test_support::geo::geoip_dat;
use concord_test_support::port_to_bind_later;

const BINARY: &str = env!("CARGO_BIN_EXE_concord");

fn installed_as_mihomo(dir: &Path) -> PathBuf {
    let path = dir.join("mihomo");
    std::os::unix::fs::symlink(BINARY, &path).unwrap();
    path
}

fn command(program: &Path) -> Command {
    let mut command = Command::new(program);
    for (name, _) in std::env::vars_os() {
        if name.to_string_lossy().starts_with("CLASH_") {
            command.env_remove(name);
        }
    }
    command.stdin(Stdio::null());
    command
}

fn text(output: &Output) -> String {
    let both = [output.stdout.as_slice(), output.stderr.as_slice()].concat();
    String::from_utf8(both).unwrap()
}

struct Running(Child);

impl Drop for Running {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn start(command: &mut Command) -> Running {
    Running(
        command
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap(),
    )
}

fn until<T>(what: &str, mut attempt: impl FnMut() -> Option<T>) -> T {
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        if let Some(done) = attempt() {
            return done;
        }
        assert!(Instant::now() < deadline, "{what}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn get(port: u16, method: &str, path: &str) -> Option<String> {
    ask(port, method, path, "")
}

fn ask(port: u16, method: &str, path: &str, body: &str) -> Option<String> {
    let mut stream = TcpStream::connect((Ipv4Addr::LOCALHOST, port)).ok()?;
    stream
        .set_read_timeout(Some(Duration::from_secs(20)))
        .unwrap();
    write!(
        stream,
        "{method} {path} HTTP/1.1\r\nHost: a\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{body}",
        body.len()
    )
    .ok()?;
    let mut answer = String::new();
    stream.read_to_string(&mut answer).ok()?;
    Some(answer)
}

fn origin(bodies: Vec<Vec<u8>>) -> u16 {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let port = listener.local_addr().unwrap().port();
    std::thread::spawn(move || {
        let mut bodies = bodies.into_iter().peekable();
        let mut body = Vec::new();
        for stream in listener.incoming() {
            let mut stream = stream.unwrap();
            let mut request = [0; 4096];
            let _ = stream.read(&mut request);
            if let Some(next) = bodies.next() {
                body = next;
            }
            let head = format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n", body.len());
            let _ = stream.write_all(&[head.as_bytes(), &body].concat());
        }
    });
    port
}

fn zipped(files: &[(&str, &str)]) -> Vec<u8> {
    let mut zip = zip::ZipWriter::new(Cursor::new(Vec::new()));
    let options = zip::write::SimpleFileOptions::default();
    for (name, content) in files {
        zip.start_file(*name, options).unwrap();
        zip.write_all(content.as_bytes()).unwrap();
    }
    zip.finish().unwrap().into_inner()
}

fn tarred(files: &[(&str, &str)]) -> Vec<u8> {
    let packed = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
    let mut tar = tar::Builder::new(packed);
    for (name, content) in files {
        let mut header = tar::Header::new_gnu();
        header.set_size(content.len() as u64);
        header.set_mode(0o644);
        tar.append_data(&mut header, name, content.as_bytes())
            .unwrap();
    }
    tar.into_inner().unwrap().finish().unwrap()
}

#[test]
fn the_version_is_where_scripts_look_for_it() {
    let dir = tempfile::tempdir().unwrap();
    let output = command(&installed_as_mihomo(dir.path()))
        .arg("-v")
        .output()
        .unwrap();
    assert!(output.status.success());
    let printed = text(&output);
    let line = printed
        .lines()
        .find(|line| line.contains("Mihomo"))
        .unwrap();
    let version = line.split(' ').nth(2).unwrap();
    let digits = version.strip_prefix('v').unwrap();
    assert!(digits.starts_with(|c: char| c.is_ascii_digit()), "{line}");
    assert!(line.contains("Concord"), "{line}");
}

#[test]
fn a_profile_is_tested_in_the_home_the_environment_names() {
    let dir = tempfile::tempdir().unwrap();
    let mihomo = installed_as_mihomo(dir.path());
    let profile = dir.path().join("config.yaml");
    std::fs::write(&profile, "mixed-port: 0\nrules: ['MATCH,DIRECT']\n").unwrap();
    let test = || {
        let mut command = command(&mihomo);
        command.arg("-t").env("CLASH_HOME_DIR", dir.path());
        command.output().unwrap()
    };
    let output = test();
    assert!(output.status.success(), "{}", text(&output));
    let wanted = format!(
        "configuration file {} test is successful",
        profile.display()
    );
    assert!(text(&output).contains(&wanted), "{}", text(&output));

    for wrong in ["rules: ['NOT-A-RULE,x']\n", ""] {
        std::fs::write(&profile, wrong).unwrap();
        let output = test();
        assert_eq!(output.status.code(), Some(1), "{}", text(&output));
        assert!(text(&output).contains("test failed"), "{}", text(&output));
    }
}

#[test]
fn a_profile_named_by_a_file_leaves_the_one_in_the_home_alone() {
    let dir = tempfile::tempdir().unwrap();
    let port = port_to_bind_later();
    let kept = "# the owner's own\nmixed-port: 0\n";
    std::fs::write(dir.path().join("config.yaml"), kept).unwrap();
    let other = dir.path().join("other.yaml");
    std::fs::write(&other, format!("external-controller: 127.0.0.1:{port}\n")).unwrap();
    let mut started = command(&installed_as_mihomo(dir.path()));
    started.arg("-d").arg(dir.path()).arg("-f").arg(&other);
    let _core = start(&mut started);
    let answer = until("the controller answers", || get(port, "GET", "/version"));
    assert!(answer.contains("\"meta\":true"), "{answer}");
    let config = || std::fs::read_to_string(dir.path().join("config.yaml")).unwrap();
    assert_eq!(config(), kept);

    let profile =
        format!("{{\"payload\": \"external-controller: 127.0.0.1:{port}\\nmode: global\"}}");
    let answer = ask(port, "PUT", "/configs?force=true", &profile).unwrap();
    assert!(answer.starts_with("HTTP/1.1 204"), "{answer}");
    let answer = get(port, "GET", "/configs").unwrap();
    assert!(answer.contains("\"mode\":\"global\""), "{answer}");
    assert_eq!(
        config(),
        kept,
        "a dashboard's profile was written over the owner's"
    );
}

#[test]
fn a_first_start_has_a_profile_and_a_linked_one_is_followed() {
    let dir = tempfile::tempdir().unwrap();
    let mihomo = installed_as_mihomo(dir.path());
    let home = dir.path().join("new/home");
    let test = |home: &Path| {
        command(&mihomo)
            .arg("-t")
            .arg("-d")
            .arg(home)
            .output()
            .unwrap()
    };
    let output = test(&home);
    assert!(output.status.success(), "{}", text(&output));
    let written = std::fs::read_to_string(home.join("config.yaml")).unwrap();
    assert_eq!(written, "mixed-port: 7890\n");

    let port = port_to_bind_later();
    let shelf = dir.path().join("shelf.yaml");
    std::fs::write(&shelf, format!("external-controller: 127.0.0.1:{port}\n")).unwrap();
    std::fs::remove_file(home.join("config.yaml")).unwrap();
    std::os::unix::fs::symlink(&shelf, home.join("config.yaml")).unwrap();
    assert!(test(&home).status.success());
    let _core = start(command(&mihomo).arg("-d").arg(&home));
    until("the linked profile runs", || get(port, "GET", "/version"));
}

#[test]
fn a_test_refuses_what_a_start_would_refuse_of_the_dashboard() {
    let dir = tempfile::tempdir().unwrap();
    let profile = dir.path().join("config.yaml");
    std::fs::write(&profile, "external-ui: ui\nexternal-ui-name: ../x\n").unwrap();
    let mut test = command(&installed_as_mihomo(dir.path()));
    let output = test.arg("-t").arg("-d").arg(dir.path()).output().unwrap();
    assert_eq!(output.status.code(), Some(1), "{}", text(&output));
    assert!(
        text(&output).contains("external-ui-name"),
        "{}",
        text(&output)
    );
}

/// A router package takes its firewall rules back once the core is gone.
#[test]
fn a_profile_that_cannot_be_built_ends_the_core() {
    let dir = tempfile::tempdir().unwrap();
    let port = port_to_bind_later();
    let from = origin(vec![b"not a database".to_vec()]);
    let profile = format!(
        "external-controller: 127.0.0.1:{port}\ngeodata-mode: true\n\
         geox-url: {{geoip: 'http://127.0.0.1:{from}/geoip.dat'}}\n\
         rules: ['GEOIP,zkeenip,DIRECT', 'MATCH,DIRECT']\n"
    );
    std::fs::write(dir.path().join("config.yaml"), profile).unwrap();
    let mut core = start(
        command(&installed_as_mihomo(dir.path()))
            .arg("-d")
            .arg(dir.path()),
    );
    let status = until("the core ends", || core.0.try_wait().unwrap());
    assert_eq!(status.code(), Some(1));
}

#[test]
fn a_dashboard_is_never_unpacked_over_the_home_directory() {
    let dir = tempfile::tempdir().unwrap();
    let port = port_to_bind_later();
    let from = origin(vec![zipped(&[("index.html", "x")])]);
    let profile = format!(
        "external-controller: 127.0.0.1:{port}\nexternal-ui: .\n\
         external-ui-url: http://127.0.0.1:{from}/ui.zip\nrules: ['MATCH,DIRECT']\n"
    );
    std::fs::write(dir.path().join("config.yaml"), &profile).unwrap();
    let _core = start(
        command(&installed_as_mihomo(dir.path()))
            .arg("-d")
            .arg(dir.path()),
    );
    until("the controller answers", || get(port, "GET", "/version"));
    let answer = get(port, "POST", "/upgrade/ui").unwrap();
    assert!(answer.starts_with("HTTP/1.1 500"), "{answer}");
    let now = std::fs::read_to_string(dir.path().join("config.yaml")).unwrap();
    assert_eq!(now, profile);
}

#[test]
fn a_dashboard_put_there_during_the_download_is_kept() {
    let dir = tempfile::tempdir().unwrap();
    let port = port_to_bind_later();
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let from = listener.local_addr().unwrap().port();
    let profile = format!(
        "external-controller: 127.0.0.1:{port}\nexternal-ui: ui\n\
         external-ui-url: http://127.0.0.1:{from}/ui.zip\nrules: ['MATCH,DIRECT']\n"
    );
    std::fs::write(dir.path().join("config.yaml"), profile).unwrap();
    let _core = start(
        command(&installed_as_mihomo(dir.path()))
            .arg("-d")
            .arg(dir.path()),
    );
    let (mut asked, _) = listener.accept().unwrap();
    let ui = dir.path().join("ui");
    std::fs::create_dir_all(&ui).unwrap();
    std::fs::write(ui.join("index.html"), "the owner's own").unwrap();
    let body = zipped(&[("index.html", "downloaded")]);
    let head = format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n", body.len());
    asked.write_all(&[head.as_bytes(), &body].concat()).unwrap();
    std::thread::sleep(Duration::from_secs(1));
    let page = std::fs::read_to_string(ui.join("index.html")).unwrap();
    assert_eq!(page, "the owner's own");
}

#[test]
fn an_empty_dashboard_directory_is_filled_and_updated_on_request() {
    let dir = tempfile::tempdir().unwrap();
    let port = port_to_bind_later();
    let first = zipped(&[
        ("board-gh-pages/index.html", "the first dashboard"),
        ("board-gh-pages/assets/app.js", "run()"),
    ]);
    let second = tarred(&[("index.html", "the second dashboard"), ("b/c.css", "x")]);
    let outside = zipped(&[("index.html", "a third"), ("../escaped.txt", "x")]);
    let last = zipped(&[("index.html", "a fourth")]);
    let from = origin(vec![
        first,
        second,
        b"not an archive".to_vec(),
        outside,
        last,
    ]);
    let profile = format!(
        "external-controller: 127.0.0.1:{port}\nexternal-ui: ui\n\
         external-ui-url: http://127.0.0.1:{from}/ui.zip\nrules: ['MATCH,DIRECT']\n"
    );
    std::fs::write(dir.path().join("config.yaml"), profile).unwrap();
    let mut started = command(&installed_as_mihomo(dir.path()));
    let _core = start(started.env("CLASH_HOME_DIR", dir.path()));

    let page = || get(port, "GET", "/ui/");
    until("the dashboard is downloaded", || {
        page().filter(|page| page.contains("the first dashboard"))
    });
    let ui = dir.path().join("ui");
    until("every file is there", || {
        ui.join("assets/app.js").exists().then_some(())
    });

    let answer = get(port, "POST", "/upgrade/ui").unwrap();
    assert!(answer.starts_with("HTTP/1.1 200"), "{answer}");
    assert!(page().unwrap().contains("the second dashboard"));
    assert!(ui.join("b/c.css").exists() && !ui.join("assets").exists());

    for damaged in ["not an archive", "a path outside"] {
        let answer = get(port, "POST", "/upgrade/ui").unwrap();
        assert!(answer.starts_with("HTTP/1.1 500"), "{damaged}: {answer}");
        assert!(
            page().unwrap().contains("the second dashboard"),
            "{damaged}"
        );
    }
    assert!(!dir.path().join("escaped.txt").exists());
    let mut left: Vec<_> = (std::fs::read_dir(&ui).unwrap())
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .collect();
    left.sort();
    assert_eq!(left, ["b", "index.html"]);

    std::os::unix::fs::symlink(dir.path(), ui.join("link")).unwrap();
    let answer = get(port, "POST", "/upgrade/ui").unwrap();
    assert!(answer.starts_with("HTTP/1.1 500"), "{answer}");
    assert!(page().unwrap().contains("the second dashboard"));
}

/// Whether a connection through the core to `port` of this machine is refused.
fn is_refused(mixed: u16, port: u16) -> bool {
    let mut stream = TcpStream::connect((Ipv4Addr::LOCALHOST, mixed)).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(20)))
        .unwrap();
    stream.write_all(&[5, 1, 0]).unwrap();
    stream.read_exact(&mut [0; 2]).unwrap();
    let request = [&[5, 1, 0, 1, 127, 0, 0, 1][..], &port.to_be_bytes()].concat();
    stream.write_all(&request).unwrap();
    let mut reply = [0; 10];
    stream.read_exact(&mut reply).unwrap();
    reply[1] != 0
}

#[test]
fn a_custom_geoip_dat_is_fetched_updated_and_left_again_on_a_reload() {
    let dir = tempfile::tempdir().unwrap();
    let mihomo = installed_as_mihomo(dir.path());
    let (mixed, api) = (port_to_bind_later(), port_to_bind_later());
    let of = |net: &str| geoip_dat(&[("other", &["9.0.0.0/8"]), ("zkeenip", &[net])]);
    let from = origin(vec![
        of("127.0.0.0/8"),
        of("10.0.0.0/8"),
        b"damaged".to_vec(),
    ]);
    let nowhere = "http://127.0.0.1:1/";
    let write = |mode: &str, rule: &str| {
        let text = format!(
            "mixed-port: {mixed}\nexternal-controller: 127.0.0.1:{api}\n{mode}\
             geox-url: {{geoip: 'http://127.0.0.1:{from}/GeoIP.dat', mmdb: '{nowhere}', \
             asn: '{nowhere}', geosite: '{nowhere}'}}\n\
             proxies: [{{name: Closed, type: socks5, server: 127.0.0.1, port: 1}}]\n\
             rules: ['DST-PORT,{from},DIRECT', '{rule}', 'MATCH,DIRECT']\n"
        );
        std::fs::write(dir.path().join("config.yaml"), text).unwrap();
    };
    let mode_on = "geodata-mode: true\n";
    write(mode_on, "GEOIP,zkeenip,Closed");
    let mut check = command(&mihomo);
    let checked = check.args(["-t", "-d"]).arg(dir.path()).output().unwrap();
    assert!(checked.status.success(), "{}", text(&checked));
    assert!(!text(&checked).contains("WARNING"), "{}", text(&checked));

    let core = start(command(&mihomo).arg("-d").arg(dir.path()));
    let configs = || get(api, "GET", "/configs").unwrap_or_default();
    let reads_dat = |wanted: bool| {
        let wanted = format!("\"geodata-mode\":{wanted}");
        until(&wanted, || configs().contains(&wanted).then_some(()));
    };
    reads_dat(true);
    let link = format!("\"geo-ip\":\"http://127.0.0.1:{from}/GeoIP.dat\"");
    assert!(configs().contains(&link), "{}", configs());
    let target = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let refused = || is_refused(mixed, target.local_addr().unwrap().port());
    assert!(until("the core listens", || {
        TcpStream::connect((Ipv4Addr::LOCALHOST, mixed)).ok()?;
        Some(refused())
    }));

    // The links to the other databases lead nowhere, which the answer reports.
    for _ in ["updated", "damaged"] {
        let answer = get(api, "POST", "/configs/geo").unwrap();
        assert!(answer.starts_with("HTTP/1.1 500"), "{answer}");
        assert!(!refused());
    }

    let reload = |mode: &str, rule: &str| {
        write(mode, rule);
        // SAFETY: the pid is of a child this test spawned and has not reaped.
        #[allow(unsafe_code, reason = "kill has no safe std wrapper")]
        let sent = unsafe { libc::kill(core.0.id() as libc::pid_t, libc::SIGHUP) };
        assert_eq!(sent, 0);
    };
    reload("", "GEOIP,lan,Closed");
    reads_dat(false);
    assert!(refused());
    reload(mode_on, "GEOIP,zkeenip,Closed");
    reads_dat(true);
    assert!(!refused());
    drop(core);

    write("", "GEOIP,other,Closed");
    let _core = start(command(&mihomo).arg("-m").arg("-d").arg(dir.path()));
    reads_dat(true);
}
