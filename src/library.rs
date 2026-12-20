//! Changes to the user's library (liking songs, adding to / removing from playlists) and
//! lyrics. Like the rest of trill this goes through librespot's spclient session, the
//! same private API the official apps use, so no Web API quota or rate limit applies.

use std::time::{SystemTime, UNIX_EPOCH};

use http::{HeaderMap, HeaderValue, Method, header::CONTENT_TYPE};
use librespot_core::{Error, Session, SpotifyId, error::ErrorKind};
use librespot_protocol::playlist4_external::{
    Add, ChangeInfo, CreateListReply, Delta, Item, ItemAttributes, ListAttributes, ListAttributesPartialState, ListChanges,
    ListUpdateRequest, Mov, Op, Rem, SelectedListContent, UpdateListAttributes, op::Kind,
};
use protobuf::{CodedInputStream, CodedOutputStream, EnumOrUnknown, Message, MessageField};
use serde_json::Value;

type Res<T> = Result<T, String>;

fn e<E: std::fmt::Display>(err: E) -> String {
    err.to_string()
}

fn now_ms() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis() as i64).unwrap_or(0)
}

fn proto_headers(content_type: &'static str) -> HeaderMap {
    let mut h = HeaderMap::new();
    h.insert(CONTENT_TYPE, HeaderValue::from_static(content_type));
    h
}

// ---------------------------------------------------------------- liked songs

/// collection2v2 `WriteRequest` (not compiled into librespot-protocol; it's 3 fields):
/// { 1: username, 2: set, 3: repeated CollectionItem { 1: uri, 2: added_at s, 3: is_removed } }
fn collection_write(user: &str, uri: &str, liked: bool) -> Res<Vec<u8>> {
    // Followed artists have their own set; liked songs and saved albums share "collection".
    let set = if uri.starts_with("spotify:artist:") { "artist" } else { "collection" };
    let mut item = Vec::new();
    {
        let mut os = CodedOutputStream::vec(&mut item);
        os.write_string(1, uri).map_err(e)?;
        os.write_int32(2, (now_ms() / 1000) as i32).map_err(e)?;
        if !liked {
            os.write_bool(3, true).map_err(e)?;
        }
        os.flush().map_err(e)?;
    }
    let mut body = Vec::new();
    {
        let mut os = CodedOutputStream::vec(&mut body);
        os.write_string(1, user).map_err(e)?;
        os.write_string(2, set).map_err(e)?;
        os.write_bytes(3, &item).map_err(e)?;
        os.flush().map_err(e)?;
    }
    Ok(body)
}

/// Like (`true`) or unlike a track, save or unsave an album, follow or unfollow an artist.
pub async fn set_liked(session: &Session, uri: &str, liked: bool) -> Res<()> {
    let body = collection_write(&session.username(), uri, liked)?;
    session
        .spclient()
        .request(
            &Method::POST,
            "/collection/v2/write",
            Some(proto_headers("application/vnd.collection-v2.spotify.proto")),
            Some(&body),
        )
        .await
        .map_err(e)?;
    Ok(())
}

/// Items pinned to the top of Your Library (playlists, albums, artists, Liked Songs…), in the
/// order the apps show them: oldest pin first. Set "ylpin" is read-only for us: writes to it
/// are accepted but ignored, so pinning stays in the apps.
pub async fn pins(session: &Session) -> Res<Vec<String>> {
    let mut pins = collection(session, "ylpin").await?;
    pins.reverse();
    Ok(pins)
}

