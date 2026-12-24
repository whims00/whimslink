// whimslink/src/logger.rs
use chrono::Local;
use indicatif::{MultiProgress, ProgressBar, ProgressDrawTarget, ProgressStyle};
use std::{
    collections::BTreeMap,
    fmt,
    io::{self, IsTerminal, Write},
    sync::{Arc, Mutex, OnceLock, RwLock},
};
use tracing::{
    field::{Field, Visit},
    Event, Level, Metadata, Subscriber,
};
use tracing_subscriber::{
    fmt::writer::MakeWriter,
    fmt::{format::Writer, FmtContext, FormatEvent, FormatFields},
    layer::{Context, Filter, Layer, SubscriberExt},
    registry::LookupSpan,
    util::SubscriberInitExt,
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
        "panel" => CYAN_BRIGHT,
        "update" => BLUE_BRIGHT,
        // The JS launcher (index.js) logs with this tag; keep its ANSI
        // colour (36, cyan) and the "update" bright blue (94) in sync there.
        "launcher" => Color::Ansi(36),
        "process" => RED_BRIGHT,
        "ping" => GREEN,
        _ => return None,
    })
}

#[derive(Clone, Copy)]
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

    /// Clickable terminal hyperlink (OSC 8). Terminals show the underline on
    /// hover, the same as auto-detected links; plain output has no escapes.
    fn link(&self, target: &str, text: &str, params: &str) -> String {
        let styled = self.paint(params, text);
        if self.color && !target.is_empty() {
            format!("\x1b]8;;{target}\x1b\\{styled}\x1b]8;;\x1b\\")
        } else {
            styled
        }
    }

    /// Highlights http(s) URLs inside a log message (dashboard links,
    /// docs, etc.) in cyan, underlined, and clickable via OSC 8.
    fn linkify_message(&self, text: &str) -> String {
        if !self.color || !text.contains("http") {
            return text.to_string();
        }
        let mut out = String::with_capacity(text.len() + 32);
        let mut rest = text;
        loop {
            let Some(index) = [rest.find("http://"), rest.find("https://")]
                .into_iter()
                .flatten()
                .min()
            else {
                out.push_str(rest);
                break;
            };
            out.push_str(&rest[..index]);
            let after = &rest[index..];
            let end = after
                .char_indices()
                .find(|(_, ch)| {
                    ch.is_whitespace() || matches!(ch, ')' | ']' | '>' | '<' | '"' | '\'')
                })
                .map(|(i, _)| i)
                .unwrap_or(after.len());
            let raw = &after[..end];
            let url = raw.trim_end_matches(|ch| matches!(ch, '.' | ',' | ';' | ':' | '!' | '?'));
            let trail = &raw[url.len()..];
            if url.len() > 8 {
                out.push_str(&self.link(
                    url,
                    url,
                    &format!("1;{}", self.fg(CYAN_BRIGHT)),
                ));
            } else {
                out.push_str(url);
            }
            out.push_str(trail);
            rest = &after[end..];
        }
        out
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
            self.linkify_message(&message)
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
        if tag == "auth" {
            let field = |name: &str| {
                f.extras
                    .iter()
                    .find(|(field, _)| field == name)
                    .map(|(_, value)| value.trim_matches('"'))
            };
            let url = field("url");
            let code = field("code");
            let code_url = field("code_url").or(url);
            if url.is_some() || code.is_some() {
                if let Some(url) = url {
                    write!(
                        w,
                        " {}",
                        self.link(
                            url,
                            url,
                            &format!("1;{}", self.fg(CYAN_BRIGHT))
                        )
                    )?;
                }
                if let Some(code) = code {
                    write!(
                        w,
                        " {}",
                        self.link(
                            code_url.unwrap_or(""),
                            code,
                            &format!("1;{}", self.fg(YELLOW_BRIGHT))
                        )
                    )?;
                    if self.color {
                        // Best effort: put the code on the clipboard straight
                        // from the log line (OSC 52) in terminals that
                        // support it. Unsupported terminals ignore it safely.
                        use base64::Engine as _;
                        let encoded = base64::engine::general_purpose::STANDARD.encode(code);
                        write!(w, "\x1b]52;c;{encoded}\x07")?;
                    }
                }
                return writeln!(w);
            }
        }
        for (k, v) in &f.extras {
            write!(w, " {}", self.paint(&self.fg(GRAY), &format!("{k}={v}")))?;
        }
        writeln!(w)
    }
}

