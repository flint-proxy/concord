//! mihomo's command line (`main.go`, `init`): `-d`, `-f`, `-t`, `-v` and the `CLASH_*` variables,
//! so that whatever starts `mihomo` can start this executable in its place.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use concord_engine::ops::{LoadContext, check_config};

use crate::standalone;

pub const USAGE: &str = "\
Usage: concord [-d <directory>] [-f <file>] [-t | -v]

mihomo's command line; `concord run --help` prints Concord's own.

  -d <directory>  Home directory [env: CLASH_HOME_DIR] [default: ~/.config/mihomo]
  -f <file>       The profile, which is never rewritten [env: CLASH_CONFIG_FILE]
                  [default: <directory>/config.yaml]
  -t              Check the profile and exit
  -v              Print the version and exit
  -m              Take geodata-mode as true in a profile that does not set it
";

/// Each with the variable that sets it, and whether `-t` reads it too.
const REFUSED: &[(&str, &str, bool)] = &[
    ("config", "CLASH_CONFIG_STRING", true),
    ("age-secret-key", "CLASH_AGE_SECRET_KEY", true),
    ("ext-ui", "CLASH_OVERRIDE_EXTERNAL_UI_DIR", false),
    ("ext-ctl", "CLASH_OVERRIDE_EXTERNAL_CONTROLLER", false),
    (
        "ext-ctl-tls",
        "CLASH_OVERRIDE_EXTERNAL_CONTROLLER_TLS",
        false,
    ),
    (
        "ext-ctl-unix",
        "CLASH_OVERRIDE_EXTERNAL_CONTROLLER_UNIX",
        false,
    ),
    (
        "ext-ctl-pipe",
        "CLASH_OVERRIDE_EXTERNAL_CONTROLLER_PIPE",
        false,
    ),
    (
        "ext-ctl-routing-mark",
        "CLASH_OVERRIDE_EXTERNAL_CONTROLLER_ROUTING_MARK",
        false,
    ),
    ("secret", "CLASH_OVERRIDE_SECRET", false),
    ("post-up", "CLASH_POST_UP", false),
    ("post-down", "CLASH_POST_DOWN", false),
];

const TOOLS: &[&str] = &["convert-ruleset", "generate", "age", "yq"];

#[derive(Debug, PartialEq)]
pub enum Command {
    Run {
        options: standalone::Options,
        geodata_mode: bool,
    },
    Check {
        home: PathBuf,
        config: PathBuf,
    },
    Version,
    Help,
}

#[derive(Debug, PartialEq)]
pub enum Refusal {
    Unsupported(String),
    Unknown(String),
    NoValue(String),
    NotABoolean { option: String, value: String },
    NoHome,
}

impl std::fmt::Display for Refusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Refusal::Unsupported(what) => write!(f, "{what} is not supported"),
            Refusal::Unknown(option) => write!(f, "unknown option -{option}"),
            Refusal::NoValue(option) => write!(f, "-{option} needs a value"),
            Refusal::NotABoolean { option, value } => {
                write!(f, "-{option}: invalid boolean value {value}")
            }
            Refusal::NoHome => f.write_str("no home directory is known; pass -d"),
        }
    }
}

/// Whether the process was started the way mihomo is: by an option of its own, or with none
/// under its name or with its environment. `run`, `--version`, `-t -c` and an address are not.
pub fn is_meant(
    program: Option<&str>,
    args: &[String],
    env: impl Fn(&str) -> Option<OsString>,
) -> bool {
    let named = program
        .and_then(|program| Path::new(program).file_name()?.to_str())
        .is_some_and(|name| name.starts_with("mihomo") || name.starts_with("clash"));
    let Some(first) = args.first() else {
        return named
            || ["CLASH_HOME_DIR", "CLASH_CONFIG_FILE", "CLASH_CONFIG_STRING"]
                .into_iter()
                .any(|name| env(name).is_some_and(|value| !value.is_empty()));
    };
    if TOOLS.contains(&first.as_str()) {
        return named;
    }
    let own = first == "--version"
        || (first == "-t"
            && args
                .iter()
                .any(|arg| matches!(arg.as_str(), "-c" | "--config" | "--document" | "--android")));
    first.starts_with('-') && !own
}