/// Every uri in a collection2v2 set, newest first: "collection" (liked songs and saved
/// albums), "artist" (followed artists), "ylpin" (pins).
/// PageRequest { 1: username, 2: set, 3: page token, 4: limit }
/// -> PageResponse { 1: repeated CollectionItem { 1: uri, 2: added_at s, 3: is_removed }, 2: next page token }
pub async fn collection(session: &Session, set: &str) -> Res<Vec<String>> {
    let mut items: Vec<(i64, String)> = Vec::new();
    let mut token = String::new();
    for _ in 0..100 {
        let mut body = Vec::new();
        {
            let mut os = CodedOutputStream::vec(&mut body);
            os.write_string(1, &session.username()).map_err(e)?;
            os.write_string(2, set).map_err(e)?;
            if !token.is_empty() {
                os.write_string(3, &token).map_err(e)?;
            }
            os.write_int32(4, 5000).map_err(e)?;
            os.flush().map_err(e)?;
        }
        let bytes = session
            .spclient()
            .request(
                &Method::POST,
                "/collection/v2/paging",
                Some(proto_headers("application/vnd.collection-v2.spotify.proto")),
                Some(&body),
            )
            .await
            .map_err(e)?;
        token.clear();
        let mut is = CodedInputStream::from_bytes(&bytes);
        while let Some(tag) = is.read_raw_tag_or_eof().map_err(e)? {
            match tag {
                0x0a => {
                    let raw = is.read_bytes().map_err(e)?;
                    let mut it = CodedInputStream::from_bytes(&raw);
                    let (mut uri, mut at, mut removed) = (String::new(), 0i64, false);
                    while let Some(t) = it.read_raw_tag_or_eof().map_err(e)? {
                        match t {
                            0x0a => uri = it.read_string().map_err(e)?,
                            0x10 => at = it.read_int64().map_err(e)?,
                            0x18 => removed = it.read_bool().map_err(e)?,
                            _ => it.skip_field(protobuf::rt::WireType::new(t & 7).ok_or("bad wire type")?).map_err(e)?,
                        }
                    }
                    if !removed && !uri.is_empty() {
                        items.push((at, uri));
                    }
                }
                0x12 => token = is.read_string().map_err(e)?,
                _ => is.skip_field(protobuf::rt::WireType::new(tag & 7).ok_or("bad wire type")?).map_err(e)?,
            }
        }
        if token.is_empty() {
            break;
        }
    }
    items.sort_by_key(|i| std::cmp::Reverse(i.0)); // stable: same-second items keep server order
    Ok(items.into_iter().map(|(_, u)| u).collect())
}

// ---------------------------------------------------------------- private session

/// How long a private session lasts; Spotify ends it by itself after this.
pub const PRIVATE_SECS: u64 = 6 * 3600;

/// clientsettings PutRequest { 1: key, 2: Value { 4: string } }, byte for byte what the desktop
/// app sends: "private-session-duration" = seconds ("21600" on, "0" off).
fn private_session_body(on: bool) -> Res<Vec<u8>> {
    let mut value = Vec::new();
    {
        let mut os = CodedOutputStream::vec(&mut value);
        os.write_string(4, if on { "21600" } else { "0" }).map_err(e)?;
        os.flush().map_err(e)?;
    }
    let mut body = Vec::new();
    {
        let mut os = CodedOutputStream::vec(&mut body);
        os.write_string(1, "private-session-duration").map_err(e)?;
        os.write_bytes(2, &value).map_err(e)?;
        os.flush().map_err(e)?;
    }
    Ok(body)
}

/// The account's private session, switched the way the official apps do it. It's one
/// account-wide setting, so it also covers what Soloist plays: Friend Activity, the profile,
/// recommendations and Wrapped don't see it. Spotify only returns the setting to its own
/// apps, so trill can set it but not read it back.
pub async fn set_private_session(session: &Session, on: bool) -> Res<()> {
    let body = private_session_body(on)?;
    session
        .spclient()
        .request(&Method::PUT, "/clientsettings/api/v1/", Some(proto_headers("application/x-protobuf")), Some(&body))
        .await
        .map_err(e)?;
    Ok(())
}

// ---------------------------------------------------------------- playlists

fn playlist_id(uri: &str) -> Res<SpotifyId> {
    let id = uri.rsplit(':').next().unwrap_or_default();
    SpotifyId::from_base62(id).map_err(e)
}

async fn fetch_playlist(session: &Session, uri: &str) -> Res<SelectedListContent> {
    let bytes = session.spclient().get_playlist(&playlist_id(uri)?).await.map_err(e)?;
    SelectedListContent::parse_from_bytes(&bytes).map_err(e)
}

/// `list`: "playlist/<id>" for a playlist, "user/<name>/rootlist" for the user's library list.
async fn send_changes(session: &Session, list: &str, base_revision: Vec<u8>, op: Op) -> Res<()> {
    let mut info = ChangeInfo::new();
    info.set_user(session.username());
    info.set_timestamp(now_ms());
    let mut delta = Delta::new();
    delta.ops.push(op);
    delta.info = MessageField::some(info);
    let mut changes = ListChanges::new();
    changes.set_base_revision(base_revision);
    changes.deltas.push(delta);
    let body = changes.write_to_bytes().map_err(e)?;
    session
        .spclient()
        .request(
            &Method::POST,
            &format!("/playlist/v2/{list}/changes"),
            Some(proto_headers("application/x-protobuf")),
            Some(&body),
        )
        .await
        .map_err(e)?;
    Ok(())
}

