//! Spotify Connect from the app's side: the device picker (`d`), and following and steering
//! playback while it's on another device (a phone, a TV). Playing here stays with the engine.

use std::time::{Duration, Instant};

use crossterm::event::{KeyCode, KeyEvent};
use serde_json::json;

use super::{App, Msg, Repeat};
use crate::{api, devices};

impl App {
    /// The device playing, when it isn't this computer's Soloist: keys and the mouse steer it.
    pub fn remote(&self) -> Option<&str> {
        let a = self.connect.active.as_str();
        (!a.is_empty() && a != self.local_device).then_some(a)
    }

    pub fn device_name(&self, id: &str) -> String {
        match self.connect.device(id) {
            _ if id == self.local_device => "this computer".into(),
            Some(d) => d.name.clone(),
            None => "another device".into(),
        }
    }

    pub fn start_devices(&mut self) {
        if let Some(t) = self.devices_task.take() {
            t.abort();
        }
        self.devices_task = Some(devices::start(self.session.clone(), self.tx.clone()));
    }

    pub(super) fn on_devices(&mut self, mut st: devices::State) {
        let was = self.remote().map(str::to_owned);
        // a slider drag or keypress outruns Spotify's echo of it; keep ours a moment
        if self.vol_set_at.elapsed() < Duration::from_millis(1500)
            && let (Some(old), Some(new)) = (self.connect.device(&st.active), st.devices.iter_mut().find(|d| d.id == st.active))
        {
            new.volume = old.volume;
        }
        self.connect = st;
        if let Some(sel) = self.devices_open {
            self.devices_open = Some(sel.min(self.connect.devices.len().saturating_sub(1)));
        }
        if self.remote().is_some() {
            if was.is_none() {
                // moved off this computer: forget what the engine was about to do
                (self.awaiting, self.ahead, self.pending_seek, self.reload_at) = (None, None, None, None);
                self.status = format!("Playing on {}", self.device_name(&self.connect.active));
            }
            self.follow_remote();
        } else if was.is_some() {
            if self.connect.active == self.local_device && !self.local_device.is_empty() {
                // moved here: Soloist carries on from Spotify's state, and its events take over
                self.follow_remote();
                self.status = "Playing on this computer".into();
            } else {
                self.playing = false;
            }
        }
    }

    /// Show what the active device plays: its song, position and play/pause state.
    fn follow_remote(&mut self) {
        let c = &self.connect;
        (self.playing, self.pos_ms, self.pos_at) = (!c.paused, c.pos_ms, c.at.unwrap_or_else(Instant::now));
        if c.track.is_empty() || self.now.as_ref().is_some_and(|r| r.uri == c.track) {
            return;
        }
        // the title arrives with the details; until then the bar at least has the length
        self.now = Some(api::Row {
            uri: c.track.clone(),
            title: "…".into(),
            artist: String::new(),
            album: String::new(),
            duration_ms: c.duration_ms,
            kind: api::Kind::Track,
            art: None,
            added_at: 0,
            members: String::new(),
            plays: 0,
        });
        let (s, tx, uri) = (self.session.clone(), self.tx.clone(), c.track.clone());
        tokio::spawn(async move {
            if let Ok(Some(r)) = api::track_rows(&s, vec![uri]).await.map(|r| r.into_iter().next()) {
                let _ = tx.send(Msg::RemoteTrack(r));
            }
        });
    }

    pub(super) fn on_remote_track(&mut self, row: api::Row) {
        if let Some(now) = self.now.as_mut().filter(|n| n.uri == row.uri) {
            *now = row;
        }
    }

    /// Send a player command to the active device, if it's another one. Returns whether it was.
    fn send_remote(&mut self, endpoint: &str, fields: serde_json::Value) -> bool {
        let Some(to) = self.remote().map(str::to_owned) else { return false };
        devices::send(&self.session, &to, vec![devices::command(endpoint, fields)]);
        true
    }

    pub(super) fn remote_toggle(&mut self) -> bool {
        let endpoint = if self.playing { "pause" } else { "resume" };
        if !self.send_remote(endpoint, json!({})) {
            return false;
        }
        // at once, not when Spotify's echo comes back
        (self.pos_ms, self.pos_at) = (self.position_ms(), Instant::now());
        self.playing = !self.playing;
        true
    }

    pub(super) fn remote_skip(&mut self, forward: bool) -> bool {
        self.send_remote(if forward { "skip_next" } else { "skip_prev" }, json!({}))
    }