/// Reads options as Go's `flag` does.
pub fn parse(args: &[String], env: impl Fn(&str) -> Option<OsString>) -> Result<Command, Refusal> {
    if let Some(tool) = args.first().filter(|arg| TOOLS.contains(&arg.as_str())) {
        return Err(Refusal::Unsupported(tool.clone()));
    }
    let set = |name: &str| {
        env(name)
            .filter(|value| !value.is_empty())
            .map(PathBuf::from)
    };
    let mut home = set("CLASH_HOME_DIR");
    let mut config = set("CLASH_CONFIG_FILE");
    let (mut check, mut version, mut geodata_mode) = (false, false, false);
    let sets = |option: &str, value: &str| {
        !value.is_empty() && (option, value) != ("ext-ctl-routing-mark", "0")
    };
    let mut refused: Vec<(String, bool)> = (REFUSED.iter())
        .filter(|(option, name, _)| {
            env(name).is_some_and(|value| sets(option, &value.to_string_lossy()))
        })
        .map(|(_, name, checked)| ((*name).to_owned(), *checked))
        .collect();
    let mut args = args.iter();
    while let Some(arg) = args.next() {
        let Some(option) = arg.strip_prefix('-').filter(|rest| !rest.is_empty()) else {
            break;
        };
        let option = option.strip_prefix('-').unwrap_or(option);
        if option.is_empty() {
            break;
        }
        let (name, attached) = match option.split_once('=') {
            Some((name, value)) => (name, Some(value.to_owned())),
            None => (option, None),
        };
        let on = || match attached.as_deref() {
            None | Some("1" | "t" | "T" | "true" | "TRUE" | "True") => Ok(true),
            Some("0" | "f" | "F" | "false" | "FALSE" | "False") => Ok(false),
            Some(value) => Err(Refusal::NotABoolean {
                option: name.to_owned(),
                value: value.to_owned(),
            }),
        };
        match name {
            "h" | "help" => return Ok(Command::Help),
            "t" => check = on()?,
            "v" => version = on()?,
            "m" => geodata_mode = on()?,
            "d" | "f" => {
                let value = attached.clone().or_else(|| args.next().cloned());
                let value = value.ok_or_else(|| Refusal::NoValue(name.to_owned()))?;
                let value = Some(value).filter(|value| !value.is_empty());
                *(if name == "d" { &mut home } else { &mut config }) = value.map(PathBuf::from);
            }
            _ if REFUSED.iter().any(|(option, ..)| *option == name) => {
                let value = attached.clone().or_else(|| args.next().cloned());
                let value = value.ok_or_else(|| Refusal::NoValue(name.to_owned()))?;
                let (_, variable, checked) = REFUSED
                    .iter()
                    .find(|(option, ..)| *option == name)
                    .unwrap_or(&REFUSED[0]);
                refused.retain(|(set, _)| set != variable);
                if sets(name, &value) {
                    refused.push((format!("-{name}"), *checked));
                }
            }
            _ => return Err(Refusal::Unknown(name.to_owned())),
        }
    }
    if version {
        return Ok(Command::Version);
    }
    if let Some((name, _)) = refused.into_iter().find(|(_, checked)| *checked || !check) {
        return Err(Refusal::Unsupported(name));
    }
    if config.as_deref() == Some(Path::new("-")) {
        return Err(Refusal::Unsupported(
            "a profile on the standard input".to_owned(),
        ));
    }
    let home = (home.or_else(|| default_home(&env))).ok_or(Refusal::NoHome)?;
    let config = config.unwrap_or_else(|| home.join(standalone::CONFIG_FILE));
    if check {
        return Ok(Command::Check { home, config });
    }
    let options = standalone::Options {
        keep_profile: true,
        config: Some(config),
        home,
        memory_watchdog: None,
        memory_limit: None,
        memory_safety_margin: None,
        memory_report_only: None,
    };
    Ok(Command::Run {
        options,
        geodata_mode,
    })
}

/// `config/initial.go`: a first start has a home and a profile to run.
pub fn prepare(home: &Path, config: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(home)?;
    match std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(config)
    {
        Ok(mut file) => {
            eprintln!(
                "[INFO] no profile at {}: writing an initial one",
                config.display()
            );
            std::io::Write::write_all(&mut file, b"mixed-port: 7890\n")
        }
        Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => Ok(()),
        Err(err) => Err(err),
    }
}

/// `constant/path.go`: `$XDG_CONFIG_HOME/mihomo` only while `~/.config/mihomo` is not there.
fn default_home(env: impl Fn(&str) -> Option<OsString>) -> Option<PathBuf> {
    let set = |name| {
        env(name)
            .filter(|value| !value.is_empty())
            .map(PathBuf::from)
    };
    let home = set(if cfg!(windows) { "USERPROFILE" } else { "HOME" })
        .map(|user| user.join(".config").join("mihomo"));
    match (home, set("XDG_CONFIG_HOME")) {
        (Some(home), _) if home.exists() => Some(home),
        (_, Some(config)) => Some(config.join("mihomo")),
        (home, None) => home,
    }
}

/// Scripts take the version from the third word of the line with `Mihomo` in it, or from the first
/// `x.y.z` they find.
pub fn version() -> String {
    format!(
        "Mihomo-compatible Concord v{} {} {}",
        concord_engine::VERSION,
        std::env::consts::OS,
        std::env::consts::ARCH
    )
}