static FILTER_STATE: OnceLock<Arc<RwLock<FilterState>>> = OnceLock::new();

fn level_verbosity(level: Level) -> u8 {
    match level {
        Level::ERROR => 1,
        Level::WARN => 2,
        Level::INFO => 3,
        Level::DEBUG => 4,
        Level::TRACE => 5,
    }
}

fn level_allows(level: &Level, max: Option<Level>) -> bool {
    max.map_or(false, |max| level_verbosity(*level) <= level_verbosity(max))
}

struct FilterState {
    global: EnvFilter,
    tags: BTreeMap<String, Option<Level>>,
    max_tag_level: Option<Level>,
}

impl FilterState {
    fn from_config(config: &crate::config::LoggingConfig) -> Result<Self, String> {
        if !crate::config::log_level_is_valid(&config.level) {
            return Err(format!(
                "invalid logging.level {:?}; use error, warn, info, debug, trace, off, or a filter directive",
                config.level
            ));
        }
        let level = crate::config::normalize_log_level(&config.level);
        let global = EnvFilter::try_new(&level)
            .map_err(|error| format!("invalid logging.level {:?}: {error}", config.level))?;
        let mut tags = BTreeMap::new();
        let mut max_tag_level: Option<Level> = None;
        for (raw_tag, raw_level) in &config.tags {
            let tag = raw_tag.trim().to_ascii_lowercase();
            if tag.is_empty() {
                continue;
            }
            let parsed = crate::config::parse_log_tag_level(raw_level).ok_or_else(|| {
                format!(
                    "invalid logging.tags.{tag} = {raw_level:?}; use error, warn, info, debug, trace, or off"
                )
            })?;
            if let Some(level) = parsed {
                if max_tag_level
                    .map_or(true, |current| level_verbosity(level) > level_verbosity(current))
                {
                    max_tag_level = Some(level);
                }
            }
            tags.insert(tag, parsed);
        }
        Ok(Self {
            global,
            tags,
            max_tag_level,
        })
    }

    fn fallback() -> Self {
        Self {
            global: EnvFilter::new("info"),
            tags: BTreeMap::new(),
            max_tag_level: None,
        }
    }

    /// Dotted tags such as `voice.gateway` can be overridden by their
    /// shortened name (`voice = "debug"`) too, matching how colours are chosen.
    fn tag_level(&self, tag: &str) -> Option<Option<Level>> {
        if let Some(level) = self.tags.get(tag) {
            return Some(*level);
        }
        let base = tag.split('.').next().unwrap_or(tag);
        self.tags.get(base).copied()
    }
}

#[derive(Clone)]
struct LogFilter {
    state: Arc<RwLock<FilterState>>,
}

#[derive(Default)]
struct EventTag {
    tag: Option<String>,
}

impl Visit for EventTag {
    fn record_str(&mut self, field: &Field, value: &str) {
        if field.name() == "tag" {
            self.tag = Some(value.to_string());
        }
    }

    fn record_debug(&mut self, field: &Field, value: &dyn fmt::Debug) {
        if field.name() == "tag" {
            self.tag = Some(format!("{value:?}").trim_matches('"').to_string());
        }
    }
}

impl<S> Filter<S> for LogFilter {
    fn enabled(&self, meta: &Metadata<'_>, cx: &Context<'_, S>) -> bool {
        let state = self.state.read().unwrap_or_else(|error| error.into_inner());
        if state.global.enabled(meta, cx.clone()) {
            return true;
        }
        state
            .max_tag_level
            .map_or(false, |max| level_allows(meta.level(), Some(max)))
    }

    fn event_enabled(&self, event: &Event<'_>, cx: &Context<'_, S>) -> bool {
        let state = self.state.read().unwrap_or_else(|error| error.into_inner());
        let mut fields = EventTag::default();
        event.record(&mut fields);
        let tag = fields
            .tag
            .unwrap_or_else(|| default_tag(event.metadata().target()))
            .to_lowercase();
        if let Some(level) = state.tag_level(&tag) {
            return level_allows(event.metadata().level(), level);
        }
        state.global.enabled(event.metadata(), cx.clone())
    }
}

