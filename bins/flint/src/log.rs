//! The log on standard output, in the form of Flint's other core, which Flint's log page reads.

use std::fmt::{self, Write as _};
use std::io::Write as _;
use std::sync::atomic::{AtomicU8, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use concord_common::LogLevel;
use time::format_description::well_known::Rfc3339;
use time::{OffsetDateTime, UtcOffset};
use tracing::field::{Field, Visit};
use tracing::subscriber::Interest;
use tracing::{Event, Level, Metadata, Subscriber};
use tracing_subscriber::Layer;
use tracing_subscriber::layer::{Context, SubscriberExt};

static LEVEL: AtomicU8 = AtomicU8::new(LogLevel::Silent as u8);

pub fn start(level: LogLevel) {
    set_level(level);
    let _ = tracing::subscriber::set_global_default(tracing_subscriber::registry().with(Lines));
}

pub fn set_level(level: LogLevel) {
    LEVEL.store(level as u8, Ordering::Relaxed);
}

struct Lines;

/// As the engine's own log bridge: below INFO only Concord's own lines are of use.
fn level_of(metadata: &Metadata<'_>) -> Option<LogLevel> {
    match *metadata.level() {
        Level::ERROR => Some(LogLevel::Error),
        Level::WARN => Some(LogLevel::Warning),
        Level::INFO => Some(LogLevel::Info),
        _ if metadata.target().starts_with("concord") => Some(LogLevel::Debug),
        _ => None,
    }
}

impl<S: Subscriber> Layer<S> for Lines {
    fn register_callsite(&self, metadata: &'static Metadata<'static>) -> Interest {
        // The level changes with the config, so no answer is final but this one.
        match level_of(metadata) {
            Some(_) => Interest::sometimes(),
            None => Interest::never(),
        }
    }

    fn enabled(&self, metadata: &Metadata<'_>, _: Context<'_, S>) -> bool {
        level_of(metadata).is_some_and(|level| level as u8 >= LEVEL.load(Ordering::Relaxed))
    }

    fn on_event(&self, event: &Event<'_>, _: Context<'_, S>) {
        let Some(level) = level_of(event.metadata()) else {
            return;
        };
        let mut message = Message::default();
        event.record(&mut message);
        let _ = writeln!(
            std::io::stdout().lock(),
            "{}",
            line(SystemTime::now(), level, &(message.text + &message.fields))
        );
    }
}

fn line(at: SystemTime, level: LogLevel, message: &str) -> String {
    let unix = at
        .duration_since(UNIX_EPOCH)
        .map_or(0, |since| since.as_secs());
    let offset = concord_platform::local_utc_offset(i64::try_from(unix).unwrap_or(0));
    let offset = UtcOffset::from_whole_seconds(offset).unwrap_or(UtcOffset::UTC);
    let stamp = OffsetDateTime::from(at).to_offset(offset);
    let stamp = stamp.format(&Rfc3339).unwrap_or_default();
    let mut text = format!("time=\"{stamp}\" level={} msg=\"", level.as_str());
    for c in message.chars() {
        match c {
            '"' | '\\' => text.extend(['\\', c]),
            '\n' => text.push_str("\\n"),
            c if c.is_control() => {
                let _ = write!(text, "\\u{:04x}", c as u32);
            }
            c => text.push(c),
        }
    }
    text.push('"');
    text
}

#[derive(Default)]
struct Message {
    text: String,
    fields: String,
}

impl Visit for Message {
    fn record_debug(&mut self, field: &Field, value: &dyn fmt::Debug) {
        let _ = match field.name() {
            "message" => write!(self.text, "{value:?}"),
            name if name.starts_with("log.") => Ok(()),
            name => write!(self.fields, " {name}={value:?}"),
        };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_line_has_the_shape_flints_log_page_takes_apart() {
        let text = line(UNIX_EPOCH, LogLevel::Warning, "a \"name\"\nand C:\\x");
        assert!(text.starts_with("time=\"19"), "{text}");
        assert!(
            text.ends_with(r#"" level=warning msg="a \"name\"\nand C:\\x""#),
            "{text}"
        );
    }
}
