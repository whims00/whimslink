// whimslink/src/logger.rs
use chrono::Local;
use std::{fmt, io::IsTerminal};
use tracing::{
    field::{Field, Visit},
    Event, Level, Subscriber,
};
use tracing_subscriber::{
    fmt::{format::Writer, FmtContext, FormatEvent, FormatFields},
    registry::LookupSpan,
    EnvFilter,
};

// Every line looks like:  [12:34:56] [boot] › Loaded config.
// The [system] tag gets its own colour, and the marker keeps severity obvious.
// Pick the tag with `tag = "db"` and mark a success line with `ok = true`:
//     info!(tag = "boot", ok = true, "Startup complete in {}ms.", ms);

#[derive(Clone, Copy)]
enum Color {
    Ansi(u8),
    Rgb(u8, u8, u8),
}

// Basic ANSI foreground codes (30-37 normal, 90-97 bright).
const RED: Color = Color::Ansi(31);
const GREEN: Color = Color::Ansi(32);
const YELLOW: Color = Color::Ansi(33);
const BLUE: Color = Color::Ansi(34);
const MAGENTA: Color = Color::Ansi(35);
const WHITE: Color = Color::Ansi(37);
const GRAY: Color = Color::Ansi(90);
const RED_BRIGHT: Color = Color::Ansi(91);
const GREEN_BRIGHT: Color = Color::Ansi(92);
const YELLOW_BRIGHT: Color = Color::Ansi(93);
const BLUE_BRIGHT: Color = Color::Ansi(94);
const MAGENTA_BRIGHT: Color = Color::Ansi(95);
const CYAN_BRIGHT: Color = Color::Ansi(96);

/// Give each part of startup and runtime a recognisable colour. Add new systems here.
fn system_color(name: &str) -> Option<Color> {
    Some(match name {
        "boot" => BLUE_BRIGHT,
        "config" => YELLOW_BRIGHT,
        "sources" => MAGENTA,
        "player" => CYAN_BRIGHT,
        "http" => GREEN,
        "resolve" => Color::Rgb(0xa7, 0x8b, 0xfa),
        "cache" => Color::Rgb(0xf5, 0xa6, 0x23),
        "ws" => Color::Rgb(0x60, 0xa5, 0xfa),
        "load" => CYAN_BRIGHT,
        "voice" => Color::Rgb(0x8b, 0x5c, 0xf6),
        "audio" => Color::Rgb(0xec, 0x99, 0x4b),
        "network" => Color::Rgb(0x38, 0xb8, 0xc8),
        "connection" => Color::Rgb(0x60, 0xa5, 0xfa),
        "auth" => Color::Rgb(0xf5, 0xa6, 0x23),
        "youtube" => RED_BRIGHT,
        "spotify" => GREEN_BRIGHT,
        "lyrics" => MAGENTA_BRIGHT,
        "update" => BLUE,
        "process" => RED_BRIGHT,
        "ping" => GREEN,
        _ => return None,
    })
}

struct Pretty {
    color: bool,
    truecolor: bool,
}

impl Pretty {
    /// SGR parameters for a foreground colour. Falls back to the 256 palette when the terminal lacks truecolor.
    fn fg(&self, c: Color) -> String {
        match c {
            Color::Ansi(n) => n.to_string(),
            Color::Rgb(r, g, b) if self.truecolor => format!("38;2;{r};{g};{b}"),
            Color::Rgb(r, g, b) => {
                let q = |v: u8| (v as u16 * 5 + 127) / 255;
                format!("38;5;{}", 16 + 36 * q(r) + 6 * q(g) + q(b))
            }
        }
    }

    fn paint(&self, params: &str, text: &str) -> String {
        if self.color {
            format!("\x1b[{params}m{text}\x1b[0m")
        } else {
            text.to_string()
        }
    }
}

#[derive(Default)]
struct Fields {
    message: String,
    tag: Option<String>,
    ok: bool,
    extras: Vec<(String, String)>,
}

impl Visit for Fields {
    fn record_debug(&mut self, f: &Field, v: &dyn fmt::Debug) {
        match f.name() {
            "message" => self.message = format!("{v:?}"),
            "tag" => self.tag = Some(format!("{v:?}")),
            name => self.extras.push((name.to_string(), format!("{v:?}"))),
        }
    }
    fn record_str(&mut self, f: &Field, v: &str) {
        match f.name() {
            "message" => self.message = v.to_string(),
            "tag" => self.tag = Some(v.to_string()),
            name => self.extras.push((name.to_string(), v.to_string())),
        }
    }
    fn record_bool(&mut self, f: &Field, v: bool) {
        if f.name() == "ok" {
            self.ok = v;
        } else {
            self.extras.push((f.name().to_string(), v.to_string()));
        }
    }
}

/// Fallback tag when an event has no `tag` field: whimslink::api::ws becomes "ws".
fn default_tag(target: &str) -> String {
    let t = target
        .strip_prefix("whimslink")
        .unwrap_or(target)
        .trim_start_matches("::");
    if t.is_empty() {
        "boot".into()
    } else {
        t.rsplit("::").next().unwrap_or(t).to_string()
    }
}