fn install_filter(config: &crate::config::LoggingConfig) -> LogFilter {
    let state = FilterState::from_config(config).unwrap_or_else(|_| FilterState::fallback());
    let state = Arc::new(RwLock::new(state));
    let _ = FILTER_STATE.set(Arc::clone(&state));
    LogFilter { state }
}

pub fn normalize_format(format: &str, json: bool) -> &'static str {
    if json {
        return "json";
    }
    match format.trim().to_ascii_lowercase().as_str() {
        "json" | "jsonl" => "json",
        _ => "text",
    }
}

/// Sets up logging with the configured global level, per-tag overrides and
/// text/json format. Colors are off when piped to a file or when NO_COLOR is set.
/// The filter state can be swapped at runtime by SIGHUP without a restart.
pub fn init_with_config(config: &crate::config::LoggingConfig) {
    let color = std::io::stdout().is_terminal() && std::env::var_os("NO_COLOR").is_none();
    let truecolor = std::env::var("COLORTERM")
        .map(|v| v.contains("truecolor") || v.contains("24bit"))
        .unwrap_or(false);
    let format = normalize_format(&config.format, config.json);
    let filter = install_filter(config);
    let registry = tracing_subscriber::registry();
    if format == "json" {
        registry
            .with(
                tracing_subscriber::fmt::layer()
                    .json()
                    .with_filter(filter),
            )
            .init();
        return;
    }
    // In-place redraws (indicatif) look right on a real terminal, but hosting
    // panels such as Pterodactyl allocate a PTY whose width does not match the
    // browser terminal, and their console keeps every redraw: each line shows
    // up two or three times, interleaved. Plain line logging is the default;
    // set WHIMSLINK_INTERACTIVE_LOGS=1 for the collapsing/progress display.
    if std::io::stdout().is_terminal() && interactive_logs_enabled() {
        let output = InteractiveOutput::new(
            MultiProgress::with_draw_target(ProgressDrawTarget::stdout()),
            Pretty { color, truecolor },
        );
        let _ = INTERACTIVE_OUTPUT.set(output.clone());
        registry
            .with(
                tracing_subscriber::fmt::layer()
                    .event_format(Pretty { color, truecolor })
                    .with_writer(InteractiveMakeWriter { output })
                    .with_filter(filter),
            )
            .init();
    } else {
        registry
            .with(
                tracing_subscriber::fmt::layer()
                    .event_format(Pretty { color, truecolor })
                    .with_filter(filter),
            )
            .init();
    }
}

/// Updates the active log filter and per-tag overrides at runtime (SIGHUP
/// hot reload). Invalid config keeps the existing filter.
pub fn reload_logging(config: &crate::config::LoggingConfig) -> Result<(), String> {
    let Some(state) = FILTER_STATE.get() else {
        return Err("logger has not been initialised yet".into());
    };
    let next = FilterState::from_config(config)?;
    *state.write().unwrap_or_else(|error| error.into_inner()) = next;
    Ok(())
}

fn interactive_logs_enabled() -> bool {
    std::env::var("WHIMSLINK_INTERACTIVE_LOGS")
        .map(|value| interactive_flag(&value))
        .unwrap_or(false)
}

fn interactive_flag(value: &str) -> bool {
    matches!(
        value.trim().to_ascii_lowercase().as_str(),
        "1" | "true" | "yes"
    )
}

static INTERACTIVE_OUTPUT: OnceLock<InteractiveOutput> = OnceLock::new();

#[derive(Clone)]
struct InteractiveOutput {
    multi: MultiProgress,
    pretty: Pretty,
    repeated: Arc<Mutex<Option<RepeatedLog>>>,
}

struct RepeatedLog {
    key: String,
    line: String,
    count: usize,
    bar: ProgressBar,
}

impl InteractiveOutput {
    fn new(multi: MultiProgress, pretty: Pretty) -> Self {
        Self {
            multi,
            pretty,
            repeated: Arc::new(Mutex::new(None)),
        }
    }

