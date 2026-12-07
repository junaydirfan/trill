//! First-run setup on the plain terminal, before the TUI starts: the Soloist key, the Soloist
//! download and pairing, each only when missing. A later `trill` resumes at the first
//! unfinished step.

use std::{
    fs,
    io::{IsTerminal, Write},
    path::{Path, PathBuf},
    process::{Command, Stdio},
};

use crate::config::Config;

const DASHBOARD: &str = "https://developer.spotify.com/dashboard";

#[derive(Debug, PartialEq)]
pub enum Step {
    Key,
    Soloist,
    Pair,
}

/// What still needs doing, in order. Nothing when trill uses an already-running Soloist.
pub fn missing(cfg: &Config) -> Vec<Step> {
    if cfg.soloist_ws.is_some() {
        return Vec::new();
    }
    // Soloist writes into its folder as soon as pairing starts, so a pairing cut short leaves
    // the marker behind instead of counting as paired.
    let paired = fs::read_dir(cfg.data_dir.join("soloist-data")).is_ok_and(|mut d| d.next().is_some())
        && !pairing_marker(cfg).exists();
    [
        (cfg.soloist_api_key().is_none(), Step::Key),
        (cfg.soloist_bin().is_none(), Step::Soloist),
        (!paired, Step::Pair),
    ]
    .into_iter()
    .filter_map(|(needed, step)| needed.then_some(step))
    .collect()
}

/// Exists while a pairing is under way; `pair_soloist` removes it once paired.
pub fn pairing_marker(cfg: &Config) -> PathBuf {
    cfg.data_dir.join("soloist-pairing")
}

/// A pasted key, cleaned up; an error says what's wrong with it.
pub fn clean_key(input: &str) -> Result<String, &'static str> {
    let key = input.trim().trim_start_matches('\u{feff}').trim();
    match key.strip_prefix("spak_") {
        Some(rest) if !rest.is_empty() => Ok(key.to_string()),
        _ => Err("That doesn't look like a Soloist key: it should start with spak_"),
    }
}

/// Ask for whatever's missing, then return 0 so trill starts; non-zero means stop with it.
pub fn run(cfg: &Config) -> i32 {
    let steps = missing(cfg);
    if steps.is_empty() {
        return 0;
    }
    let key_file = cfg.config_dir.join("soloist_api_key");
    if !std::io::stdin().is_terminal() {
        for step in &steps {
            eprintln!(
                "{}",
                match step {
                    Step::Key => format!("No Soloist key. Create one at {DASHBOARD} (Soloist API Key page) and save it to {}", key_file.display()),
                    Step::Soloist => "Soloist isn't installed. Run: trill --update-soloist".into(),
                    Step::Pair => "Soloist isn't paired yet. Run: trill --pair".into(),
                }
            );
        }
        return 1;
    }
    println!("trill needs a few things once, then it starts. You need Spotify Premium.\n");
    let total = steps.len();
    for (i, step) in steps.iter().enumerate() {
        print!("({}/{total}) ", i + 1);
        let code = match step {
            Step::Key => ask_key(&key_file),
            Step::Soloist => {
                println!("Soloist, Spotify's own player, which trill plays through.");
                crate::update_soloist(cfg)
            }
            Step::Pair => {
                println!("Pair Soloist with your Spotify account.");
                crate::pair_soloist(cfg)
            }
        };
        if code != 0 {
            eprintln!("\n{}", stop_hint(step, &key_file));
            return code;
        }
        println!();
    }
    println!("All set. Starting trill.");
    0
}

/// What to do after `step` failed. A key that only looked right fails at pairing, and setup
/// won't ask for it again while the file exists.
fn stop_hint(step: &Step, key_file: &Path) -> String {
    let again = "Setup stopped. Run trill again to carry on from this step.";
    match step {
        Step::Pair => format!(
            "{again}\nIf Soloist said the key is wrong, delete {} and run trill again: it asks for the key.",
            key_file.display()
        ),
        _ => again.into(),
    }
}

