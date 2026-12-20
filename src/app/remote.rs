//! Spotify Connect from the app's side: the device picker (`d`), following and steering
//! playback on another device (a phone, a TV), and playing Spotify's own lists here.
//!
//! A playlist, album, artist or Liked Songs plays as Spotify's list (`spotify_list`), here or
//! on another device: Spotify then picks what comes next, so moving playback to the phone
//! keeps the rest of the list, and the phone's queue and skips show up here. trill keeps its
//! own play order for what Spotify can't play that way: For You, search results, smart
//! shuffle, a narrowed list and `P` on a list of albums.

use std::{
    sync::Arc,
    time::{Duration, Instant},
};

use crossterm::event::{KeyCode, KeyEvent};
use serde_json::json;

use super::{App, Msg, QSrc, Repeat, Rows, Sort, sortable};
use crate::{api, devices};

/// Spotify's name for a sort order (what its own apps send when you play a sorted list).
fn spotify_sort(s: Sort) -> Option<&'static str> {
    match s {
        Sort::Added => Some("added_at DESC"),
        Sort::Original => None,
        Sort::Title => Some("title"),
        Sort::Artist => Some("artist_name"),
        Sort::Album => Some("album_title"),
        Sort::Duration => Some("duration"),
    }
}

/// Lists Spotify can play itself, in trill's order.
fn spotify_list_uri(uri: &str) -> bool {
    ["spotify:playlist:", "spotify:album:", "spotify:artist:"].iter().any(|p| uri.starts_with(p))
        || (uri.starts_with("spotify:user:") && uri.ends_with(":collection"))
}

impl App {
    /// The device playing, when it isn't this computer's Soloist: keys and the mouse steer it.
    pub fn remote(&self) -> Option<&str> {
        let a = self.connect.active.as_str();
        (!a.is_empty() && a != self.local_device).then_some(a)
    }

    /// Where Spotify-side commands (skip, shuffle, repeat, queue) go: the other device playing,
    /// or this computer's Soloist while it plays a Spotify list.
    fn connect_target(&self) -> Option<String> {
        match self.remote() {
            Some(id) => Some(id.to_owned()),
            None => (self.spotify_list && !self.local_device.is_empty()).then(|| self.local_device.clone()),
        }
    }

    /// Whether Spotify's state is what plays next (shuffle, repeat, the queue), not trill's.
    pub fn spotify_drives(&self) -> bool {
        self.remote().is_some() || (self.spotify_list && !self.local_device.is_empty() && self.connect.active == self.local_device)
    }

    /// Shuffle, smart shuffle and repeat as they apply to what's playing.
    pub fn shown_modes(&self) -> (bool, bool, Repeat) {
        if self.spotify_drives() {
            let repeat = match (self.connect.repeat_context, self.connect.repeat_track) {
                (_, true) => Repeat::One,
                (true, _) => Repeat::All,
                _ => Repeat::Off,
            };
            (self.connect.shuffle, false, repeat)
        } else {
            (self.shuffle, self.smart, self.repeat)
        }
    }

    /// `uri` waits in the queue (added with `a`, here or on the phone).
    pub fn is_queued(&self, uri: &str) -> bool {
        if self.spotify_drives() {
            self.connect.next.iter().any(|u| u.queued && u.uri == uri)
        } else {
            self.queue.iter().any(|q| q.uri == uri)
        }
    }

    pub fn queued_count(&self) -> usize {
        if self.spotify_drives() { self.connect.next.iter().filter(|u| u.queued).count() } else { self.queue.len() }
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
        let here = !self.local_device.is_empty() && self.connect.active == self.local_device;
        if self.remote().is_some() {
            if was.is_none() {
                // moved off this computer: forget what the engine was about to do
                (self.awaiting, self.ahead, self.pending_seek, self.reload_at) = (None, None, None, None);
                self.status = format!("Playing on {}", self.device_name(&self.connect.active));
            }
            self.follow_remote();
        } else if was.is_some() {
            if here {
                // moved here: Soloist carries on from Spotify's state, and its events take over
                self.follow_remote();
                self.status = "Playing on this computer".into();
            } else {
                self.playing = false;
            }
        }
        // Here, Spotify says whether a list plays (also one the phone started on Soloist), once
        // its state is about the song playing (not one from before trill's latest load).
        if here && self.now.as_ref().is_some_and(|n| n.uri == self.connect.track) {
            self.spotify_list = devices::is_list(&self.connect.context);
        }
        self.refresh_queue_view();
    }