/// mihomo's `-t`: warnings do not fail it, and the last line says how it went.
pub async fn check(home: PathBuf, config: PathBuf) -> ExitCode {
    let shown = config.display().to_string();
    let home = std::path::absolute(&home).unwrap_or(home);
    let context = LoadContext {
        home: Some(std::sync::Arc::new(concord_engine::HomeDir::new(home))),
        platform: concord_engine::Platform::TARGET,
        mitm: None,
    };
    let scope = concord_platform::CallerScope::Standalone;
    match check_config(scope, config.to_string_lossy().into_owned(), context).await {
        Ok(warnings) => {
            for warning in &warnings {
                eprintln!("[WARNING] {}: {}", warning.path(), warning.message());
            }
            println!("configuration file {shown} test is successful");
            ExitCode::SUCCESS
        }
        Err(err) => {
            eprintln!("[ERROR] {err}");
            println!("configuration file {shown} test failed");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(line: &str) -> Vec<String> {
        line.split_whitespace().map(str::to_owned).collect()
    }

    fn env<'a>(set: &'a [(&str, &str)]) -> impl Fn(&str) -> Option<OsString> + 'a {
        move |name| {
            let found = set.iter().find(|(key, _)| *key == name);
            found.map(|(_, value)| OsString::from(value))
        }
    }

    fn run(home: &str, config: &str) -> Command {
        let options = standalone::Options {
            config: Some(PathBuf::from(config)),
            keep_profile: true,
            home: PathBuf::from(home),
            memory_watchdog: None,
            memory_limit: None,
            memory_safety_margin: None,
            memory_report_only: None,
        };
        Command::Run {
            options,
            geodata_mode: false,
        }
    }

    #[test]
    fn only_what_starts_mihomo_is_read_as_its_command_line() {
        let meant = |program: &str, line: &str, set: &[(&str, &str)]| {
            is_meant(Some(program), &args(line), env(set))
        };
        for line in [
            "-d /etc/nikki/run",
            "-d d -t",
            "-t",
            "-t -f a.yaml",
            "-v",
            "--d=x",
        ] {
            assert!(meant("/usr/bin/concord", line, &[]), "{line}");
        }
        assert!(meant("/opt/sbin/mihomo", "", &[]));
        assert!(meant(
            "concord",
            "",
            &[("CLASH_HOME_DIR", "/opt/etc/mihomo")]
        ));
        assert!(!meant("concord", "", &[]));
        assert!(!meant("concord", "", &[("CLASH_HOME_DIR", "")]));
        let own = [
            "run -c a.yaml",
            "--version",
            "-t -c a.yaml",
            "/run/core.sock",
            "9000",
        ];
        for line in own {
            assert!(!meant("/usr/bin/mihomo", line, &[]), "{line}");
        }
        assert!(meant("mihomo", "generate uuid", &[]));
        assert!(!meant("concord", "generate", &[]));
    }

    #[test]
    fn options_win_over_the_environment_and_take_either_spelling_of_go() {
        let set = [
            ("CLASH_HOME_DIR", "/env"),
            ("CLASH_CONFIG_FILE", "/env.yaml"),
        ];
        assert_eq!(parse(&[], env(&set)), Ok(run("/env", "/env.yaml")));
        for line in ["-d /home -f /a.yaml", "--d=/home -f=/a.yaml"] {
            assert_eq!(parse(&args(line), env(&set)), Ok(run("/home", "/a.yaml")));
        }
        let only_home = [("CLASH_HOME_DIR", "/env")];
        assert_eq!(
            parse(&[], env(&only_home)),
            Ok(run("/env", "/env/config.yaml"))
        );
        assert_eq!(
            parse(&args("-m -t"), env(&only_home)),
            Ok(Command::Check {
                home: PathBuf::from("/env"),
                config: PathBuf::from("/env/config.yaml"),
            })
        );
        assert_eq!(
            parse(&args("-t=false"), env(&only_home)),
            Ok(run("/env", "/env/config.yaml"))
        );
        assert_eq!(parse(&args("-v -d x"), env(&[])), Ok(Command::Version));
    }

    #[test]
    fn what_concord_cannot_do_is_refused_by_name() {
        let home = ("CLASH_HOME_DIR", "/env");
        for (line, set, named) in [
            ("-secret s", vec![home], "-secret"),
            ("-config x -t", vec![home], "-config"),
            ("--ext-ctl=:9090", vec![home], "-ext-ctl"),
            ("-d /h", vec![("CLASH_POST_UP", "x")], "CLASH_POST_UP"),
            ("-f -", vec![home], "standard input"),
            ("-x", vec![home], "-x"),
            ("-d", vec![home], "-d"),
            ("generate uuid", vec![home], "generate"),
        ] {
            let refused = parse(&args(line), env(&set)).unwrap_err().to_string();
            assert!(refused.contains(named), "{line}: {refused}");
        }
        let set = [home, ("CLASH_OVERRIDE_SECRET", "s"), ("CLASH_POST_UP", "x")];
        assert_eq!(parse(&args("-v"), env(&set)), Ok(Command::Version));
        assert!(matches!(
            parse(&args("-t"), env(&set)),
            Ok(Command::Check { .. })
        ));
        let quoted = [
            "-secret",
            "",
            "-ext-ctl=",
            "-ext-ctl-routing-mark",
            "0",
            "-d",
            "/h",
        ];
        let quoted: Vec<String> = quoted.map(str::to_owned).into();
        let set = [("CLASH_OVERRIDE_SECRET", "s")];
        assert_eq!(parse(&quoted, env(&set)), Ok(run("/h", "/h/config.yaml")));
    }
}
