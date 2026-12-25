//! Paths, user config and an opt-in file logger.
//!
//! Config lives in `$XDG_CONFIG_HOME/trill/config` as plain `key = value` lines:
//!
//! ```text
//! bitrate = 320          # 96 | 160 | 320
//! client_id = <id>       # optional: your own Spotify app, used only for search
//! audio_cache_mb = 0     # 0 disables the on-disk audio cache
//! device_name = trill  # name shown in Spotify Connect device lists (Soloist)
//! soloist_cache_mb = 200
//! soloist_path =         # default: ~/.local/share/trill/soloist/soloist, then $PATH
//! soloist_ws =           # host:port of an already-running Soloist daemon to use instead
//! remap = right:enter left:backspace   # make one key act as another in the lists
//! ```
//!
//! The Soloist API key is read from `$SOLOIST_API_KEY` or `~/.config/trill/soloist_api_key`;
//! on first run trill asks for it and saves it there (see `setup.rs`).

use std::{
    collections::HashMap,
    env, fs,
    io::Write,
    path::PathBuf,
    sync::Mutex,
};

use crossterm::event::KeyCode;

pub const SOLOIST_EXE: &str = if cfg!(windows) { "soloist.exe" } else { "soloist" };

/// Streaming quality Soloist is asked for, in kbps.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Bitrate {
    B96,
    B160,
    #[default]
    B320,
}

fn parse_bitrate(v: &str) -> Bitrate {
    match v {
        "96" => Bitrate::B96,
        "160" => Bitrate::B160,
        _ => Bitrate::B320,
    }
}

pub struct Config {
    pub device_name: String,
    pub soloist_cache_mb: u64,
    pub soloist_path: Option<PathBuf>,
    pub soloist_ws: Option<String>,
    pub data_dir: PathBuf,
    pub bitrate: Bitrate,
    pub client_id: Option<String>,
    pub audio_cache_mb: u64,
    /// Run the PipeWire equalizer (default on; `eq = off` to skip it entirely).
    pub eq: bool,
    /// Album art in the terminal (default on; `art = off` to hide it).
    pub art: bool,
    /// Clicks and the wheel (default on; `mouse = off` keeps the terminal's own text selection).
    pub mouse: bool,
    /// `remap = right:enter left:backspace`: in the lists, the first key acts as the second.
    pub remap: HashMap<KeyCode, KeyCode>,
    pub cache_dir: PathBuf,
    pub config_dir: PathBuf,
}

fn xdg(var: &str, fallback: &str) -> PathBuf {
    let base = env::var_os(var)
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            // Windows has no HOME; USERPROFILE is C:\Users\<name>, so paths match the other systems.
            let home = env::var_os("HOME").or_else(|| env::var_os("USERPROFILE")).unwrap_or_else(|| "/tmp".into());
            PathBuf::from(home).join(fallback)
        });
    let dir = base.join("trill");
    // trill was called cachify: carry its login, Soloist pairing and settings over once.
    // shortcut: drop this migration once old installs are gone.
    let old = base.join("cachify");
    if !dir.exists() && old.is_dir() && fs::rename(&old, &dir).is_ok() {
        eprintln!("trill used to be called cachify: moved {} to {}", old.display(), dir.display());
    }
    dir
}

impl Config {
    pub fn load() -> Self {
        let mut cfg = Config::defaults(
            xdg("XDG_CONFIG_HOME", ".config"),
            xdg("XDG_CACHE_HOME", ".cache"),
            xdg("XDG_DATA_HOME", ".local/share"),
        );
        if let Ok(text) = fs::read_to_string(cfg.config_dir.join("config")) {
            cfg.apply(&text);
        }
        cfg
    }

    fn defaults(config_dir: PathBuf, cache_dir: PathBuf, data_dir: PathBuf) -> Self {
        Config {
            device_name: "trill".into(),
            soloist_cache_mb: 200,
            soloist_path: None,
            soloist_ws: None,
            data_dir,
            bitrate: Bitrate::B320,
            client_id: None,
            audio_cache_mb: 0,
            eq: cfg!(target_os = "linux"), // PipeWire filter-chain; there is none on macOS
            art: true,
            mouse: true,
            remap: HashMap::new(),
            cache_dir,
            config_dir,
        }
    }

    /// Settings from the config file's text. Unknown keys (including the removed `backend`
    /// and `normalise`) are ignored.
    fn apply(&mut self, text: &str) {
        for line in text.lines() {
            // a comment is a line starting with #, or " #" after a value; "Den #2" keeps its #
            let line = line.trim();
            let line = if line.starts_with('#') { "" } else { line.split(" #").next().unwrap_or("").trim() };
            let Some((k, v)) = line.split_once('=') else { continue };
            let (k, v) = (k.trim(), v.trim().trim_matches('"'));
            match k {
                "bitrate" => self.bitrate = parse_bitrate(v),
                "client_id" if !v.is_empty() => self.client_id = Some(v.to_string()),
                "audio_cache_mb" => self.audio_cache_mb = v.parse().unwrap_or(0),
                "eq" => self.eq = !matches!(v, "off" | "false" | "no" | "0"),
                "art" => self.art = !matches!(v, "off" | "false" | "no" | "0"),
                "mouse" => self.mouse = !matches!(v, "off" | "false" | "no" | "0"),
                "device_name" if !v.is_empty() => self.device_name = v.to_string(),
                "soloist_cache_mb" => self.soloist_cache_mb = v.parse().unwrap_or(200),
                "soloist_path" if !v.is_empty() => self.soloist_path = Some(PathBuf::from(v)),
                "soloist_ws" if !v.is_empty() => self.soloist_ws = Some(v.to_string()),
                "remap" => self.remap = parse_remap(v),
                _ => {}
            }
        }
    }