    fn write_event(&self, level: Level, target: &str, formatted: &str) -> io::Result<()> {
        let line = formatted.trim_end_matches(['\r', '\n']).to_owned();
        let key = format!("{level}\0{target}\0{}", without_timestamp(&line));
        let mut repeated = self
            .repeated
            .lock()
            .expect("interactive logger mutex poisoned");

        if let Some(previous) = repeated.as_mut().filter(|previous| previous.key == key) {
            previous.count += 1;
            previous.line = line;
            previous
                .bar
                .set_message(repeated_message(&previous.line, previous.count));
            return Ok(());
        }

        self.flush_repeated(&mut repeated)?;
        let bar = self.multi.add(ProgressBar::new_spinner());
        bar.set_style(ProgressStyle::with_template("{msg}").expect("static progress template"));
        bar.set_message(line.clone());
        *repeated = Some(RepeatedLog {
            key,
            line,
            count: 1,
            bar,
        });
        Ok(())
    }

    fn flush(&self) -> io::Result<()> {
        let mut repeated = self
            .repeated
            .lock()
            .expect("interactive logger mutex poisoned");
        self.flush_repeated(&mut repeated)
    }

    fn flush_repeated(&self, repeated: &mut Option<RepeatedLog>) -> io::Result<()> {
        let Some(previous) = repeated.take() else {
            return Ok(());
        };
        let result = self
            .multi
            .println(repeated_message(&previous.line, previous.count));
        previous.bar.finish_and_clear();
        result
    }

    fn progress(&self, tag: &str, total: usize, message: &str) -> ProgressBar {
        let bar = self.multi.add(ProgressBar::new(total as u64));
        bar.set_style(
            ProgressStyle::with_template("{msg} {pos}/{len}").expect("static progress template"),
        );
        bar.set_message(self.progress_message(tag, message, "›", GREEN));
        bar
    }

    fn finish_progress(&self, bar: &ProgressBar, tag: &str, summary: &str) -> io::Result<()> {
        let line = format!(
            "{} {}/{}",
            self.progress_message(tag, summary, "•", MAGENTA),
            bar.position(),
            bar.length().unwrap_or_else(|| bar.position())
        );
        let result = self.multi.println(line);
        bar.finish_and_clear();
        result
    }

    fn progress_message(
        &self,
        tag: &str,
        message: &str,
        marker: &str,
        marker_color: Color,
    ) -> String {
        let tag = tag.to_lowercase();
        let tag_color = system_color(&tag)
            .or_else(|| system_color(tag.split('.').next().unwrap_or("")))
            .unwrap_or(WHITE);
        let time = Local::now().format("%H:%M:%S").to_string();
        format!(
            "{} {} {} {}",
            self.pretty
                .paint(&self.pretty.fg(GRAY), &format!("[{time}]")),
            self.pretty.paint(
                &format!("1;{}", self.pretty.fg(tag_color)),
                &format!("[{tag}]")
            ),
            self.pretty.paint(&self.pretty.fg(marker_color), marker),
            message
        )
    }
}

fn without_timestamp(line: &str) -> &str {
    line.find(']').map_or(line, |end| &line[end + 1..])
}

fn repeated_message(line: &str, count: usize) -> String {
    if count > 1 {
        format!("{line} (repeated {count} times)")
    } else {
        line.to_owned()
    }
}

#[derive(Clone)]
struct InteractiveMakeWriter {
    output: InteractiveOutput,
}

struct InteractiveEventWriter {
    output: InteractiveOutput,
    level: Level,
    target: String,
}

impl<'a> MakeWriter<'a> for InteractiveMakeWriter {
    type Writer = InteractiveEventWriter;

    fn make_writer(&'a self) -> Self::Writer {
        InteractiveEventWriter {
            output: self.output.clone(),
            level: Level::INFO,
            target: String::new(),
        }
    }

    fn make_writer_for(&'a self, metadata: &Metadata<'_>) -> Self::Writer {
        InteractiveEventWriter {
            output: self.output.clone(),
            level: *metadata.level(),
            target: metadata.target().to_owned(),
        }
    }
}