fn ask_key(key_file: &Path) -> i32 {
    println!("A Soloist key. Make one with your Premium account on Spotify's developer dashboard,");
    println!("on its Soloist API Key page. It's yours alone, so keep it private like a password.");
    println!("Opening {DASHBOARD}");
    open_url(DASHBOARD);
    loop {
        let Some(input) = read_secret("Paste the key (starts with spak_): ") else {
            return 130; // Ctrl-C
        };
        match clean_key(&input) {
            Ok(key) => {
                return match save_key(key_file, &key) {
                    Ok(()) => {
                        println!("Saved to {}", key_file.display());
                        0
                    }
                    Err(e) => {
                        eprintln!("Couldn't save the key to {}: {e}", key_file.display());
                        1
                    }
                };
            }
            Err(why) => println!("{why}"),
        }
    }
}

/// The key file, readable only by you on Linux and macOS.
fn save_key(path: &Path, key: &str) -> std::io::Result<()> {
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir)?;
    }
    let mut opts = fs::OpenOptions::new();
    opts.write(true).create(true).truncate(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut opts, 0o600);
    opts.open(path)?.write_all(format!("{key}\n").as_bytes())
}

#[derive(Debug, PartialEq)]
enum Typed {
    Char(char),
    Backspace,
    Enter,
    Cancel,
    Ignore,
}

/// One key while typing the secret. In raw mode a pasted line feed arrives as Ctrl-J (and a
/// carriage return can as Ctrl-M): both end the line rather than becoming part of the key.
fn key_action(k: crossterm::event::KeyEvent) -> Typed {
    use crossterm::event::{KeyCode, KeyModifiers};
    let ctrl = k.modifiers.contains(KeyModifiers::CONTROL);
    match k.code {
        KeyCode::Enter => Typed::Enter,
        KeyCode::Char('j' | 'm') if ctrl => Typed::Enter,
        KeyCode::Char('c') if ctrl => Typed::Cancel,
        KeyCode::Backspace => Typed::Backspace,
        KeyCode::Char(c) if !ctrl && !k.modifiers.contains(KeyModifiers::ALT) && !c.is_control() => Typed::Char(c),
        _ => Typed::Ignore,
    }
}

/// A line typed or pasted without showing it (a dot per character). None on Ctrl-C.
fn read_secret(prompt: &str) -> Option<String> {
    use crossterm::event::{Event, KeyEventKind, poll, read};
    let mut out = std::io::stdout();
    print!("{prompt}");
    let _ = out.flush();
    crossterm::terminal::enable_raw_mode().ok()?;
    let mut s = String::new();
    let done = loop {
        match read() {
            Ok(Event::Key(k)) if k.kind != KeyEventKind::Release => match key_action(k) {
                Typed::Enter => break true,
                Typed::Cancel => break false,
                Typed::Backspace => {
                    if s.pop().is_some() {
                        print!("\x08 \x08");
                    }
                }
                Typed::Char(c) => {
                    s.push(c);
                    print!("•");
                }
                Typed::Ignore => {}
            },
            Err(_) => break false,
            _ => {}
        }
        let _ = out.flush();
    };
    // the rest of a pasted CRLF (or anything typed after Enter) mustn't reach the TUI later
    while poll(std::time::Duration::ZERO).unwrap_or(false) && read().is_ok() {}
    let _ = crossterm::terminal::disable_raw_mode();
    println!();
    done.then_some(s)
}

