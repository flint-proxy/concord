use std::backtrace::Backtrace;
use std::fs::{File, OpenOptions};
use std::io::Write as _;
use std::path::{Path, PathBuf};

const FILE_LIMIT: u64 = 1 << 20;

pub fn record(home: &Path) {
    let Some(file) = open(&path(home)) else {
        return;
    };
    let print = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |panic| {
        print(panic);
        // One on another thread ends a connection at most, and only the log has it.
        if std::thread::current().name() == Some("main") {
            let stack = Backtrace::force_capture();
            let report = format!("\nthread 'main' {panic}\nstack backtrace:\n{stack}\n");
            let _ = (&file).write_all(report.as_bytes());
        }
    }));
}

/// `helper.CoreCrashLog` of Flint: the user may not read the Windows service's own folder.
fn path(home: &Path) -> PathBuf {
    if cfg!(windows)
        && let Some(base) = service_base()
        && home == base.join("state")
    {
        return base.join("crash-core.log");
    }
    home.join("crash.log")
}

fn service_base() -> Option<PathBuf> {
    let name = if crate::info::is_dev() {
        "Flint Dev"
    } else {
        "Flint"
    };
    Some(PathBuf::from(std::env::var_os("ProgramData")?).join(name))
}

fn open(path: &Path) -> Option<File> {
    if std::fs::metadata(path).is_ok_and(|held| held.len() > FILE_LIMIT) {
        let _ = OpenOptions::new().write(true).truncate(true).open(path);
    }
    let mut options = OpenOptions::new();
    options.append(true).create(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    options.open(path).ok()
}
