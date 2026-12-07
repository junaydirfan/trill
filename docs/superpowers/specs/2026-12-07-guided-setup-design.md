# Guided setup, Soloist required

## Why

New users drop off between installing trill and hearing music. Setup is four terminal steps
from the README, and when one is missing trill doesn't stop or explain: in `backend = auto`
it quietly plays through librespot, where many accounts get "Unavailable, skipping" on every
song, and on a new Mac it segfaulted before playing anything. Every message that does guide
the user says "quit and run `trill --…`". trill is being marketed now, so first-run failures
cost real users.

## Goals

- Typing `trill` on a fresh machine walks the user through everything it needs, then opens
  the library. No README needed after installing.
- Soloist is the only way trill plays. No silent fallback.

## Non-goals

- A setup screen drawn in the TUI (approach A below). Possible later; this design keeps the
  steps reusable for it.
- Making the Soloist key for the user: it needs a sign-in on developer.spotify.com.
- Changing how the library login (librespot session, browser OAuth) works.

## Anti-goals

- Any path where trill starts the library without a working player.
- Setup that needs the user to read the README or to quit and type another command.

## Approaches

- **A. Setup screen inside the TUI**: smoothest, most code (new screen, text input, async steps).
- **B. Guided steps in the terminal before the TUI starts** (picked): line-by-line prompts,
  reuses the existing `--update-soloist` and `--pair` code, works over SSH.
- **C. Clear stop messages only**: least code, but still sends users away to type commands.

B was picked (the user handed the choice to Claude): it gets the "type `trill` and you're
walked through" experience at a fraction of A's code, and can grow into A later.

## Design

### Setup steps, run by `trill` before anything else when something's missing

Checked in order; any step already satisfied is skipped silently. Plain stdout/stdin, no TUI.

1. **Key**: if `soloist_api_key()` is `None`, explain in two lines what it is, open
   `https://developer.spotify.com/dashboard` in the browser (the same way the login already
   opens a browser), and prompt `Paste the key (starts with spak_):`. Read without echo where
   the terminal allows (it's a secret). Accept anything that trims to a non-empty string
   starting with `spak_`; otherwise say so and ask again. Save to
   `config_dir/soloist_api_key`, creating the directory, mode 600 on Unix.
2. **Soloist**: if `soloist_bin()` is `None`, run the existing `update_soloist` download,
   with its output.
3. **Pairing**: if `soloist-data` is missing or empty, run the existing `pair_soloist`
   (Soloist `-p`, finishes by itself once the phone picks trill).

Then print `Starting trill.` and continue the normal startup. If a step fails (download error,
pairing exits non-zero, Ctrl-C), print what failed and exit non-zero; the next `trill` resumes
at the first unfinished step.

Not a terminal (stdin isn't a TTY, e.g. a script): don't prompt; print the missing step and
the command for it, exit 1.

`--update-soloist` and `--pair` stay as commands for re-doing a step (a new Soloist build
every 90 days, re-pairing).

### Dropping the librespot player

- Remove the `librespot-playback` dependency and the librespot engine, `LibrespotEvents` and
  the player setup in `main.rs`. librespot-core stays: it signs in and loads the library.
- Remove the `backend` setting (`auto | soloist | librespot`). An old config that still has
  it is ignored, not an error.
- Remove `soloist_missing` and the "Playing through librespot because…" status text. The
  "Unavailable" skip handling stays (Soloist can report it for region-locked songs).
- `Bitrate` currently comes from `librespot_playback::config`; replace it with trill's own
  small enum with the same values, and the same config spelling.

### Docs

README "Get started": the steps become "install, then run `trill`", with what the user will
be asked for (Premium, a key from the Spotify dashboard, their phone on the same Wi-Fi). The
troubleshooting entry about every song being skipped changes to match.

## Left to the builder

- Wording of the prompts (keep to the README's plain style).
- How to read the key without echo (crossterm raw mode is already a dependency).
- Tests: the key validation and the "which steps are missing" check as plain functions with
  unit tests; the download and pairing steps are existing code.