impl Write for InteractiveEventWriter {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        let formatted = std::str::from_utf8(bytes)
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
        self.output
            .write_event(self.level, &self.target, formatted)?;
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// Displays a batch's current position on an interactive terminal. Call `inc`
/// after each item and `finish` with a summary and ordinary log fallback.
pub struct BatchProgress {
    bar: Option<ProgressBar>,
    output: Option<InteractiveOutput>,
    tag: String,
}

impl BatchProgress {
    fn new(output: Option<&InteractiveOutput>, tag: &str, total: usize, message: &str) -> Self {
        Self {
            bar: output.map(|output| output.progress(tag, total, message)),
            output: output.cloned(),
            tag: tag.to_owned(),
        }
    }

    pub fn inc(&self) {
        if let Some(bar) = &self.bar {
            bar.inc(1);
        }
    }

    pub fn finish(self, summary: impl fmt::Display, fallback_log: impl FnOnce(&str)) {
        let Self { bar, output, tag } = self;
        if let (Some(bar), Some(output)) = (bar, output) {
            if let Err(error) = output.finish_progress(&bar, &tag, &summary.to_string()) {
                eprintln!("[logger] Unable to finish progress output: {error}");
            }
        } else {
            fallback_log(&summary.to_string());
        }
    }
}

/// Starts an in-place batch line when stdout is an interactive terminal.
/// `fallback_log` preserves the usual tracing event when output is redirected.
pub fn progress_line(tag: &str, total: usize, message: &str) -> BatchProgress {
    BatchProgress::new(INTERACTIVE_OUTPUT.get(), tag, total, message)
}

/// Persists the last in-place entry before the application exits.
pub fn flush() {
    if let Some(output) = INTERACTIVE_OUTPUT.get() {
        if let Err(error) = output.flush() {
            eprintln!("[logger] Unable to flush terminal output: {error}");
        }
    }
}

/// For errors that happen before logging exists (the config is what tells us the log level).
pub fn early_error(tag: &str, msg: &str) {
    eprintln!("[{}] [{tag}] ✖ {msg}", Local::now().format("%H:%M:%S"));
}

#[cfg(test)]
mod tests {
    use super::*;
    use indicatif::InMemoryTerm;
    use std::sync::Mutex;

    fn terminal(rows: u16, cols: u16) -> (InteractiveOutput, InMemoryTerm) {
        let term = InMemoryTerm::new(rows, cols);
        let multi =
            MultiProgress::with_draw_target(ProgressDrawTarget::term_like(Box::new(term.clone())));
        (
            InteractiveOutput::new(
                multi,
                Pretty {
                    color: true,
                    truecolor: false,
                },
            ),
            term,
        )
    }

    fn event_line(time: &str, tag: &str, marker: &str, message: &str) -> String {
        format!(
            "\x1b[90m[{time}]\x1b[0m \x1b[1;94m[{tag}]\x1b[0m \x1b[33m{marker}\x1b[0m {message}\n"
        )
    }

    fn interactive_subscriber(output: InteractiveOutput) -> impl Subscriber {
        tracing_subscriber::registry().with(
            tracing_subscriber::fmt::layer()
                .event_format(Pretty {
                    color: true,
                    truecolor: false,
                })
                .with_writer(InteractiveMakeWriter { output }),
        )
    }

    #[test]
    fn repeated_wrapped_colored_message_updates_in_place() {
        let (output, term) = terminal(12, 32);
        let message = "a long message that wraps across multiple terminal rows";
        output
            .write_event(
                Level::WARN,
                "whimslink::resolve",
                &event_line("12:34:56", "resolve", "!", message),
            )
            .unwrap();
        output
            .write_event(
                Level::WARN,
                "whimslink::resolve",
                &event_line("12:34:57", "resolve", "!", message),
            )
            .unwrap();
        output.flush().unwrap();

        let screen = term.contents();
        assert!(screen.contains("12:34:57"));
        assert!(screen.contains("repeated"));
        assert!(screen.contains("2 times"));
        assert!(!screen.contains("12:34:56"));
        let formatted = term.contents_formatted();
        let colored = String::from_utf8_lossy(&formatted);
        assert!(colored.contains("\x1b[33m"));
    }

