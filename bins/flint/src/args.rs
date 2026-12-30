use std::path::PathBuf;

use crate::say::Lang;

#[derive(Debug, Default, PartialEq, Eq)]
pub enum Mode {
    #[default]
    Frames,
    Version,
    Delay,
    Exit,
}

#[derive(Debug, PartialEq, Eq)]
pub struct Args {
    pub mode: Mode,
    pub home: Option<PathBuf>,
    /// The descriptor, or on Windows the handle, the answers go to.
    pub verdicts: usize,
    pub lang: Lang,
}

#[derive(Debug, PartialEq, Eq, thiserror::Error)]
pub enum ArgError {
    #[error("unexpected argument {0}")]
    Unexpected(String),
    #[error("unknown flag -{0}")]
    Unknown(String),
    #[error("-{0} needs a value")]
    NoValue(String),
    #[error("-verdicts {0}: not a number")]
    NotANumber(String),
}

/// Flags as Go's `flag` package reads them, which Flint's own core uses: one dash or two, the
/// value apart or after `=`.
pub fn parse(args: impl IntoIterator<Item = String>) -> Result<Args, ArgError> {
    let mut parsed = Args {
        mode: Mode::default(),
        home: None,
        verdicts: 3,
        lang: Lang::default(),
    };
    let mut args = args.into_iter();
    while let Some(arg) = args.next() {
        let flag = arg.strip_prefix("--").or_else(|| arg.strip_prefix('-'));
        let flag = flag.ok_or_else(|| ArgError::Unexpected(arg.clone()))?;
        let (name, mut inline) = match flag.split_once('=') {
            Some((name, value)) => (name, Some(value.to_owned())),
            None => (flag, None),
        };
        let mut value = || {
            let value = inline.take().or_else(|| args.next());
            value.ok_or_else(|| ArgError::NoValue(name.to_owned()))
        };
        match name {
            "version" => parsed.mode = Mode::Version,
            "delay" => parsed.mode = Mode::Delay,
            "exit" => parsed.mode = Mode::Exit,
            "home" => parsed.home = Some(PathBuf::from(value()?)),
            "lang" => parsed.lang = Lang::of(&value()?),
            "verdicts" => {
                let text = value()?;
                let number = text.parse();
                parsed.verdicts = number.map_err(|_| ArgError::NotANumber(text))?;
            }
            _ => return Err(ArgError::Unknown(name.to_owned())),
        }
    }
    Ok(parsed)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read(args: &[&str]) -> Result<Args, ArgError> {
        parse(args.iter().map(ToString::to_string))
    }

    #[test]
    fn the_flags_flint_passes_are_read() {
        let args = read(&["-home", "/h", "-lang", "ru", "-verdicts", "7"]).unwrap();
        assert_eq!(args.home, Some(PathBuf::from("/h")));
        assert_eq!((args.lang, args.verdicts), (Lang::Ru, 7));
        assert_eq!(args.mode, Mode::Frames);
        assert_eq!(read(&["--home=/h"]).unwrap().home, args.home);
        assert_eq!(read(&["-delay"]).unwrap().mode, Mode::Delay);
        for bad in [&["-home"][..], &["-verdicts", "x"], &["-nope"], &["run"]] {
            assert!(read(bad).is_err(), "{bad:?}");
        }
    }
}
