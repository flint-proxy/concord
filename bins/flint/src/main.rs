//! Concord as a core of Flint, the desktop client: the same program as its `flint-core`, frame for
//! frame and flag for flag (`cmd/flint-core/main.go` and `internal/helper/protocol.go` there).
//!
//! Without a flag that names another task it runs the config each frame brings, and ends when its
//! input closes, as it does if Flint dies.

mod args;
mod core;
mod crash;
mod frame;
mod info;
mod log;
mod measure;
mod say;
mod server;

use std::fs::File;
use std::io::{Read, Write};
use std::path::Path;
use std::process::ExitCode;
use std::time::Duration;

use concord_common::LogLevel;
use tokio::runtime::{Builder, Runtime};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use crate::args::{Args, Mode};
use crate::core::Core;
use crate::frame::{Frame, Measure, Reply};
use crate::say::{Lang, Say};

const RUNTIME_SHUTDOWN: Duration = Duration::from_millis(500);
const REQUEST_LIMIT: u64 = 1 << 20;

/// Why the core ended before Flint asked it to.
#[derive(Debug, thiserror::Error)]
enum Ended {
    #[error("the runtime did not start: {0}")]
    Runtime(#[from] std::io::Error),
    #[error("{0}")]
    Engine(#[from] concord_engine::Failure),
    /// A port or the TUN of the running config is gone.
    #[error("{0}")]
    Broken(String),
}

#[cfg(all(feature = "jemalloc", target_os = "linux", target_env = "musl"))]
#[global_allocator]
static GLOBAL: tikv_jemallocator::Jemalloc = tikv_jemallocator::Jemalloc;

/// The desktop core's jemalloc settings; see `.agents/reference-choices.md`.
#[cfg(all(feature = "jemalloc", target_os = "linux", target_env = "musl"))]
#[allow(
    unsafe_code,
    reason = "jemalloc reads compile-time defaults from this exported C string pointer"
)]
#[unsafe(export_name = "_rjem_malloc_conf")]
pub static MALLOC_CONF: Option<&'static libc::c_char> = Some({
    // SAFETY: `CStr::as_ptr` returns a valid pointer to a `'static` NUL-terminated C string.
    unsafe { &*c"narenas:1,dirty_decay_ms:0,muzzy_decay_ms:0,tcache:false".as_ptr() }
});

fn main() -> ExitCode {
    let args = match args::parse(std::env::args().skip(1)) {
        Ok(args) => args,
        Err(why) => {
            eprintln!("{why}");
            return ExitCode::from(2);
        }
    };
    match args.mode {
        Mode::Version => print(&info::info()),
        Mode::Delay | Mode::Exit => {
            let reply = with_runtime(2, once(&args));
            print(&reply.unwrap_or_else(|err| Reply::error(err.to_string())))
        }
        Mode::Frames => frames(&args),
    }
}

fn print(value: &impl serde::Serialize) -> ExitCode {
    let line = serde_json::to_string(value).unwrap_or_default();
    match writeln!(std::io::stdout(), "{line}") {
        Ok(()) => ExitCode::SUCCESS,
        Err(_) => ExitCode::FAILURE,
    }
}

fn with_runtime<T>(workers: usize, work: impl Future<Output = T>) -> std::io::Result<T> {
    let runtime: Runtime = Builder::new_multi_thread()
        .worker_threads(workers)
        .enable_all()
        .build()?;
    let done = runtime.block_on(work);
    runtime.shutdown_timeout(RUNTIME_SHUTDOWN);
    Ok(done)
}

async fn once(args: &Args) -> Reply {
    let mut body = Vec::new();
    let read = std::io::stdin().take(REQUEST_LIMIT).read_to_end(&mut body);
    if let Err(err) = read {
        return Reply::error(err.to_string());
    }
    let home = match tempfile::Builder::new().prefix("flint-core-").tempdir() {
        Ok(home) => home,
        Err(err) => return Reply::error(err.to_string()),
    };
    let core = match Core::bare(home.path()).await {
        Ok(core) => core,
        Err(failure) => return Reply::error(failure.to_string()),
    };
    let reply = measured(&core, args.mode == Mode::Delay, &body, args.lang).await;
    core.shut_down().await;
    reply
}