    #[cfg(test)]
    pub fn parse_for_test(text: &str) -> Self {
        let none = PathBuf::from("/nonexistent/trill-test");
        let mut cfg = Config::defaults(none.clone(), none.clone(), none);
        cfg.apply(text);
        cfg
    }
}

/// `right:enter left:backspace` -> {Right: Enter, Left: Backspace}; pairs that don't parse are skipped.
fn parse_remap(v: &str) -> HashMap<KeyCode, KeyCode> {
    v.split_whitespace()
        .filter_map(|pair| {
            let (from, to) = pair.split_once(':')?;
            Some((parse_key(from)?, parse_key(to)?))
        })
        .collect()
}

fn parse_key(s: &str) -> Option<KeyCode> {
    let mut chars = s.chars();
    if let (Some(c), None) = (chars.next(), chars.next()) {
        return Some(KeyCode::Char(c));
    }
    Some(match s.to_ascii_lowercase().as_str() {
        "enter" => KeyCode::Enter,
        "backspace" => KeyCode::Backspace,
        "esc" => KeyCode::Esc,
        "tab" => KeyCode::Tab,
        "space" => KeyCode::Char(' '),
        "left" => KeyCode::Left,
        "right" => KeyCode::Right,
        "up" => KeyCode::Up,
        "down" => KeyCode::Down,
        "home" => KeyCode::Home,
        "end" => KeyCode::End,
        "pageup" => KeyCode::PageUp,
        "pagedown" => KeyCode::PageDown,
        _ => return None,
    })
}

impl Config {
    pub fn soloist_api_key(&self) -> Option<String> {
        // Windows hides extensions, so a key saved from Notepad is often soloist_api_key.txt,
        // and some editors start the file with a byte-order mark.
        env::var("SOLOIST_API_KEY")
            .ok()
            .or_else(|| fs::read_to_string(self.config_dir.join("soloist_api_key")).ok())
            .or_else(|| fs::read_to_string(self.config_dir.join("soloist_api_key.txt")).ok())
            .map(|k| k.trim().trim_start_matches('\u{feff}').trim().to_string())
            .filter(|k| !k.is_empty())
    }

    /// Where `--update-soloist` installs the binary.
    pub fn soloist_install_dir(&self) -> PathBuf {
        self.data_dir.join("soloist")
    }

    pub fn soloist_bin(&self) -> Option<PathBuf> {
        if let Some(p) = &self.soloist_path {
            return Some(p.clone());
        }
        let local = self.soloist_install_dir().join(SOLOIST_EXE);
        if local.is_file() {
            return Some(local);
        }
        env::split_paths(&env::var_os("PATH")?).map(|d| d.join(SOLOIST_EXE)).find(|p| p.is_file())
    }
}

/// Minimal logger: only active when `TRILL_LOG` is set (e.g. `TRILL_LOG=debug`).
/// Writes to `$XDG_CACHE_HOME/trill/trill.log` so it never disturbs the TUI.
struct FileLogger {
    file: Mutex<fs::File>,
    level: log::LevelFilter,
}

impl log::Log for FileLogger {
    fn enabled(&self, m: &log::Metadata) -> bool {
        m.level() <= self.level
    }
    fn log(&self, r: &log::Record) {
        if self.enabled(r.metadata())
            && let Ok(mut f) = self.file.lock()
        {
            let _ = writeln!(f, "[{} {}] {}", r.level(), r.target(), r.args());
        }
    }
    fn flush(&self) {}
}

pub fn init_logger(cache_dir: &std::path::Path) {
    let Ok(level) = env::var("TRILL_LOG") else { return };
    let level = level.parse().unwrap_or(log::LevelFilter::Info);
    let _ = fs::create_dir_all(cache_dir);
    let Ok(file) = fs::File::create(cache_dir.join("trill.log")) else { return };
    let logger = Box::leak(Box::new(FileLogger { file: Mutex::new(file), level }));
    if log::set_logger(logger).is_ok() {
        log::set_max_level(level);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_windows_saved_key() {
        if env::var_os("SOLOIST_API_KEY").is_some() {
            return; // the env var wins over the file
        }
        let dir = env::temp_dir().join(format!("trill-test-key-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let mut cfg = Config::parse_for_test("");
        cfg.config_dir = dir.clone();
        assert_eq!(cfg.soloist_api_key(), None);
        // Notepad on Windows: .txt added, byte-order mark, CRLF
        fs::write(dir.join("soloist_api_key.txt"), "\u{feff}spak_test\r\n").unwrap();
        assert_eq!(cfg.soloist_api_key().as_deref(), Some("spak_test"));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn ignores_removed_settings() {
        let cfg = Config::parse_for_test("backend = librespot\nnormalise = true\nbitrate = 160\n");
        assert_eq!(cfg.bitrate, Bitrate::B160);
    }

    #[test]
    fn parses_bitrate() {
        assert_eq!(parse_bitrate("96"), Bitrate::B96);
        assert_eq!(parse_bitrate("160"), Bitrate::B160);
        assert_eq!(parse_bitrate("320"), Bitrate::B320);
        assert_eq!(parse_bitrate("junk"), Bitrate::B320);
    }

    #[test]
    fn parses_remap() {
        let m = parse_remap("right:enter Left:BackSpace x:space bogus:enter j");
        assert_eq!(m.get(&KeyCode::Right), Some(&KeyCode::Enter));
        assert_eq!(m.get(&KeyCode::Left), Some(&KeyCode::Backspace));
        assert_eq!(m.get(&KeyCode::Char('x')), Some(&KeyCode::Char(' ')));
        assert_eq!(m.len(), 3);
    }
}
