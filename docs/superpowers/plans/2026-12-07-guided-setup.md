# Guided Setup, Soloist Required: Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** `trill` on a fresh machine walks the user through the Soloist key, the Soloist download and pairing, then opens the library; Soloist is the only player.

**Architecture:** A new `src/setup.rs` decides which steps are missing (pure, unit-tested) and runs them on stdin/stdout before startup, reusing `update_soloist` and `pair_soloist` from `main.rs`. The librespot player (engine variant, event mapper, player setup, `backend` setting, `normalise`, `soloist_missing`) is deleted; `Engine` becomes Soloist-only. `Bitrate` moves from `librespot_playback` to `config.rs`.

**Tech Stack:** Rust 2024, tokio, crossterm (already a dependency), librespot-core (library and login only).

**Spec:** `docs/superpowers/specs/2026-12-07-guided-setup-design.md`

## Global Constraints

- Build/test environment: this LXC can't build trill (no libpulse/pkg-config, no sudo). Use the `trill-build` container on the `docker` host: `rsync -a --delete --exclude target --exclude .git ./ docker:/srv/trill-build/src/` then `ssh docker 'docker exec -w /src trill-build cargo test --release --locked && docker exec -w /src trill-build cargo clippy --release --locked -- -D warnings'`. Task 1 creates it.
- CI must stay green on Linux, macOS and Windows (`cargo build/test/clippy --release --locked`). macOS/Windows only compile in CI, so keep platform `cfg`s intact.
- Key file: `config_dir/soloist_api_key`, mode 600 on Unix. Keys start with `spak_`.
- Dashboard URL: `https://developer.spotify.com/dashboard`.
- An old config line `backend = …` or `normalise = …` must be ignored, not an error (unknown keys already fall through in `Config::load`'s match; keep it that way).
- Copy style: plain sentences, no em dashes, matching the README.
- `soloist_ws` set (external Soloist daemon) means no setup steps at all.

## Review Focus

1. Pasted key with spaces, a trailing newline or Windows CRLF: trimmed and accepted.
2. Something other than a key pasted (a URL, the client id): rejected with a reason, asked again, nothing saved.
3. `soloist_ws` set: setup never runs, even with no key file and no Soloist installed.
4. Run without a terminal (script, pipe): no prompt, prints the missing step and its command, exit 1.
5. Interrupted setup (Ctrl-C after the key, before pairing): the next run skips the key and resumes at Soloist/pairing.

---

### Task 1: Build container, own `Bitrate`

**Files:**
- Modify: `src/config.rs` (import at line 29, field, parser at 114-119, tests)
- Modify: `src/audio.rs:19,347-362`
- Modify: `src/main.rs` (`PlayerConfig` still uses it until Task 2: convert there with `.into()` or leave the player block compiling via a `From` impl; delete in Task 2)

**Interfaces:**
- Produces: `pub enum Bitrate { B96, B160, B320 }` in `config.rs`, `Default` = `B320`, `Copy, Clone, Debug, PartialEq`.

- [ ] **Step 1: Create the build container** on `docker`: `docker run -d --name trill-build -v /srv/trill-build/src:/src -v trill-target:/src/target rust:latest sleep infinity`, then `docker exec trill-build sh -c 'apt-get update && apt-get install -y libpulse-dev libasound2-dev pkg-config libssl-dev && rustup component add clippy'`. Sync the tree and run the Global Constraints command on unchanged `master` code. Expected: all tests pass, clippy clean (baseline).
- [ ] **Step 2: Write the failing test** in `config.rs` tests:

```rust
#[test]
fn parses_bitrate() {
    assert_eq!(parse_bitrate("96"), Bitrate::B96);
    assert_eq!(parse_bitrate("160"), Bitrate::B160);
    assert_eq!(parse_bitrate("320"), Bitrate::B320);
    assert_eq!(parse_bitrate("junk"), Bitrate::B320);
}
```
- [ ] **Step 3: Run it.** Expected: FAIL, `parse_bitrate` / `Bitrate::B96` not found.
- [ ] **Step 4: Implement** `Bitrate` and `fn parse_bitrate(v: &str) -> Bitrate` in `config.rs`; use it in `Config::load`; switch `audio::write_soloist_prefs` to `crate::config::Bitrate` (B320→4, B160→3, B96→2, unchanged values). Add `impl From<Bitrate> for librespot_playback::config::Bitrate` in `main.rs` only for the player block that Task 2 deletes.
- [ ] **Step 5: Run the full check.** Expected: PASS, clippy clean.
- [ ] **Step 6: Commit** `git commit -am "config: trill's own Bitrate, no librespot_playback type"`

### Task 2: Remove the librespot player

**Files:**
- Modify: `Cargo.toml:45-48` (delete both `librespot-playback` lines and the now-empty `[target.'cfg(not(target_os = "linux"))'.dependencies]` header if nothing else is under it)
- Modify: `src/engine.rs` (module doc, `Engine`, all `match` arms, delete `LibrespotEvents`)
- Modify: `src/config.rs` (`Backend`, `backend`, `normalise`, `soloist_missing`, `use_soloist`, doc comment lines 9-10, test)
- Modify: `src/main.rs` (imports 31-36, 46; `soloist_cfg` block ~386; player block ~495-532; reconnect ~881; quit ~898; line 740; delete the Task 1 `From` impl)
- Modify: `src/app.rs:299,501,1401-1404` and every `is_soloist()` call site (`app.rs`, `app/remote.rs:169`, `app/extras.rs:199,226`)

**Interfaces:**
- Consumes: `config::Bitrate` (Task 1).
- Produces: `pub struct Engine { tx: UnboundedSender<String>, pid: Option<u32> }` with the same public methods minus `is_soloist` and `preload`; `pid()` returns `self.pid`. `start_soloist` returns it. `Config` has no `backend`, `normalise`, `soloist_missing`, `use_soloist`.

- [ ] **Step 1: Rewrite the config test** `finds_windows_saved_key_and_says_what_is_missing` → `finds_windows_saved_key`: drop the `backend`/`normalise` fields and the `soloist_missing` assert; keep the `.txt` + BOM + CRLF assert. Add:

```rust
#[test]
fn ignores_removed_settings() {
    let cfg = Config::parse_for_test("backend = librespot\nnormalise = true\nbitrate = 160\n");
    assert_eq!(cfg.bitrate, Bitrate::B160);
}
```
`Config::parse_for_test(text: &str) -> Config` (`#[cfg(test)]`): split `Config::load`'s line loop into `fn apply(&mut self, text: &str)` so tests can feed text; `load` reads the file and calls it.
- [ ] **Step 2: Run it.** Expected: FAIL to compile (`parse_for_test` missing).
- [ ] **Step 3: Implement the config side**: `apply`, `parse_for_test`, delete `Backend` and the four members. Startup: `soloist_cfg` is always `soloist_opts(&cfg)` unless `--preview`; on `Err` print it and return 1 (Task 3 makes that path unreachable for interactive runs).
- [ ] **Step 4: Implement the engine side**: `Engine` struct as above; every former `match` keeps only its Soloist arm; delete `preload` and its caller(s) (`grep -n "preload(" src`), `LibrespotEvents`, the `else` player block in `main.rs`, the `set_session` reconnect branch, `soloist_missing` in `App`. Each `if engine.is_soloist()` keeps its body; each `if !engine.is_soloist()` loses its body; `app.rs:1401-1404` becomes `format!("Unavailable: {title}, skipping")`. `EngineEvent::PreloadNext` stays only if Soloist still sends it (`grep -n PreloadNext src`); otherwise delete it with its handler.
- [ ] **Step 5: Run the full check.** Expected: PASS, clippy clean, `grep -rn "librespot_playback\|Librespot\|is_soloist\|soloist_missing\|normalise" src` returns nothing except the `librespot_core`/`librespot_oauth` uses.
- [ ] **Step 6: Commit** `git commit -am "Drop the librespot player: Soloist is the only engine"`

### Task 3: Guided setup

**Files:**
- Create: `src/setup.rs`
- Modify: `src/main.rs` (`mod setup;`, call before the startup block, after the flag handling at ~120-130)
- Modify: `src/config.rs` doc comment (key line)

**Interfaces:**
- Consumes: `Config::soloist_api_key`, `Config::soloist_bin`, `Config::soloist_ws`, `Config::config_dir`, `Config::data_dir`; `main::update_soloist(&Config) -> i32`, `main::pair_soloist(&Config) -> i32` (make them `pub(crate)`).
- Produces:
  - `#[derive(Debug, PartialEq)] pub enum Step { Key, Soloist, Pair }`
  - `pub fn missing(cfg: &Config) -> Vec<Step>`: empty when `soloist_ws` is set; otherwise `Key` if no key, `Soloist` if no binary, `Pair` if `data_dir/soloist-data` is missing or has no entries, in that order.
  - `pub fn clean_key(input: &str) -> Result<String, &'static str>`: trims whitespace and a BOM; `Ok` if it starts with `spak_` and has more after it; `Err("That doesn't look like a Soloist key: it should start with spak_")` otherwise.
  - `pub fn run(cfg: &Config) -> i32`: 0 when nothing was missing or every step finished, else the failing step's code.

- [ ] **Step 1: Write the failing tests** in `setup.rs`:

```rust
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
    // temp dirs as in config's key test; SOLOIST_API_KEY unset or return early
    // fresh: [Key, Soloist, Pair]
    // after writing config_dir/soloist_api_key: [Soloist, Pair]
    // after creating soloist_path file: [Pair]
    // after creating data_dir/soloist-data/x: []
    // with soloist_ws = Some("127.0.0.1:1") on the fresh config: []
}
```
Tests build `Config` with `Config::parse_for_test("")` (Task 2) and then set `config_dir`, `data_dir`, `soloist_path`, `soloist_ws`.
- [ ] **Step 2: Run them.** Expected: FAIL, module/functions missing.
- [ ] **Step 3: Implement `missing` and `clean_key`.** Run. Expected: PASS.
- [ ] **Step 4: Implement `run`**:
  - Nothing missing → return 0, print nothing.
  - stdin not a terminal (`std::io::IsTerminal`) → print one line per missing step with its fix (`Key`: "No Soloist key. Create one at <dashboard URL> and save it to <path>"; `Soloist`: "Run: trill --update-soloist"; `Pair`: "Run: trill --pair"), return 1.
  - Else print `trill needs a few things once.` then each step as `(n/total) …`:
    - `Key`: two lines on what the key is (made with your Premium account on Spotify's developer dashboard, Soloist API Key page, keep it private); try to open the dashboard (`open` on macOS, `xdg-open` on Linux, `cmd /C start ""` on Windows; ignore failure, the URL is printed either way); prompt `Paste the key (starts with spak_): `; read with echo off (crossterm raw mode, collect chars until Enter, Backspace deletes, Ctrl-C restores the terminal and returns 130; print `•` per char); `clean_key`, on `Err` print it and prompt again; write the file (create `config_dir`; on Unix create with mode 0o600 via `OpenOptionsExt`).
    - `Soloist`: `update_soloist(cfg)`; non-zero → return it.
    - `Pair`: `pair_soloist(cfg)`; non-zero → return it.
  - Finish with `Starting trill.` and return 0.
- [ ] **Step 5: Wire it** in `main.rs` right after the `--pair` flag handling: `if !preview { let code = setup::run(&cfg); if code != 0 { std::process::exit(code) } }` (compute `preview` there or check the `--preview` arg the same way the startup does). `soloist_opts`'s errors remain for the non-interactive path.
- [ ] **Step 6: Run the full check.** Expected: PASS, clippy clean.
- [ ] **Step 7: Manual run in the container** with an empty `HOME`: `docker exec -it -e HOME=/tmp/h trill-build /src/target/release/trill`. Expected: the key prompt; pasting `nope` gives the error and re-prompts; `spak_test` saves `/tmp/h/.config/trill/soloist_api_key` with mode 600 (`stat -c %a` → 600); then the Soloist download starts. Then `echo | docker exec -i …` (no TTY) prints the missing-step lines and exits 1.
- [ ] **Step 8: Commit** `git add src/setup.rs && git commit -am "Guided first-run setup: key, Soloist download and pairing"`

### Task 4: README

**Files:**
- Modify: `README.md` ("Get started" steps 2-4, the "Every song is skipped" troubleshooting entry, the get-started SVG alt text, `trill --help` text in `main.rs:95-98` if it says "first run opens a browser")

- [ ] **Step 1: Rewrite "Get started"**: step 1 install (unchanged), step 2 "Run `trill`" with what it asks for: Spotify Premium, a Soloist key from the dashboard (trill opens the page), and the phone on the same Wi-Fi for pairing once. Keep the "Updating" and second-computer notes; keep `--update-soloist` (every 90 days) and `--pair`.
- [ ] **Step 2: Troubleshooting**: replace "Every song is skipped with Unavailable" (it described the fallback) with a short "Setup stopped halfway: run `trill` again, it continues where it stopped."
- [ ] **Step 3: Check** `grep -n "librespot gets refused\|backend" README.md` still reads correctly (the intro's "plays where librespot gets refused" stays true). `get-started.svg` is generated by `assets/readme/make.py`: update its step text there and regenerate if the script runs here; otherwise note it in the PR.
- [ ] **Step 4: Commit** `git commit -am "README: run trill and it walks you through setup"`