fn frames(args: &Args) -> ExitCode {
    let Some(home) = args.home.as_deref() else {
        eprintln!("-home is needed to run a config");
        return ExitCode::from(2);
    };
    #[cfg(unix)]
    concord_platform::unblock_control_signals();
    concord_platform::disable_thp();
    concord_platform::raise_fd_limit();
    log::start(LogLevel::Info);
    if info::is_official() {
        crash::record(home);
    }
    let workers = concord_platform::available_cpus().map_or(1, |count| count.get());
    let served = with_runtime(workers, serve(home, verdicts(args.verdicts), args.lang));
    match served.map_err(Ended::from).flatten() {
        Ok(()) => ExitCode::SUCCESS,
        Err(why) => {
            eprintln!("[ERROR] {why}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(unix)]
#[allow(
    unsafe_code,
    reason = "Flint names an inherited descriptor by its number"
)]
fn verdicts(descriptor: usize) -> File {
    use std::os::fd::FromRawFd;
    // SAFETY: Flint opened the descriptor for this program alone, and nothing else here uses it.
    unsafe { File::from_raw_fd(descriptor as std::os::fd::RawFd) }
}

#[cfg(windows)]
#[allow(unsafe_code, reason = "Flint names an inherited handle by its number")]
fn verdicts(handle: usize) -> File {
    use std::os::windows::io::FromRawHandle;
    // SAFETY: Flint opened the handle for this program alone, and nothing else here uses it.
    unsafe { File::from_raw_handle(std::ptr::with_exposed_provenance_mut(handle)) }
}

/// Reads on a thread of its own, so that a closed input is noticed whatever frame is at work.
fn read_frames(ended: CancellationToken) -> mpsc::Receiver<Frame> {
    let (sender, frames) = mpsc::channel(1);
    std::thread::spawn(move || {
        let _ended = ended.drop_guard();
        let mut input = std::io::stdin().lock();
        loop {
            let frame = match frame::read(&mut input) {
                Ok(Some(frame)) => frame,
                Ok(None) => return,
                Err(err) => {
                    tracing::error!("reading from Flint: {err}");
                    return;
                }
            };
            if sender.blocking_send(frame).is_err() {
                return;
            }
        }
    });
    frames
}

async fn serve(home: &Path, mut verdicts: File, lang: Lang) -> Result<(), Ended> {
    let mut core = Core::open(home).await?;
    let ended = CancellationToken::new();
    let mut frames = read_frames(ended.clone());
    let terminated = termination();
    tokio::pin!(terminated);
    let outcome = loop {
        let frame = tokio::select! {
            () = ended.cancelled() => break Ok(()),
            () = &mut terminated => break Ok(()),
            why = core.broken() => break Err(Ended::Broken(why)),
            frame = frames.recv() => match frame {
                Some(frame) => frame,
                None => break Ok(()),
            },
        };
        // What an apply has begun finishes on the engine's own task, which the shutdown awaits.
        let reply = tokio::select! {
            () = ended.cancelled() => break Ok(()),
            () = &mut terminated => break Ok(()),
            reply = answer(&mut core, frame, lang) => reply,
        };
        let mut line = serde_json::to_vec(&reply).unwrap_or_default();
        line.push(b'\n');
        if verdicts.write_all(&line).is_err() {
            break Ok(());
        }
    };
    core.shut_down().await;
    outcome
}

async fn answer(core: &mut Core, frame: Frame, lang: Lang) -> Reply {
    match frame.kind {
        b'c' => {
            let applied = core.apply(frame.body).await;
            if info::is_dev() && std::env::var_os("FLINT_CRASH_TEST").is_some_and(|at| at == "core")
            {
                panic!("crash test: FLINT_CRASH_TEST=core");
            }
            applied.map_or_else(|why| Reply::error(why.text(lang)), |()| Reply::default())
        }
        b'd' | b'x' => measured(core, frame.kind == b'd', &frame.body, lang).await,
        b'k' if core.close(&String::from_utf8_lossy(&frame.body)) => Reply::default(),
        b'k' => Reply::error(Say::ConnectionGone.text(lang)),
        b's' => Reply {
            stats: Some(core.stats()),
            ..Reply::default()
        },
        _ => Reply::error("unknown frame"),
    }
}

async fn measured(core: &Core, delay: bool, body: &[u8], lang: Lang) -> Reply {
    let asked: Measure = match serde_json::from_slice(body) {
        Ok(asked) => asked,
        Err(err) => return Reply::error(format!("bad request: {err}")),
    };
    let lang = match asked.lang.as_str() {
        "" => lang,
        name => Lang::of(name),
    };
    let mut reply = Reply::default();
    let outcome = if delay {
        let measured = measure::delay(&core.engine, asked).await;
        measured.map(|delay| reply.delay = Some(delay))
    } else {
        let asked = measure::exit(&core.engine, asked).await;
        asked.map(|exit| reply.exit = Some(exit))
    };
    outcome.map_or_else(|why| Reply::error(why.text(lang)), |()| reply)
}

#[cfg(unix)]
async fn termination() {
    use tokio::signal::unix::{SignalKind, signal};
    let Ok(mut terminate) = signal(SignalKind::terminate()) else {
        return std::future::pending().await;
    };
    tokio::select! {
        _ = terminate.recv() => {}
        _ = tokio::signal::ctrl_c() => {}
    }
}

#[cfg(windows)]
async fn termination() {
    let _ = tokio::signal::ctrl_c().await;
}