/// Open a page in the browser; the URL is printed too, so failing quietly is fine.
fn open_url(url: &str) {
    #[cfg(target_os = "macos")]
    let mut c = Command::new("open");
    #[cfg(windows)]
    let mut c = {
        let mut c = Command::new("cmd");
        c.args(["/C", "start", ""]);
        c
    };
    #[cfg(all(unix, not(target_os = "macos")))]
    let mut c = Command::new("xdg-open");
    let _ = c.arg(url).stdout(Stdio::null()).stderr(Stdio::null()).spawn();
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;
    use std::{env, fs};

    #[test]
    fn key_cleanup() {
        assert_eq!(clean_key("  spak_abc123\r\n").unwrap(), "spak_abc123");
        assert_eq!(clean_key("\u{feff}spak_x").unwrap(), "spak_x");
        assert!(clean_key("https://developer.spotify.com/dashboard").is_err());
        assert!(clean_key("spak_").is_err());
        assert!(clean_key("").is_err());
    }

    #[test]
    fn missing_steps_in_order_and_external_soloist_skips_all() {
        if env::var_os("SOLOIST_API_KEY").is_some() {
            return; // the env var counts as a key
        }
        let dir = env::temp_dir().join(format!("trill-test-setup-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let mut cfg = Config::parse_for_test("");
        cfg.config_dir = dir.join("config");
        cfg.data_dir = dir.join("data");
        assert_eq!(missing(&cfg), [Step::Key, Step::Soloist, Step::Pair]);

        cfg.soloist_ws = Some("127.0.0.1:1".into());
        assert_eq!(missing(&cfg), []);
        cfg.soloist_ws = None;

        fs::create_dir_all(&cfg.config_dir).unwrap();
        fs::write(cfg.config_dir.join("soloist_api_key"), "spak_x\n").unwrap();
        assert_eq!(missing(&cfg), [Step::Soloist, Step::Pair]);

        // the default install location (a configured soloist_path is trusted as is)
        fs::create_dir_all(cfg.soloist_install_dir()).unwrap();
        fs::write(cfg.soloist_install_dir().join(crate::config::SOLOIST_EXE), "").unwrap();
        assert_eq!(missing(&cfg), [Step::Pair]);

        fs::create_dir_all(cfg.data_dir.join("soloist-data")).unwrap();
        assert_eq!(missing(&cfg), [Step::Pair]); // empty folder: never paired
        fs::write(cfg.data_dir.join("soloist-data").join("x"), "").unwrap();
        assert_eq!(missing(&cfg), []);
        // a pairing that was started but never finished
        fs::write(pairing_marker(&cfg), "").unwrap();
        assert_eq!(missing(&cfg), [Step::Pair]);
        fs::remove_file(pairing_marker(&cfg)).unwrap();
        assert_eq!(missing(&cfg), []);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn keys_while_typing_the_secret() {
        use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
        let k = |c, m| key_action(KeyEvent::new(c, m));
        assert_eq!(k(KeyCode::Enter, KeyModifiers::NONE), Typed::Enter);
        // a pasted line feed or carriage return in raw mode
        assert_eq!(k(KeyCode::Char('j'), KeyModifiers::CONTROL), Typed::Enter);
        assert_eq!(k(KeyCode::Char('m'), KeyModifiers::CONTROL), Typed::Enter);
        assert_eq!(k(KeyCode::Char('c'), KeyModifiers::CONTROL), Typed::Cancel);
        assert_eq!(k(KeyCode::Char('a'), KeyModifiers::NONE), Typed::Char('a'));
        assert_eq!(k(KeyCode::Char('A'), KeyModifiers::SHIFT), Typed::Char('A'));
        assert_eq!(k(KeyCode::Char('x'), KeyModifiers::ALT), Typed::Ignore);
        assert_eq!(k(KeyCode::Char('x'), KeyModifiers::CONTROL), Typed::Ignore);
        assert_eq!(k(KeyCode::Backspace, KeyModifiers::NONE), Typed::Backspace);
    }

    #[test]
    fn failed_pairing_points_at_the_key() {
        let key = std::path::Path::new("/home/me/.config/trill/soloist_api_key");
        assert!(stop_hint(&Step::Pair, key).contains("/home/me/.config/trill/soloist_api_key"));
        assert_eq!(stop_hint(&Step::Soloist, key), "Setup stopped. Run trill again to carry on from this step.");
    }
}
