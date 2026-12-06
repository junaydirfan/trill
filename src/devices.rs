//! Spotify Connect, as a controller: the account's devices, what plays on them, and commands
//! to them. trill joins Spotify's device cluster through librespot's dealer as a *hidden*
//! device (like the web player when it isn't playing), so it sees every update the phone
//! does without showing up twice in device lists. Playing here stays Soloist's job.

use std::time::{Duration, Instant, SystemTime};

use futures_util::StreamExt;
use http::Method;
use librespot_core::{
    Session,
    dealer::protocol::{Message, TransferOptions},
    spclient::TransferRequest,
};
use librespot_protocol::connect::{Capabilities, Cluster, ClusterUpdate, Device as PDevice, DeviceInfo, MemberType, PutStateReason, PutStateRequest};
use protobuf::{EnumOrUnknown, Message as _, MessageField};
use serde_json::{Value, json};
use tokio::sync::mpsc::UnboundedSender;

use crate::app::Msg;

#[derive(Clone, Debug, PartialEq)]
pub struct Device {
    pub id: String,
    pub name: String,
    /// "Smartphone", "TV", "Computer"…
    pub kind: String,
    pub volume: u32,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Upcoming {
    pub uri: String,
    pub title: String,
    /// Added to the queue (rather than next in the list).
    pub queued: bool,
}

/// What Spotify last said about the account's playback.
#[derive(Clone, Debug, Default)]
pub struct State {
    pub devices: Vec<Device>,
    /// The device playing (empty: none is).
    pub active: String,
    pub track: String,
    /// The list it plays from ("spotify:playlist:…"; a song's own uri when it plays alone).
    pub context: String,
    /// What Spotify plays next: queued songs first, then the rest of the list.
    pub next: Vec<Upcoming>,
    pub paused: bool,
    /// Position when this state arrived (`at`).
    pub pos_ms: u32,
    pub at: Option<Instant>,
    pub duration_ms: u32,
    pub shuffle: bool,
    pub repeat_context: bool,
    pub repeat_track: bool,
}

fn now_ms() -> i64 {
    SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).map_or(0, |d| d.as_millis() as i64)
}

impl State {
    fn from_cluster(c: &Cluster) -> Self {
        let p = &c.player_state;
        let paused = p.is_paused || !p.is_playing;
        // the position Spotify gives is as of `timestamp` (server ms); carry it forward to now
        let ran = if paused { 0 } else { (now_ms() - p.timestamp).max(0) };
        let mut devices: Vec<Device> = c
            .device
            .iter()
            .filter(|(_, d)| !d.capabilities.hidden && d.can_play)
            .map(|(id, d)| Device {
                id: id.clone(),
                name: d.name.clone(),
                kind: format!("{:?}", d.device_type.enum_value_or_default()).to_lowercase(),
                volume: (d.volume as u64 * 100).div_ceil(u16::MAX as u64).min(100) as u32,
            })
            .collect();
        devices.sort_by_key(|d| d.name.to_lowercase());
        State {
            devices,
            active: c.active_device_id.clone(),
            track: p.track.uri.clone(),
            context: p.context_uri.clone(),
            next: p
                .next_tracks
                .iter()
                .filter(|t| t.uri.starts_with("spotify:track:"))
                .take(100)
                .map(|t| Upcoming { uri: t.uri.clone(), title: t.metadata.get("title").cloned().unwrap_or_default(), queued: t.provider == "queue" })
                .collect(),
            paused,
            pos_ms: (p.position_as_of_timestamp + ran).clamp(0, u32::MAX as i64) as u32,
            at: Some(Instant::now()),
            duration_ms: p.duration.clamp(0, u32::MAX as i64) as u32,
            shuffle: p.options.shuffling_context,
            repeat_context: p.options.repeating_context,
            repeat_track: p.options.repeating_track,
        }
    }

    pub fn device(&self, id: &str) -> Option<&Device> {
        self.devices.iter().find(|d| d.id == id)
    }
}

/// Join the cluster and send `Msg::Devices` for its state now and on every change. Runs until
/// the dealer stops (abort it when the session is replaced).
pub fn start(session: Session, tx: UnboundedSender<Msg>) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        if let Err(e) = run(&session, &tx).await {
            log::warn!("Spotify Connect: {e}");
        }
    })
}