    pub(super) fn remote_seek(&mut self, ms: u32) -> bool {
        if !self.send_remote("seek_to", json!({ "value": ms, "position": ms })) {
            return false;
        }
        (self.pos_ms, self.pos_at) = (ms, Instant::now());
        true
    }

    pub(super) fn remote_volume(&mut self, pct: u32) -> bool {
        let Some(to) = self.remote().map(str::to_owned) else { return false };
        devices::set_volume(&self.session, &to, pct);
        if let Some(d) = self.connect.devices.iter_mut().find(|d| d.id == to) {
            d.volume = pct.min(100);
        }
        self.vol_set_at = Instant::now();
        true
    }

    pub(super) fn remote_shuffle(&mut self) -> bool {
        let on = !self.connect.shuffle;
        if !self.send_remote("set_shuffling_context", json!({ "value": on })) {
            return false;
        }
        self.connect.shuffle = on;
        self.status = format!("Shuffle {} on {}", if on { "on" } else { "off" }, self.device_name(&self.connect.active));
        true
    }

    /// `r` on another device: off → all → one, as here.
    pub(super) fn remote_repeat(&mut self) -> bool {
        let (ctx, track) = match self.remote_repeat_mode() {
            Repeat::Off => (true, false),
            Repeat::All => (false, true),
            Repeat::One => (false, false),
        };
        if !self.send_remote("set_options", json!({ "repeating_context": ctx, "repeating_track": track })) {
            return false;
        }
        (self.connect.repeat_context, self.connect.repeat_track) = (ctx, track);
        true
    }

    pub fn remote_repeat_mode(&self) -> Repeat {
        match (self.connect.repeat_context, self.connect.repeat_track) {
            (_, true) => Repeat::One,
            (true, _) => Repeat::All,
            _ => Repeat::Off,
        }
    }

    pub(super) fn remote_enqueue(&mut self, row: &api::Row) -> bool {
        let track = json!({ "uri": row.uri, "metadata": { "is_queued": "true" }, "provider": "queue" });
        if !self.send_remote("add_to_queue", json!({ "track": track })) {
            return false;
        }
        self.status = format!("Queued on {}: {}", self.device_name(&self.connect.active), row.title);
        true
    }

    /// Play `row` on the other device, inside the list it was picked from when that's one of
    /// Spotify's (a playlist, album, artist or Liked Songs), so the device carries on from it.
    pub(super) fn remote_play(&mut self, row: &api::Row) -> bool {
        let Some(to) = self.remote().map(str::to_owned) else { return false };
        let list = self.ctx_src.0.as_str();
        let in_list = list.starts_with("spotify:") && self.ctx.iter().any(|r| r.uri == row.uri);
        devices::send(&self.session, &to, vec![devices::play(in_list.then_some(list), &row.uri)]);
        (self.pos_ms, self.pos_at, self.playing) = (0, Instant::now(), true);
        self.now = Some(row.clone());
        true
    }

    /// The device's volume when it's another one.
    pub fn remote_volume_pct(&self) -> Option<u32> {
        self.remote().map(|id| self.connect.device(id).map_or(0, |d| d.volume))
    }

    // ------------------------------------------------------------ the picker

    pub(super) fn open_devices(&mut self) {
        let active = self.connect.devices.iter().position(|d| d.id == self.connect.active);
        self.devices_open = Some(active.unwrap_or(0));
        if self.connect.devices.is_empty() {
            self.status = "No devices yet: Spotify lists a phone or computer once its app is open".into();
        }
    }

    pub(super) fn on_devices_key(&mut self, sel: usize, k: KeyEvent) {
        let n = self.connect.devices.len().max(1);
        match k.code {
            KeyCode::Up | KeyCode::Char('k') => self.devices_open = Some((sel + n - 1) % n),
            KeyCode::Down | KeyCode::Char('j') => self.devices_open = Some((sel + 1) % n),
            KeyCode::Enter => {
                self.devices_open = None;
                let Some(d) = self.connect.devices.get(sel) else { return };
                if d.id == self.connect.active {
                    return;
                }
                let name = self.device_name(&d.id);
                devices::transfer(&self.session, &d.id, self.tx.clone());
                self.status = format!("Moving playback to {name}…");
            }
            _ => self.devices_open = None, // Esc, d, or any other key
        }
    }
}