    #[test]
    fn batch_progress_updates_and_persists_its_summary() {
        let (output, term) = terminal(10, 48);
        let subscriber = interactive_subscriber(output.clone());
        tracing::subscriber::with_default(subscriber, || {
            let progress = BatchProgress::new(Some(&output), "resolve", 3, "Resolving tracks");
            assert!(term.contents().contains("0/3"));
            progress.inc();
            assert!(term.contents().contains("1/3"));
            progress.inc();
            assert!(term.contents().contains("2/3"));
            progress.finish("Resolved 2 tracks.", |_| panic!("unexpected fallback log"));
        });
        output.flush().unwrap();

        assert!(term.contents().contains("Resolved 2 tracks."));
        assert!(!term.contents().contains("Resolving tracks"));
    }

    #[test]
    fn warning_during_progress_is_visible_and_progress_resumes() {
        let (output, term) = terminal(12, 48);
        let progress = BatchProgress::new(Some(&output), "resolve", 4, "Resolving tracks");
        progress.inc();
        output
            .write_event(
                Level::WARN,
                "whimslink::resolve",
                &event_line(
                    "12:34:57",
                    "resolve",
                    "!",
                    "One track could not be resolved.",
                ),
            )
            .unwrap();
        progress.inc();
        output.flush().unwrap();

        let screen = term.contents();
        assert!(
            screen
                .replace('\n', "")
                .contains("One track could not be resolved."),
            "screen contents: {screen:?}"
        );
        assert!(screen.contains("Resolving tracks"));
        assert!(screen.contains("2/4"));
    }

    #[derive(Clone)]
    struct BufferWriter(Arc<Mutex<Vec<u8>>>);

    impl<'a> MakeWriter<'a> for BufferWriter {
        type Writer = Self;

        fn make_writer(&'a self) -> Self::Writer {
            self.clone()
        }
    }