impl<S, N> FormatEvent<S, N> for Pretty
where
    S: Subscriber + for<'a> LookupSpan<'a>,
    N: for<'a> FormatFields<'a> + 'static,
{
    fn format_event(
        &self,
        _ctx: &FmtContext<'_, S, N>,
        mut w: Writer<'_>,
        event: &Event<'_>,
    ) -> fmt::Result {
        let mut f = Fields::default();
        event.record(&mut f);
        let meta = event.metadata();

        let tag = f
            .tag
            .take()
            .unwrap_or_else(|| default_tag(meta.target()))
            .to_lowercase();
        // Unknown names try the part before the dot ("voice.gateway" gets the "voice" colour), then fall back to white.
        let tag_color = system_color(&tag)
            .or_else(|| system_color(tag.split('.').next().unwrap_or("")))
            .unwrap_or(WHITE);

        let (mark, mark_color) = if f.ok {
            ("✔", GREEN)
        } else {
            match *meta.level() {
                Level::ERROR => ("✖", RED),
                Level::WARN => ("!", YELLOW),
                Level::INFO => ("›", GREEN),
                _ => ("•", MAGENTA),
            }
        };

        let time = Local::now().format("%H:%M:%S").to_string();
        let message = f.message.replace('\n', "\n    ");
        write!(
            w,
            "{} {} {} {}",
            self.paint(&self.fg(GRAY), &format!("[{time}]")),
            self.paint(&format!("1;{}", self.fg(tag_color)), &format!("[{tag}]")),
            self.paint(&self.fg(mark_color), mark),
            message
        )?;
        if tag == "network" {
            let field = |name: &str| {
                f.extras
                    .iter()
                    .find(|(field, _)| field == name)
                    .map(|(_, value)| value.trim_matches('"'))
            };
            if let (Some(download), Some(upload), Some(latency), Some(rating)) = (
                field("download_mbps"),
                field("upload_mbps"),
                field("latency_ms"),
                field("rating"),
            ) {
                let download = download
                    .parse::<f64>()
                    .map(|value| format!("{value:.2}"))
                    .unwrap_or_else(|_| download.to_string());
                let upload = upload
                    .parse::<f64>()
                    .map(|value| format!("{value:.2}"))
                    .unwrap_or_else(|_| upload.to_string());
                let latency = latency
                    .parse::<f64>()
                    .map(|value| format!("{value:.0}"))
                    .unwrap_or_else(|_| latency.to_string());
                let rating_color = match rating {
                    "godlike" => MAGENTA_BRIGHT,
                    "legendary" => MAGENTA_BRIGHT,
                    "elite" => CYAN_BRIGHT,
                    "exceptional" => MAGENTA_BRIGHT,
                    "excellent" => CYAN_BRIGHT,
                    "great" => GREEN_BRIGHT,
                    "good" => GREEN,
                    "fair" => YELLOW,
                    "degraded" => RED_BRIGHT,
                    _ => CYAN_BRIGHT,
                };
                write!(
                    w,
                    "Download={} Mbps, upload={} Mbps, latency={} ms, rating={}",
                    self.paint(&self.fg(CYAN_BRIGHT), &download),
                    self.paint(&self.fg(BLUE_BRIGHT), &upload),
                    self.paint(&self.fg(BLUE_BRIGHT), &latency),
                    self.paint(&self.fg(rating_color), rating),
                )?;
                return writeln!(w);
            }
        }
        for (k, v) in &f.extras {
            write!(w, " {}", self.paint(&self.fg(GRAY), &format!("{k}={v}")))?;
        }
        writeln!(w)
    }
}

/// Sets up logging. Colors are off when piped to a file or when NO_COLOR is set.
pub fn init(level: &str) {
    let color = std::io::stdout().is_terminal() && std::env::var_os("NO_COLOR").is_none();
    let truecolor = std::env::var("COLORTERM")
        .map(|v| v.contains("truecolor") || v.contains("24bit"))
        .unwrap_or(false);
    tracing_subscriber::fmt()
        .with_env_filter(EnvFilter::try_new(level).unwrap_or_else(|_| EnvFilter::new("info")))
        .event_format(Pretty { color, truecolor })
        .init();
}

/// For errors that happen before logging exists (the config is what tells us the log level).
pub fn early_error(tag: &str, msg: &str) {
    eprintln!("[{}] [{tag}] ✖ {msg}", Local::now().format("%H:%M:%S"));
}

pub fn generated_password_notice(password: &str, config_path: &str) {
    let time = Local::now().format("%H:%M:%S");
    eprintln!(
        "[{time}] [config] ! No server password was configured; generated one and saved it in {config_path}."
    );
    eprintln!("[{time}] [config] ! Generated password: {password}");
    eprintln!("[{time}] [config] ! Use it when connecting.");
}