async fn run(session: &Session, tx: &UnboundedSender<Msg>) -> Result<(), String> {
    let dealer = session.dealer();
    let mut conn = dealer
        .listen_for("hm://pusher/v1/connections/", |m: Message| Ok(m.headers.get("Spotify-Connection-Id").cloned().unwrap_or_default()))
        .map_err(|e| e.to_string())?;
    let mut cluster = dealer.listen_for("hm://connect-state/v1/cluster", Message::from_raw::<ClusterUpdate>).map_err(|e| e.to_string())?;
    dealer.start().await.map_err(|e| e.to_string())?;
    loop {
        tokio::select! {
            // the dealer reconnects by itself and then sends a new connection id: join again
            id = conn.next() => {
                let Some(Ok(id)) = id else { return Ok(()) };
                session.set_connection_id(&id);
                let bytes = session.spclient().put_connect_state_request(&hello(session)).await.map_err(|e| e.to_string())?;
                let c = Cluster::parse_from_bytes(&bytes).map_err(|e| e.to_string())?;
                let _ = tx.send(Msg::Devices(State::from_cluster(&c)));
            }
            u = cluster.next() => match u {
                Some(Ok(u)) => { let _ = tx.send(Msg::Devices(State::from_cluster(&u.cluster))); }
                Some(Err(e)) => log::debug!("cluster update: {e}"),
                None => return Ok(()),
            },
        }
    }
}

/// The hidden controller device trill joins as.
fn hello(session: &Session) -> PutStateRequest {
    PutStateRequest {
        member_type: EnumOrUnknown::new(MemberType::CONNECT_STATE),
        put_state_reason: EnumOrUnknown::new(PutStateReason::NEW_DEVICE),
        device: MessageField::some(PDevice {
            device_info: MessageField::some(DeviceInfo {
                name: "trill".into(),
                device_id: session.device_id().into(),
                client_id: session.client_id(),
                capabilities: MessageField::some(Capabilities {
                    hidden: true,
                    is_observable: true,
                    gaia_eq_connect_id: true,
                    supports_gzip_pushes: true,
                    ..Default::default()
                }),
                ..Default::default()
            }),
            ..Default::default()
        }),
        ..Default::default()
    }
}

/// A Connect player command, as the official apps send them.
pub fn command(endpoint: &str, mut fields: Value) -> Value {
    fields["endpoint"] = endpoint.into();
    fields["logging_params"] = json!({ "command_id": format!("{:x}", now_ms()) });
    json!({ "command": fields })
}

/// How a list is played: Spotify's name for its sort order, and shuffle and repeat.
#[derive(Clone, Copy, Debug, Default)]
pub struct PlayOpts {
    pub sort: Option<&'static str>,
    pub shuffle: bool,
    pub repeat_context: bool,
    pub repeat_track: bool,
}

/// Play `track` on a device: inside `context` (a playlist, album, artist or Liked Songs) when
/// given, so the device carries on with the rest of it, else on its own. Shuffle and repeat
/// are always sent: Spotify otherwise brings back what that list had last time.
pub fn play(context: Option<&str>, track: &str, o: PlayOpts) -> Value {
    let ctx = context.unwrap_or(track);
    let metadata = match o.sort {
        Some(s) if context.is_some() => json!({ "sorting.criteria": s }),
        _ => json!({}),
    };
    command(
        "play",
        json!({
            "context": { "uri": ctx, "url": format!("context://{ctx}"), "metadata": metadata },
            "play_origin": { "feature_identifier": "trill" },
            "options": {
                "skip_to": { "track_uri": track },
                "license": "on-demand",
                "player_options_override": { "shuffling_context": o.shuffle, "repeating_context": o.repeat_context, "repeating_track": o.repeat_track },
            },
        }),
    )
}

/// Whether Spotify plays `context` as a list (not one song on its own, nor nothing).
pub fn is_list(context: &str) -> bool {
    !context.is_empty() && !context.starts_with("spotify:track:")
}

/// Send `cmds` (from `command`) to device `to`, one after the other.
pub fn send(session: &Session, to: &str, cmds: Vec<Value>) {
    let (s, path) = (session.clone(), format!("/connect-state/v1/player/command/from/{}/to/{to}", session.device_id()));
    tokio::spawn(async move {
        for cmd in cmds {
            // a device that just started (Soloist after a restart) answers 502 for a moment
            for wait in [1, 2, 0] {
                match s.spclient().request_as_json(&Method::POST, &path, None, Some(&cmd.to_string())).await {
                    Ok(_) => break,
                    Err(e) if wait > 0 => {
                        log::debug!("Connect command failed ({e}), trying again");
                        tokio::time::sleep(Duration::from_secs(wait)).await;
                    }
                    Err(e) => log::warn!("Connect command {cmd}: {e}"),
                }
            }
        }
    });
}

