//! Console filtering for the game and server processes.
//!
//! Minecraft logs through log4j: either the formatted `[17:20:58] [main/INFO] [logger]: text`
//! shape, or raw `<log4j:Event ... level="INFO">` XML when the console appender is not set up.
//! Both carry an explicit level, so a level threshold can be applied per line. Lines without a
//! level are JVM warnings and stack-trace continuations — they are kept (unless logging is off)
//! so that whatever explains an error is never filtered away. The full log always lands in
//! `logs/latest.log` inside the instance, so nothing is lost by filtering the console.

use std::io::{BufRead, Write};

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Level {
    /// Print nothing from the child at all
    Off,
    Error,
    Warn,
    Info,
    Debug,
    Trace,
}

impl Level {
    /// How severe a level is: a line is shown when it is at least as severe as the threshold.
    /// `Off` is only ever a threshold, so it ranks lowest.
    fn severity(self) -> u8 {
        match self {
            Level::Off => 0,
            Level::Trace => 1,
            Level::Debug => 2,
            Level::Info => 3,
            Level::Warn => 4,
            Level::Error => 5,
        }
    }
    pub fn parse(s: &str) -> Option<Level> {
        match s.trim().to_ascii_lowercase().as_str() {
            "off" | "none" | "quiet" => Some(Level::Off),
            "error" | "err" => Some(Level::Error),
            "warn" | "warning" => Some(Level::Warn),
            "info" => Some(Level::Info),
            "debug" => Some(Level::Debug),
            "trace" => Some(Level::Trace),
            _ => None,
        }
    }

    pub const NAMES: &'static str = "off, error, warn, info, debug, trace";
}

/// CLI flag wins, then the config value, then `info`
pub fn resolve(cli: Option<&str>, config_value: &str) -> anyhow::Result<Level> {
    let raw = cli.unwrap_or(config_value);
    Level::parse(raw).ok_or_else(|| {
        anyhow::anyhow!(
            "invalid log level '{raw}' (expected one of: {})",
            Level::NAMES
        )
    })
}

/// Decide line by line whether the child's output should reach the terminal.
pub struct LogFilter {
    threshold: Level,
}

impl LogFilter {
    pub fn new(threshold: Level) -> Self {
        LogFilter { threshold }
    }

    /// Should this line be shown?
    pub fn keep(&self, line: &str) -> bool {
        if self.threshold == Level::Off {
            return false;
        }
        match level_of(line) {
            Some(level) => level.severity() >= self.threshold.severity(),
            // No level: a JVM warning or a continuation of an error report
            None => true,
        }
    }
}

/// Extract the log4j level a line carries, if any
fn level_of(line: &str) -> Option<Level> {
    // <log4j:Event logger="..." level="INFO" ...>
    if let Some(rest) = line.split("level=\"").nth(1)
        && let Some(value) = rest.split('"').next()
        && let Some(level) = level_from_token(value)
    {
        return Some(level);
    }

    // [17:20:58] [main/INFO] [minecraft/Logger]: text — the level sits in one of the leading
    // bracketed groups, as `thread/LEVEL` or `logger/LEVEL`
    let head = line.get(..200).unwrap_or(line);
    let mut rest = head;
    while let Some(start) = rest.find('[') {
        let after = &rest[start + 1..];
        let Some(end) = after.find(']') else {
            break;
        };
        if let Some(token) = after[..end].rsplit('/').next()
            && let Some(level) = level_from_token(token.trim())
        {
            return Some(level);
        }
        rest = &after[end + 1..];
    }
    None
}

fn level_from_token(token: &str) -> Option<Level> {
    match token.to_ascii_uppercase().as_str() {
        "FATAL" | "ERROR" | "SEVERE" => Some(Level::Error),
        "WARN" | "WARNING" => Some(Level::Warn),
        "INFO" => Some(Level::Info),
        "DEBUG" | "FINE" => Some(Level::Debug),
        "TRACE" | "FINEST" => Some(Level::Trace),
        _ => None,
    }
}

/// Copy the reader to the writer, dropping lines below the threshold.
pub fn pump<R: BufRead, W: Write>(reader: R, writer: &mut W, level: Level) -> std::io::Result<()> {
    let filter = LogFilter::new(level);
    for line in reader.lines() {
        let line = line?;
        if filter.keep(&line) {
            writeln!(writer, "{line}")?;
            writer.flush()?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_levels_from_both_log_shapes() {
        assert_eq!(
            level_of("[17:20:58] [Server thread/INFO] [minecraft/DedicatedServer]: Done"),
            Some(Level::Info)
        );
        assert_eq!(
            level_of("<log4j:Event logger=\"x\" timestamp=\"1\" level=\"WARN\" thread=\"main\">"),
            Some(Level::Warn)
        );
        assert_eq!(
            level_of("[17:20:52.367] [main/ERROR] [loading/CORE]: boom"),
            Some(Level::Error)
        );
        assert_eq!(level_of("WARNING: a plain JVM warning"), None);
        assert_eq!(
            level_of("\tat java.base/java.lang.Thread.run(Thread.java:1583)"),
            None
        );
    }

    #[test]
    fn threshold_drops_lower_levels_and_keeps_continuations() {
        let filter = LogFilter::new(Level::Warn);
        // The exact shape FML/minecraft emit
        assert!(
            !filter.keep("[17:20:52.126] [main/INFO] [Launcher/MODLAUNCHER]: ModLauncher running")
        );
        assert!(!filter.keep("[17:20:58] [main/INFO] [x]: chatter"));
        assert!(filter.keep("[17:20:58] [main/WARN] [x]: careful"));
        assert!(filter.keep("[17:20:58] [main/ERROR] [x]: boom"));
        // Stack trace lines carry no level, so an error keeps its detail
        assert!(filter.keep("\tat com.example.Thing.run(Thing.java:1)"));
    }

    #[test]
    fn info_is_the_default_shape_and_off_silences_everything() {
        let info = LogFilter::new(Level::Info);
        assert!(info.keep("[17:20:58] [main/INFO] [x]: hello"));
        assert!(!info.keep("[17:20:58] [main/DEBUG] [x]: internals"));

        let off = LogFilter::new(Level::Off);
        assert!(!off.keep("[17:20:58] [main/ERROR] [x]: boom"));
        assert!(!off.keep("WARNING: a plain JVM warning"));
    }

    #[test]
    fn resolve_prefers_the_flag_then_the_config() {
        assert_eq!(resolve(Some("warn"), "info").unwrap(), Level::Warn);
        assert_eq!(resolve(None, "debug").unwrap(), Level::Debug);
        assert!(resolve(Some("loud"), "info").is_err());
    }
}