fn item(uri: &str, with_time: bool) -> Item {
    let mut it = Item::new();
    it.set_uri(uri.to_string());
    if with_time {
        let mut a = ItemAttributes::new();
        a.set_timestamp(now_ms());
        it.attributes = MessageField::some(a);
    }
    it
}

/// Append a track to the end of a playlist.
pub async fn playlist_add(session: &Session, playlist: &str, track: &str) -> Res<()> {
    let list = fetch_playlist(session, playlist).await?;
    let mut add = Add::new();
    add.items.push(item(track, true));
    add.set_add_last(true);
    let mut op = Op::new();
    op.kind = Some(EnumOrUnknown::new(Kind::ADD));
    op.add = MessageField::some(add);
    send_changes(session, &list_path(playlist), list.revision().to_vec(), op).await
}

fn list_path(uri: &str) -> String {
    format!("playlist/{}", uri.rsplit(':').next().unwrap_or_default())
}

fn rem_op(index: usize, uri: &str) -> Op {
    let mut rem = Rem::new();
    rem.set_from_index(index as i32);
    rem.set_length(1);
    rem.items.push(item(uri, false));
    let mut op = Op::new();
    op.kind = Some(EnumOrUnknown::new(Kind::REM));
    op.rem = MessageField::some(rem);
    op
}

/// Give a playlist a new name.
pub async fn playlist_rename(session: &Session, playlist: &str, name: &str) -> Res<()> {
    let list = fetch_playlist(session, playlist).await?;
    let mut attrs = ListAttributes::new();
    attrs.set_name(name.to_string());
    let mut state = ListAttributesPartialState::new();
    state.values = MessageField::some(attrs);
    let mut update = UpdateListAttributes::new();
    update.new_attributes = MessageField::some(state);
    let mut op = Op::new();
    op.kind = Some(EnumOrUnknown::new(Kind::UPDATE_LIST_ATTRIBUTES));
    op.update_list_attributes = MessageField::some(update);
    send_changes(session, &list_path(playlist), list.revision().to_vec(), op).await
}

/// Delete a playlist the way the apps do: take it out of the user's library list (for someone
/// else's playlist that's unfollowing it). The rootlist is re-read so the index is current.
pub async fn playlist_delete(session: &Session, playlist: &str) -> Res<()> {
    let list = fetch_rootlist(session).await?;
    let items = list.contents.as_ref().map(|c| &c.items[..]).unwrap_or_default();
    let index = items.iter().position(|it| it.uri() == playlist).ok_or("it isn't in your library any more")?;
    send_changes(session, &rootlist_path(session), list.revision().to_vec(), rem_op(index, playlist)).await
}

/// Make an empty playlist and put it at the top of the user's library list; returns its uri.
pub async fn playlist_create(session: &Session, name: &str) -> Res<String> {
    let mut attrs = ListAttributes::new();
    attrs.set_name(name.to_string());
    let mut info = ChangeInfo::new();
    info.set_user(session.username());
    info.set_timestamp(now_ms());
    let mut req = ListUpdateRequest::new();
    req.attributes = MessageField::some(attrs);
    req.info = MessageField::some(info);
    let body = req.write_to_bytes().map_err(e)?;
    let reply = session
        .spclient()
        .request(&Method::POST, "/playlist/v2/playlist", Some(proto_headers("application/x-protobuf")), Some(&body))
        .await
        .map_err(e)?;
    let uri = CreateListReply::parse_from_bytes(&reply).map_err(e)?.uri().to_string();
    let root = fetch_rootlist(session).await?;
    let mut add = Add::new();
    add.items.push(item(&uri, true));
    add.set_add_first(true);
    let mut op = Op::new();
    op.kind = Some(EnumOrUnknown::new(Kind::ADD));
    op.add = MessageField::some(add);
    send_changes(session, &rootlist_path(session), root.revision().to_vec(), op).await?;
    // The create call ignores the name it's sent; set it the way `N` renames. Last, so a
    // failure leaves an untitled playlist in the library rather than one nobody can see.
    playlist_rename(session, &uri, name).await?;
    Ok(uri)
}