    /// Show what the active device plays: its song, position and play/pause state.
    fn follow_remote(&mut self) {
        let c = &self.connect;
        (self.playing, self.pos_ms, self.pos_at) = (!c.paused, c.pos_ms, c.at.unwrap_or_else(Instant::now));
        if c.track.is_empty() || self.now.as_ref().is_some_and(|r| r.uri == c.track) {
            return;
        }
        // the title arrives with the details; until then the bar at least has the length
        self.now = Some(placeholder(&c.track, "…", c.duration_ms));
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

    /// Whether `rows` (from `play_list`) play as Spotify's list: the open list itself, whole,
    /// one Spotify can play, without smart shuffle, and with a Connect device to play it on.
    pub(super) fn plays_as_list(&self, rows: &Rows) -> bool {
        spotify_list_uri(&self.view.uri)
            && Arc::ptr_eq(rows, &self.view.rows)
            && self.view.find.is_empty()
            && !self.smart
            && (self.remote().is_some() || !self.local_device.is_empty())
    }

    /// The Connect command that plays `row`: in the list it was picked from when that plays as
    /// Spotify's list, in trill's sort, with the shuffle and repeat shown.
    fn play_cmd(&self, row: &api::Row) -> serde_json::Value {
        let list = self.ctx_src.0.as_str();
        let in_list = self.spotify_list && self.ctx.iter().any(|r| r.uri == row.uri);
        let sort = if sortable(list) { spotify_sort(self.sort_for(list)) } else { None };
        // here, trill's own setting: Spotify's may be left over from the list played before
        let (shuffle, _, repeat) = if self.remote().is_none() { (self.shuffle, false, self.repeat) } else { self.shown_modes() };
        let o = devices::PlayOpts { sort, shuffle, repeat_context: repeat == Repeat::All, repeat_track: repeat == Repeat::One };
        devices::play(in_list.then_some(list), &row.uri, o)
    }

    /// Play `row` through Spotify Connect when that's where it plays: on the other device, or
    /// here as Spotify's list. Songs queued here with `a` move to Spotify's queue after it.
    /// Returns false when the engine should load it instead.
    pub(super) fn connect_play(&mut self, row: &api::Row) -> bool {
        let Some(to) = self.connect_target() else { return false };
        let mut cmds = vec![self.play_cmd(row)];
        if self.spotify_list {
            cmds.extend(self.queue.drain(..).map(|q| queue_cmd(&q.uri)));
        }
        devices::send(&self.session, &to, cmds);
        true
    }

    /// Send a player command to the Connect target. Returns whether there was one.
    fn send_connect(&mut self, endpoint: &str, fields: serde_json::Value) -> bool {
        let Some(to) = self.connect_target() else { return false };
        devices::send(&self.session, &to, vec![devices::command(endpoint, fields)]);
        true
    }

    /// Space on another device (here the engine pauses, whatever plays).
    pub(super) fn remote_toggle(&mut self) -> bool {
        if self.remote().is_none() {
            return false;
        }
        self.send_connect(if self.playing { "pause" } else { "resume" }, json!({}));
        // at once, not when Spotify's echo comes back
        (self.pos_ms, self.pos_at) = (self.position_ms(), Instant::now());
        self.playing = !self.playing;
        true
    }

    pub(super) fn remote_skip(&mut self, forward: bool) -> bool {
        self.send_connect(if forward { "skip_next" } else { "skip_prev" }, json!({}))
    }

    pub(super) fn remote_seek(&mut self, ms: u32) -> bool {
        if self.remote().is_none() {
            return false;
        }
        self.send_connect("seek_to", json!({ "value": ms, "position": ms }));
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

    /// Spotify's shuffle on or off where it plays; here it's also the saved setting.
    pub(super) fn spotify_shuffle(&mut self, on: bool) -> bool {
        if !self.send_connect("set_shuffling_context", json!({ "value": on })) {
            return false;
        }
        self.connect.shuffle = on;
        if self.remote().is_none() {
            (self.shuffle, self.smart) = (on, false);
            self.save_prefs();
        }
        self.status = format!("Shuffle {}", if on { "on" } else { "off" });
        true
    }

    /// `s` while Spotify picks what's next: off → on → (here) smart, which starts with the next
    /// song picked, since Spotify can't mix recommendations into its list → off.
    pub(super) fn spotify_cycle_shuffle(&mut self) -> bool {
        if self.connect_target().is_none() {
            return false;
        }
        match (self.connect.shuffle, self.smart) {
            (false, _) => self.spotify_shuffle(true),
            (true, false) if self.remote().is_none() => {
                (self.shuffle, self.smart) = (true, true);
                self.save_prefs();
                self.status = "Smart shuffle: starts with the next song you pick (Spotify is playing this list)".into();
                true
            }
            _ => self.spotify_shuffle(false),
        }
    }

    /// Spotify's repeat where it plays; here it's also the saved setting.
    pub(super) fn spotify_repeat(&mut self, r: Repeat) -> bool {
        let (ctx, track) = (r == Repeat::All, r == Repeat::One);
        if !self.send_connect("set_options", json!({ "repeating_context": ctx, "repeating_track": track })) {
            return false;
        }
        (self.connect.repeat_context, self.connect.repeat_track) = (ctx, track);
        if self.remote().is_none() {
            self.repeat = r;
            self.save_prefs();
        }
        true
    }

    pub(super) fn spotify_enqueue(&mut self, row: &api::Row) -> bool {
        let Some(to) = self.connect_target() else { return false };
        devices::send(&self.session, &to, vec![queue_cmd(&row.uri)]);
        // ≡ at once; Spotify's own list replaces this with its next update
        self.connect.enqueue(&row.uri);
        self.status = format!("Queued: {}", row.title);
        true
    }

    /// The Queue view while Spotify picks what's next: its queue, then the rest of its list.
    pub(super) fn show_spotify_queue(&mut self) {
        let mut rows = Vec::new();
        self.queue_src.clear();
        if let Some(now) = &self.now {
            rows.push(now.clone());
            self.queue_src.push(QSrc::Now);
        }
        for (i, u) in self.connect.next.iter().enumerate() {
            let known = self.ctx.iter().find(|r| r.uri == u.uri).or_else(|| self.view.all.iter().find(|r| r.uri == u.uri));
            rows.push(known.cloned().unwrap_or_else(|| placeholder(&u.uri, &u.title, 0)));
            self.queue_src.push(QSrc::Spotify(i));
        }
        let queued = self.queued_count();
        let title = format!("Queue — {queued} queued, {} up next on Spotify", rows.len().saturating_sub(queued + self.now.is_some() as usize));
        self.show("trill:queue".into(), title, Arc::new(rows));
    }

    /// `D D` on the `i`th song Spotify plays next.
    pub(super) fn spotify_remove(&mut self, i: usize, title: &str) {
        if self.connect.remove_next(i) && self.send_queue() {
            self.status = format!("Removed “{title}” from the queue");
        }
    }

    /// `J` / `K` on the `i`th song Spotify plays next: where it went, if it could move.
    pub(super) fn spotify_move(&mut self, i: usize, up: bool) -> Option<usize> {
        let j = self.connect.move_next(i, up)?;
        self.send_queue();
        Some(j)
    }

    fn send_queue(&mut self) -> bool {
        let Some(to) = self.connect_target() else { return false };
        devices::send(&self.session, &to, vec![devices::set_queue(&self.connect.queue)]);
        true
    }

    /// The device volume when it's another one.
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

fn queue_cmd(uri: &str) -> serde_json::Value {
    devices::command("add_to_queue", json!({ "track": { "uri": uri, "metadata": { "is_queued": "true" }, "provider": "queue" } }))
}

/// A song known only by its uri (and maybe its title) until its details load.
fn placeholder(uri: &str, title: &str, duration_ms: u32) -> api::Row {
    api::Row {
        uri: uri.into(),
        title: if title.is_empty() { "…".into() } else { title.into() },
        artist: String::new(),
        album: String::new(),
        duration_ms,
        kind: api::Kind::Track,
        art: None,
        added_at: 0,
        members: String::new(),
        plays: 0,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn knows_the_lists_spotify_plays() {
        for u in ["spotify:playlist:p", "spotify:album:a", "spotify:artist:r", "spotify:user:me:collection"] {
            assert!(spotify_list_uri(u), "{u}");
        }
        for u in ["trill:for-you", "trill:search", "trill:queue", "trill:collection:albums", "spotify:track:t"] {
            assert!(!spotify_list_uri(u), "{u}");
        }
        assert_eq!(spotify_sort(Sort::Original), None);
        assert_eq!(spotify_sort(Sort::Added), Some("added_at DESC"));
    }
}