    impl Write for BufferWriter {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(bytes);
            Ok(bytes.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn per_tag_levels_override_the_global_filter() {
        let config = crate::config::LoggingConfig {
            level: "info".into(),
            tags: BTreeMap::from([
                ("youtube".to_string(), "debug".to_string()),
                ("player".to_string(), "warn".to_string()),
                ("http".to_string(), "off".to_string()),
            ]),
            ..Default::default()
        };
        let filter = LogFilter {
            state: Arc::new(RwLock::new(FilterState::from_config(&config).unwrap())),
        };
        let bytes = Arc::new(Mutex::new(Vec::new()));
        let subscriber = tracing_subscriber::registry().with(
            tracing_subscriber::fmt::layer()
                .event_format(Pretty {
                    color: false,
                    truecolor: false,
                })
                .with_writer(BufferWriter(bytes.clone()))
                .with_filter(filter),
        );
        tracing::subscriber::with_default(subscriber, || {
            tracing::info!(tag = "youtube", "youtube info shown");
            tracing::debug!(tag = "youtube", "youtube debug shown");
            tracing::info!(tag = "player", "player info hidden");
            tracing::warn!(tag = "player", "player warn shown");
            tracing::debug!(tag = "http", "http debug hidden");
            tracing::warn!(tag = "http", "http warn hidden");
            tracing::debug!(tag = "resolve", "global debug hidden");
            tracing::info!(tag = "resolve", "global info shown");
        });
        let output = String::from_utf8(bytes.lock().unwrap().clone()).unwrap();
        assert!(output.contains("youtube info shown"), "{output:?}");
        assert!(output.contains("youtube debug shown"), "{output:?}");
        assert!(!output.contains("player info hidden"), "{output:?}");
        assert!(output.contains("player warn shown"), "{output:?}");
        assert!(!output.contains("http debug hidden"), "{output:?}");
        assert!(!output.contains("http warn hidden"), "{output:?}");
        assert!(!output.contains("global debug hidden"), "{output:?}");
        assert!(output.contains("global info shown"), "{output:?}");
    }

    #[test]
    fn auth_prompt_colours_the_link_and_code_without_showing_raw_fields() {
        let bytes = Arc::new(Mutex::new(Vec::new()));
        let subscriber = tracing_subscriber::fmt()
            .with_max_level(Level::DEBUG)
            .event_format(Pretty {
                color: true,
                truecolor: false,
            })
            .with_writer(BufferWriter(bytes.clone()))
            .finish();
        tracing::subscriber::with_default(subscriber, || {
            tracing::warn!(tag = "auth", "YouTube sign-in required (one-time setup).");
            tracing::info!(
                tag = "auth",
                url = "https://www.google.com/device",
                "Open this link:"
            );
            tracing::info!(
                tag = "auth",
                code = "RPC-ZLZ-CVM",
                code_url = "https://www.google.com/device?user_code=RPC-ZLZ-CVM",
                "Enter this code:"
            );
        });
        let output = String::from_utf8(bytes.lock().unwrap().clone()).unwrap();
        assert!(output.contains("Open this link: "), "{output:?}");
        assert!(output.contains("\x1b]8;;https://www.google.com/device\x1b"), "{output:?}");
        assert!(output.contains("\x1b[1;96mhttps://www.google.com/device\x1b[0m"), "{output:?}");
        assert!(output.contains("Enter this code: "), "{output:?}");
        // Code is also copied to the clipboard via OSC 52 (RPC-ZLZ-CVM in base64).
        assert!(output.contains("\x1b]52;c;UlBDLVpMWi1DVk0=\x07"), "{output:?}");
        assert!(output.contains("\x1b[1;93mRPC-ZLZ-CVM\x1b[0m"), "{output:?}");
        assert!(!output.contains("url="), "{output:?}");
        assert!(!output.contains(" code="), "{output:?}");
        assert!(!output.contains("code_url="), "{output:?}");
    }

    #[test]
    fn dashboard_urls_are_highlighted_and_clickable() {
        let bytes = Arc::new(Mutex::new(Vec::new()));
        let subscriber = tracing_subscriber::fmt()
            .with_max_level(Level::DEBUG)
            .event_format(Pretty {
                color: true,
                truecolor: false,
            })
            .with_writer(BufferWriter(bytes.clone()))
            .finish();
        tracing::subscriber::with_default(subscriber, || {
            tracing::info!(
                tag = "http",
                "Dashboard available at http://127.0.0.1:2333/."
            );
        });
        let output = String::from_utf8(bytes.lock().unwrap().clone()).unwrap();
        assert!(
            output.contains("\x1b]8;;http://127.0.0.1:2333/\x1b"),
            "{output:?}"
        );
        // Punctuation after the URL stays outside the link.
        assert!(
            output.contains("\x1b[1;96mhttp://127.0.0.1:2333/\x1b[0m\x1b]8;;\x1b\\."),
            "{output:?}"
        );
    }

    #[test]
    fn panel_and_update_tags_have_colours() {
        assert!(matches!(system_color("panel"), Some(_)));
        assert!(matches!(system_color("update"), Some(_)));
    }

    #[test]
    fn interactive_logs_are_opt_in_only() {
        // Panel PTYs (Pterodactyl etc.) report is_terminal() but garble
        // indicatif's in-place redraws, so the default must stay plain.
        assert!(interactive_flag("1"));
        assert!(interactive_flag("True"));
        assert!(interactive_flag(" yes "));
        assert!(!interactive_flag(""));
        assert!(!interactive_flag("0"));
        assert!(!interactive_flag("false"));
        assert!(!interactive_flag("anything"));
    }

    #[test]
    fn non_tty_keeps_plain_logging_and_disables_progress_rendering() {
        let bytes = Arc::new(Mutex::new(Vec::new()));
        let subscriber = tracing_subscriber::fmt()
            .with_max_level(Level::DEBUG)
            .event_format(Pretty {
                color: false,
                truecolor: false,
            })
            .with_writer(BufferWriter(bytes.clone()))
            .finish();

        tracing::subscriber::with_default(subscriber, || {
            let progress = BatchProgress::new(None, "resolve", 2, "Resolving tracks");
            progress.inc();
            progress.finish("Resolved 1 track.", |summary| {
                tracing::debug!(
                    target: "whimslink::sources::spotify",
                    tag = "resolve",
                    "{summary}"
                )
            });
            tracing::debug!(tag = "resolve", "same message");
            tracing::debug!(tag = "resolve", "same message");
        });

        let output = String::from_utf8(bytes.lock().unwrap().clone()).unwrap();
        assert!(output.contains("Resolved 1 track."));
        assert_eq!(
            output
                .lines()
                .filter(|line| line.contains("same message"))
                .count(),
            2
        );
        assert!(!output.contains("\x1b["));
    }
}