/// A song in a playlist as trill shows it: its uri and which copy of it (a playlist can hold
/// one song twice).
pub type SongAt = (String, usize);

/// Where moving `song` next to `by` (the song above it in trill when `up`, else below) goes in
/// the playlist's own `items`, as Spotify's `Mov` counts: `to` is a place before the move.
/// trill hides some songs (unplayable ones), so the playlist's indexes can differ from trill's.
fn mov_indexes(items: &[&str], song: &SongAt, by: &SongAt, up: bool) -> Option<(usize, usize)> {
    let at = |(uri, nth): &SongAt| items.iter().enumerate().filter(|(_, u)| *u == uri).nth(*nth).map(|(i, _)| i);
    let (from, next_to) = (at(song)?, at(by)?);
    Some((from, if up { next_to } else { next_to + 1 }))
}

/// Move `song` to just above (`up`) or below `by`, the song next to it in trill. The playlist
/// is fetched first so the indexes are current (it may have changed on the phone), and moves
/// go one at a time, so quick `K K K` presses each see the one before.
pub async fn playlist_move(session: &Session, playlist: &str, song: &SongAt, by: &SongAt, up: bool) -> Res<()> {
    static ONE_AT_A_TIME: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
    let _turn = ONE_AT_A_TIME.lock().await;
    let list = fetch_playlist(session, playlist).await?;
    let items: Vec<&str> = list.contents.as_ref().map(|c| c.items.iter().map(|it| it.uri()).collect()).unwrap_or_default();
    let (from, to) = mov_indexes(&items, song, by, up).ok_or("the playlist changed; reload it with R")?;
    let mut mov = Mov::new();
    mov.set_from_index(from as i32);
    mov.set_length(1);
    mov.set_to_index(to as i32);
    let mut op = Op::new();
    op.kind = Some(EnumOrUnknown::new(Kind::MOV));
    op.mov = MessageField::some(mov);
    send_changes(session, &list_path(playlist), list.revision().to_vec(), op).await
}

async fn fetch_rootlist(session: &Session) -> Res<SelectedListContent> {
    let bytes = session.spclient().get_rootlist(0, Some(1000)).await.map_err(e)?;
    SelectedListContent::parse_from_bytes(&bytes).map_err(e)
}

fn rootlist_path(session: &Session) -> String {
    format!("user/{}/rootlist", session.username())
}

/// Which of `playlists` already hold `track` (for the ✓ in "Add to playlist"); 16 fetched
/// at a time. A playlist that fails to load counts as not holding it.
pub async fn playlists_with(session: Session, playlists: Vec<String>, track: String) -> Vec<String> {
    use futures_util::{StreamExt, stream};
    stream::iter(playlists)
        .map(|p| {
            let (s, t) = (session.clone(), track.clone());
            async move {
                let list = fetch_playlist(&s, &p).await.ok()?;
                list.contents.as_ref()?.items.iter().any(|it| it.uri() == t).then_some(p)
            }
        })
        .buffer_unordered(16)
        .filter_map(|p| async { p })
        .collect()
        .await
}

/// Remove the first occurrence of a track. The current playlist is fetched first so the
/// index is never stale (e.g. edited from the phone meanwhile).
pub async fn playlist_remove(session: &Session, playlist: &str, track: &str) -> Res<()> {
    let list = fetch_playlist(session, playlist).await?;
    let items = list.contents.as_ref().map(|c| &c.items[..]).unwrap_or_default();
    let index = items.iter().position(|it| it.uri() == track).ok_or("song isn't in that playlist any more")?;
    send_changes(session, &list_path(playlist), list.revision().to_vec(), rem_op(index, track)).await
}

// ---------------------------------------------------------------- lyrics

pub struct Lyrics {
    /// Lines have real start times (karaoke-style highlighting is possible).
    pub synced: bool,
    pub lines: Vec<(u32, String)>,
    pub provider: String,
}

impl Lyrics {
    /// Index of the line being sung at `pos_ms` (synced lyrics only).
    pub fn current(&self, pos_ms: u32) -> Option<usize> {
        if !self.synced {
            return None;
        }
        let i = self.lines.partition_point(|(t, _)| *t <= pos_ms);
        i.checked_sub(1)
    }