pub fn set_volume(session: &Session, to: &str, pct: u32) {
    let (s, path) = (session.clone(), format!("/connect-state/v1/connect/volume/from/{}/to/{to}", session.device_id()));
    let body = json!({ "volume": pct.min(100) * u16::MAX as u32 / 100 }).to_string();
    tokio::spawn(async move {
        if let Err(e) = s.spclient().request_as_json(&Method::PUT, &path, None, Some(&body)).await {
            log::warn!("Connect volume: {e}");
        }
    });
}

/// Move playback to device `to`, keeping its paused or playing state.
pub fn transfer(session: &Session, to: &str, tx: UnboundedSender<Msg>) {
    let (s, to) = (session.clone(), to.to_string());
    tokio::spawn(async move {
        let req = TransferRequest { transfer_options: TransferOptions { restore_paused: Some("restore".into()), ..Default::default() } };
        let res = tokio::time::timeout(Duration::from_secs(10), s.spclient().transfer(s.device_id(), &to, Some(&req))).await;
        if let Err(e) = res.map_err(|e| e.to_string()).and_then(|r| r.map(|_| ()).map_err(|e| e.to_string())) {
            let _ = tx.send(Msg::Transfer(Err(e)));
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_a_cluster() {
        let mut c = Cluster::new();
        c.active_device_id = "tv".into();
        for (id, name, hidden) in [("tv", "Den TV", false), ("me", "trill", true), ("ph", "phone", false)] {
            let mut d = DeviceInfo::new();
            d.name = name.into();
            d.can_play = true;
            d.volume = u16::MAX as u32 / 2;
            d.capabilities = MessageField::some(Capabilities { hidden, ..Default::default() });
            c.device.insert(id.into(), d);
        }
        let p = c.player_state.mut_or_insert_default();
        p.track.mut_or_insert_default().uri = "spotify:track:x".into();
        for (uri, provider) in [("spotify:track:q", "queue"), ("spotify:delimiter", "context"), ("spotify:track:n", "context")] {
            let mut t = librespot_protocol::player::ProvidedTrack::new();
            (t.uri, t.provider) = (uri.into(), provider.into());
            p.next_tracks.push(t);
        }
        (p.is_playing, p.is_paused, p.position_as_of_timestamp, p.timestamp, p.duration) = (true, true, 42_000, 1, 200_000);
        let s = State::from_cluster(&c);
        assert_eq!(s.devices.iter().map(|d| d.name.as_str()).collect::<Vec<_>>(), ["Den TV", "phone"], "hidden ones left out, sorted");
        assert_eq!((s.active.as_str(), s.track.as_str(), s.paused, s.pos_ms, s.duration_ms), ("tv", "spotify:track:x", true, 42_000, 200_000));
        assert_eq!(s.devices[0].volume, 50);
        assert_eq!(s.next.iter().map(|u| (u.uri.as_str(), u.queued)).collect::<Vec<_>>(), [("spotify:track:q", true), ("spotify:track:n", false)]);
    }

    #[test]
    fn play_command_carries_context_and_track() {
        let o = PlayOpts { sort: Some("title"), shuffle: true, ..Default::default() };
        let v = play(Some("spotify:album:a"), "spotify:track:t", o);
        assert_eq!(v["command"]["endpoint"], "play");
        assert_eq!(v["command"]["context"]["url"], "context://spotify:album:a");
        assert_eq!(v["command"]["context"]["metadata"]["sorting.criteria"], "title");
        assert_eq!(v["command"]["options"]["skip_to"]["track_uri"], "spotify:track:t");
        assert_eq!(v["command"]["options"]["player_options_override"]["shuffling_context"], true);
        let alone = play(None, "spotify:track:t", o);
        assert_eq!(alone["command"]["context"]["uri"], "spotify:track:t");
        assert_eq!(alone["command"]["context"]["metadata"], json!({}), "a song alone isn't sorted");
        assert!(is_list("spotify:playlist:p") && !is_list("spotify:track:t") && !is_list(""));
    }
}