    /// When the next line starts, so the UI can redraw exactly then instead of polling.
    pub fn next_change(&self, pos_ms: u32) -> Option<u32> {
        if !self.synced {
            return None;
        }
        self.lines.iter().map(|(t, _)| *t).find(|t| *t > pos_ms)
    }
}

pub fn parse_lyrics(v: &Value) -> Option<Lyrics> {
    let l = &v["lyrics"];
    let synced = l["syncType"].as_str() == Some("LINE_SYNCED");
    let lines: Vec<(u32, String)> = l["lines"]
        .as_array()?
        .iter()
        .map(|line| {
            let t = line["startTimeMs"].as_str().and_then(|s| s.parse().ok()).unwrap_or(0);
            let words = line["words"].as_str().unwrap_or_default();
            // Spotify uses "♪" for instrumental breaks
            (t, if words.is_empty() { "♪".to_string() } else { words.to_string() })
        })
        .collect();
    (!lines.is_empty()).then(|| Lyrics {
        synced,
        lines,
        provider: l["providerDisplayName"].as_str().unwrap_or_default().to_string(),
    })
}

/// `Ok(None)` when Spotify has no lyrics for the track.
pub async fn lyrics(session: &Session, track_uri: &str) -> Res<Option<Lyrics>> {
    let id = track_uri.rsplit(':').next().unwrap_or_default();
    let endpoint = format!("/color-lyrics/v2/track/{id}?format=json&market=from_token");
    match session.spclient().request_as_json(&Method::GET, &endpoint, None, None).await {
        Ok(body) => {
            let v: Value = serde_json::from_slice(&body).map_err(e)?;
            Ok(parse_lyrics(&v))
        }
        Err(Error { kind: ErrorKind::NotFound, .. }) => Ok(None),
        Err(err) => Err(e(err)),
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn moves_by_the_playlists_own_indexes() {
        let at = |u: &str, n: usize| (u.to_string(), n);
        // "x" is hidden in trill (unplayable); "a" is in the playlist twice
        let items = ["a", "x", "b", "c", "a"];
        // trill shows a b c a: moving b up goes above the first a, past the hidden x
        assert_eq!(super::mov_indexes(&items, &at("b", 0), &at("a", 0), true), Some((2, 0)));
        // moving b down goes below c (Mov's `to` counts places before the move)
        assert_eq!(super::mov_indexes(&items, &at("b", 0), &at("c", 0), false), Some((2, 4)));
        // the second copy of a, up above c
        assert_eq!(super::mov_indexes(&items, &at("a", 1), &at("c", 0), true), Some((4, 3)));
        // gone from the playlist meanwhile
        assert_eq!(super::mov_indexes(&items, &at("d", 0), &at("a", 0), true), None);
    }

    #[test]
    fn private_session_body_matches_the_desktop_app() {
        let hex = |b: Vec<u8>| b.iter().map(|x| format!("{x:02x}")).collect::<String>();
        // captured from Spotify desktop 1.3.8 turning private session on and off
        assert_eq!(hex(private_session_body(true).unwrap()), "0a18707269766174652d73657373696f6e2d6475726174696f6e120722053231363030");
        assert_eq!(hex(private_session_body(false).unwrap()), "0a18707269766174652d73657373696f6e2d6475726174696f6e1203220130");
    }

    use super::*;

    #[test]
    fn encodes_collection_write() {
        let b = collection_write("u", "spotify:track:x", false).unwrap();
        // field 1 "u", field 2 "collection", field 3 = item{1: uri, 2: ts, 3: true}
        assert_eq!(&b[..3], &[0x0a, 1, b'u']);
        assert_eq!(&b[3..5], &[0x12, 10]);
        assert!(b.ends_with(&[0x18, 1]));
    }

    #[test]
    fn finds_current_line() {
        let v: Value = serde_json::from_str(
            r#"{"lyrics":{"syncType":"LINE_SYNCED","lines":[
                {"startTimeMs":"1000","words":"a"},{"startTimeMs":"5000","words":""},
                {"startTimeMs":"9000","words":"c"}],"providerDisplayName":"P"}}"#,
        )
        .unwrap();
        let l = parse_lyrics(&v).unwrap();
        assert_eq!(l.current(500), None);
        assert_eq!(l.current(1000), Some(0));
        assert_eq!(l.current(6000), Some(1));
        assert_eq!(l.lines[1].1, "♪");
        assert_eq!(l.next_change(6000), Some(9000));
        assert_eq!(l.next_change(9500), None);
    }
}
