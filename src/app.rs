//! Application state, key handling and playback queue logic.

mod extras;
mod remote;

pub use extras::{Art, Chooser, LyricsSlot, LyricsState};

use std::{
    collections::{HashMap, HashSet, VecDeque},
    sync::Arc,
    time::{Duration, Instant, SystemTime},
};

use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
use librespot_core::Session;
use ratatui::{
    layout::{Position, Rect},
    widgets::{ListState, TableState},
};
use tokio::sync::{Mutex, mpsc::UnboundedSender};

use crate::{
    api::{self, Kind, Row, Rows},
    audio::{AudioSettings, BANDS, Eq},
    auth::WebToken,
    engine::{Engine, EngineEvent},
    discover::{self, FOR_YOU},
    mpris::Remote,
};

pub enum Msg {
    Playlists(Result<Vec<(String, String, bool, bool)>, String>),
    Rows { uri: String, title: String, rows: Result<Vec<Row>, String> },
    Search { query: String, rows: Result<(Vec<Row>, &'static str), String> },
    /// Every liked track, saved album and followed artist (for the ♥ markers and `f`).
    Liked(Result<HashSet<String>, String>),
    /// `P`: every track in the open list, ready to play.
    PlayAll(Result<Vec<Row>, String>),
    LikeDone { row: Row, liked: bool, res: Result<(), String> },
    Lyrics { uri: String, res: Result<Option<crate::library::Lyrics>, String> },
    /// `header`: the picture over an album or artist (else the now-playing cover).
    Art { url: String, size: (u16, u16), header: bool, res: Result<(ratatui_image::protocol::Protocol, bytes::Bytes), String> },
    /// The header details of an album or artist page.
    Info { uri: String, res: Result<api::Info, String> },
    NextArt { url: String, bytes: bytes::Bytes },
    Private { on: bool, was: u64, res: Result<(), String> },
    /// `u` / `U`: the album or artist to open (uri, title).
    Home(Result<(String, String), String>),
    /// The pause around `I` has had time to reach Discord; `apply`: switch private on now.
    PrivateGo { apply: bool },
    /// Accent colour picked from a cover (`None`: black-and-white cover).
    Tint { url: String, tint: Option<[u8; 3]> },
    /// A newer trill release is out (its tag).
    Update(String),
    PlaylistEdit { playlist: String, name: String, row: Row, add: bool, res: Result<(), String> },
    /// `N` / `D` on a playlist: renamed to `new_name`, or deleted when that's `None`.
    PlaylistMeta { uri: String, name: String, new_name: Option<String>, res: Result<(), String> },
    /// `K` / `J` moved `title` in a playlist.
    PlaylistMoved { title: String, res: Result<(), String> },
    /// `C`: the new playlist's uri.
    PlaylistCreated { name: String, res: Result<String, String> },
    /// Smart-shuffle recommendations for the playing list. `seq` is the `recs_gen` the fetch was started for; older answers are dropped.
    Recs { seq: u64, rows: Vec<Row> },
    /// The playlists (not already loaded) that hold the song "Add to playlist" is open for.
    Holding { track: String, playlists: Vec<String> },
    /// Spotify Connect: the account's devices and what plays on them, on every change.
    Devices(crate::devices::State),
    /// The details of the song another device plays.
    RemoteTrack(Row),
    /// Moving playback to another device failed.
    Transfer(Result<(), String>),
}

/// Put one of `recs` after every 3 entries of `order[from..]` (after the last one when fewer
/// than 3 are left); leftovers stay in `recs` for later.
fn weave(order: &mut Vec<usize>, from: usize, recs: &mut impl Iterator<Item = usize>) {
    let tail = order.split_off(from.min(order.len()));
    let (short, last) = (tail.len() < 3, tail.len().saturating_sub(1));
    for (i, t) in tail.into_iter().enumerate() {
        order.push(t);
        if (i % 3 == 2 || short && i == last)
            && let Some(r) = recs.next()
        {
            order.push(r);
        }
    }
}

/// Sidebar entries above the playlists: Liked Songs, Albums, Artists, For You, Queue, Search.
const FIXED_SIDE: usize = 6;
/// For You is worked out again when it's opened this long after the last time (or on `R`).
const FOR_YOU_FRESH: Duration = Duration::from_secs(12 * 3600);

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Focus {
    Side,
    Main,
    Input,
}

/// What the bottom-line input box is for.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum InputMode {
    /// `/`: search Spotify.
    Search,
    /// `F`: narrow the open list as you type.
    Find,
    /// `N`: a new name for the playlist in `App::renaming`.
    Rename,
    /// `C`: the name of a new playlist.
    Create,
}

/// Sleep timer steps for `z`; after the last comes "end of this song", then off.
const SLEEP_MINUTES: [u64; 5] = [15, 30, 45, 60, 90];
/// How long the volume takes to fade out before the sleep timer pauses.
const SLEEP_FADE: Duration = Duration::from_secs(8);

/// `z`: pause after a while, fading out first.
pub struct SleepTimer {
    /// Index into [`SLEEP_MINUTES`], or its length for "end of this song".
    step: usize,
    /// When to pause; None: at the end of the song playing.
    pub until: Option<Instant>,
}

/// Something on the bottom two lines a click presses; each does what its key does.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Button {
    Prev,
    Toggle,
    Next,
    /// ♥ / ♡ beside the playing song: like or unlike it (not the highlighted row, as `f` does)
    Like,
    /// the playing song's title: show it in its list (`w`)
    Song,
    /// its artist: open the artist page (`U`, for the playing song)
    Artist,
    Search,
    Queue,
    Lyrics,
    Eq,
    Keys,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Repeat {
    Off,
    All,
    One,
}

/// How playlists / liked songs are ordered on screen (and therefore played).
/// Same order as [`crate::audio::SORTS`], which names them in the settings file.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Sort {
    /// Most recently added first (default).
    Added,
    /// The playlist's own order.
    Original,
    Title,
    Artist,
    Album,
    Duration,
}

impl Sort {
    const ALL: [Sort; 6] = [Sort::Added, Sort::Original, Sort::Title, Sort::Artist, Sort::Album, Sort::Duration];

    fn label(self) -> &'static str {
        match self {
            Sort::Added => "newest first",
            Sort::Original => "playlist order",
            Sort::Title => "by title",
            Sort::Artist => "by artist",
            Sort::Album => "by album",
            Sort::Duration => "by length",
        }
    }
}

/// Apply the sort mode to playlists and liked songs (albums/artists keep their order).
/// Sorts are stable, so ties keep the playlist's order.
/// "10 tracks · 7 albums" for the status line.
pub fn unix_now() -> u64 {
    SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

/// Same songs in the same order, added at the same times.
fn same_rows(a: &[Row], b: &[Row]) -> bool {
    a.len() == b.len() && a.iter().zip(b).all(|(x, y)| x.uri == y.uri && x.added_at == y.added_at)
}

fn count(rows: &[Row]) -> String {
    let parts: Vec<String> = [(Kind::Track, "track"), (Kind::Album, "album"), (Kind::Playlist, "playlist"), (Kind::Artist, "artist")]
        .into_iter()
        .filter_map(|(k, name)| {
            let n = rows.iter().filter(|r| r.kind == k).count();
            (n > 0).then(|| format!("{n} {name}{}", if n == 1 { "" } else { "s" }))
        })
        .collect();
    if parts.is_empty() { "empty".into() } else { parts.join(" · ") }
}

/// Playlists and the library sets can be re-sorted; albums, artist pages and search keep their order.
fn sortable(uri: &str) -> bool {
    uri.starts_with("spotify:playlist:") || uri.contains(":collection")
}

/// Each row's title, artist and album, lowercased once per list so `F` doesn't per key.
fn haystack(all: &[Row]) -> Vec<String> {
    all.iter().map(|r| format!("{}\u{1}{}\u{1}{}", r.title, r.artist, r.album).to_lowercase()).collect()
}

/// The rows of `all` that match `find` (case-insensitive, in title, artist or album); `hay`
/// is `haystack(all)`.
fn found(all: &Rows, hay: &[String], find: &str) -> Rows {
    if find.is_empty() {
        return all.clone();
    }
    let q = find.to_lowercase();
    Arc::new(all.iter().zip(hay).filter(|(_, h)| h.contains(&q)).map(|(r, _)| r.clone()).collect())
}

/// How Spotify compares names when it sorts a list, so a sorted list plays in the order shown:
/// case, spaces and punctuation don't count, nor a leading "The".
/// shortcut: accents still count (Spotify folds é into e); fold them if lists show it.
fn sort_key(s: &str) -> String {
    let s = s.to_lowercase();
    let s = s.strip_prefix("the ").unwrap_or(&s);
    s.chars().filter(|c| c.is_alphanumeric()).collect()
}

fn sorted(sort: Sort, uri: &str, rows: Rows) -> (Rows, Option<&'static str>) {
    let label = Some(sort.label());
    match sort {
        _ if !sortable(uri) => (rows, None),
        Sort::Original => (rows, None),
        Sort::Added if !rows.iter().any(|r| r.added_at > 0) => (rows, None),
        // already newest-first (liked songs): no copy
        Sort::Added if rows.windows(2).all(|w| w[0].added_at >= w[1].added_at) => (rows, label),
        sort => {
            let mut v = (*rows).clone();
            let low = |s: &str| sort_key(s);
            match sort {
                Sort::Title => v.sort_by_cached_key(|r| low(&r.title)),
                Sort::Artist => v.sort_by_cached_key(|r| (low(&r.artist), low(&r.album))),
                Sort::Album => v.sort_by_cached_key(|r| (low(&r.album), low(&r.artist))),
                Sort::Duration => v.sort_by_key(|r| r.duration_ms),
                _ => v.sort_by_key(|r| std::cmp::Reverse(r.added_at)),
            }
            (Arc::new(v), label)
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum SideKind {
    Liked,
    ForYou,
    Queue,
    Search,
    Playlist,
}

pub struct SideItem {
    pub name: String,
    pub uri: String,
    pub kind: SideKind,
    /// Playlist we can add songs to / remove songs from.
    pub editable: bool,
    /// Pinned to the top of Your Library.
    pub pinned: bool,
}

/// What a row in the Queue view refers to, so Enter can act on it.
#[derive(Clone, Copy)]
enum QSrc {
    Now,
    Manual(usize),
    Upcoming(usize), // position in `order`
    /// Queued or coming up in the list Spotify is playing (its place in `connect.next`).
    Spotify(usize),
}

pub struct View {
    pub uri: String,
    pub title: String,
    /// The rows shown: `all`, narrowed by `find`.
    pub rows: Rows,
    /// Every row of the list, sorted.
    pub all: Rows,
    /// `F`: only rows matching this are shown.
    pub find: String,
    pub state: TableState,
    /// The sort applied to the rows, for the header (None: their own order).
    pub sort: Option<&'static str>,
}

impl View {
    fn empty(uri: String, title: String) -> Self {
        View { uri, title, rows: Arc::default(), all: Arc::default(), find: String::new(), state: TableState::default(), sort: None }
    }
}

impl View {
    /// Select row `sel` again after the rows changed, or the last one if the list got shorter.
    fn reselect(&mut self, sel: Option<usize>) {
        let len = self.rows.len();
        self.state.select(sel.map(|i| i.min(len.saturating_sub(1))).filter(|_| len > 0));
    }
}

pub struct App {
    pub session: Session,
    pub engine: Engine,
    pub web: Option<Arc<Mutex<WebToken>>>,
    tx: UnboundedSender<Msg>,

    pub side: Vec<SideItem>,
    pub side_state: ListState,
    pub view: View,
    back: Vec<View>,
    queue_src: Vec<QSrc>,
    cache: HashMap<String, Rows>,
    pending: Option<String>,
    search_rows: Rows,
    pub search_title: String,

    pub sort: Sort,
    pub audio: AudioSettings,
    pub eq: Option<Eq>,
    /// `eq = off` in config disables the EQ entirely.
    pub eq_allowed: bool,
    /// Where the playlist list is cached so the sidebar fills instantly on start.
    pub cache_dir: Option<std::path::PathBuf>,
    /// Where settings, the play log and "not interested" live.
    pub data_dir: Option<std::path::PathBuf>,
    /// Songs never to suggest again (`X`).
    pub not_interested: HashSet<String>,
    /// The song whose play is already in the log (it's logged once it has played 30 s).
    logged: Option<String>,
    /// Tag of a newer trill release, shown in the title bar.
    pub update: Option<String>,
    /// EQ panel open, with this band selected.
    pub eq_panel: Option<usize>,
    /// `?`: the key help pane is open; any key closes it.
    pub help_open: bool,
    /// Lines scrolled down in help, for terminals too short to show it all.
    pub help_scroll: u16,
    /// `F`'s lowercased rows (see `find_in`).
    find_hay: Option<(std::sync::Weak<Vec<Row>>, Vec<String>)>,
    /// `v` or a click on "vol": the volume slider is open.
    pub vol_open: bool,
    /// `d`: the device picker is open, with this device selected.
    pub devices_open: Option<usize>,
    /// Spotify Connect's view of the account's playback, and the task that keeps it current.
    pub connect: crate::devices::State,
    devices_task: Option<tokio::task::JoinHandle<()>>,
    /// Soloist's Connect device id (empty without Soloist): playing there is playing here.
    pub local_device: String,
    /// What plays is one of Spotify's lists, played by Spotify (see `remote.rs`): it picks
    /// what comes next, not `order`.
    pub spotify_list: bool,
    /// When to restart Soloist to apply a crossfade change (debounced).
    pub restart_at: Option<Instant>,
    /// End of the private session (unix seconds), shared with the relay that hides Soloist.
    pub private_shared: Arc<std::sync::atomic::AtomicU64>,
    /// Soloist runs through the relay; `want_relay` asks the main loop to start it.
    pub relay_on: bool,
    pub want_relay: bool,
    /// `I` paused playback and waits for `Msg::PrivateGo` to resume it.
    going_private: bool,
    /// After a restart: the position to resume at, and until when to keep correcting
    /// Soloist if it reports playing well before it (a fresh Soloist can start the track
    /// from 0 after accepting our seek). A track change or seek by the user cancels it.
    pending_seek: Option<(u32, Instant, Instant)>, // (position, keep correcting until, last seek)
    /// After a restart while paused: reload this position on the next play.
    reload_at: Option<u32>,
    /// Ignore stale "Soloist stopped" messages from the old process.
    quiet_until: Instant,
    /// When Soloist last died on its own and was started again (at most once a minute).
    revived_at: Option<Instant>,
    pub focus: Focus,
    pub input: String,
    pub input_mode: InputMode,
    /// The playlist `N` is renaming.
    renaming: String,
    /// Which past search ↑/↓ brought back into the search box.
    history_at: Option<usize>,
    pub sleep: Option<SleepTimer>,
    pub status: String,
    pub loading: bool,
    pub quit: bool,

    // playback
    /// The list playing. `order` indexes `ctx` and then `recs` (see [`App::at`]).
    ctx: Rows,
    /// Smart-shuffle recommendations, kept apart so a big list isn't copied to add them.
    recs: Vec<Row>,
    /// How many of `recs` have gone into `order` (each goes in once).
    recs_used: usize,
    /// Bumped for every new playing list and every fetch, so only the latest answer counts.
    recs_gen: u64,
    /// A recommendations fetch is on its way.
    recs_wait: bool,
    /// The list the playing context came from (uri, title), for `w`.
    ctx_src: (String, String),
    /// `w` opened that list: select the playing song once it's shown.
    jump: bool,
    order: Vec<usize>,
    cursor: usize,
    pub queue: VecDeque<Row>,
    pub now: Option<Row>,
    pub playing: bool,
    pos_ms: u32,
    pos_at: Instant,
    /// The last seek (target, when): Soloist's report for an earlier seek can arrive after it.
    seeked: Option<(u32, Instant)>,
    /// Soloist: the uri we asked for and when; transitional events are ignored until it starts.
    awaiting: Option<(String, Instant)>,
    /// Soloist: the next track we already put in Soloist's own queue (so it switches
    /// gaplessly instead of autoplaying). Soloist can't un-queue, so we track it to consume it.
    ahead: Option<String>,
    vol: u32,
    vol_set_at: Instant,
    pub shuffle: bool,
    /// Smart shuffle: a recommendation after every few songs (only with `shuffle`).
    pub smart: bool,
    pub repeat: Repeat,
    rng: u64,

    // library, lyrics, art
    pub liked: HashSet<String>,
    pub lyrics_open: bool,
    pub lyrics: Option<LyricsSlot>,
    /// Terminal image support (None = art disabled).
    pub img_picker: Option<ratatui_image::picker::Picker>,
    pub art_on: bool,
    pub theme: usize,
    /// (cover url, its colour) for the `cover` theme.
    pub tint: Option<(String, Option<[u8; 3]>)>,
    pub art: Option<Art>,
    /// The next song's cover (url, bytes), fetched while this one ends so it shows at once.
    next_art: Option<(String, bytes::Bytes)>,
    /// Cell size the UI has room for (set while drawing).
    pub art_want: Option<(u16, u16)>,
    /// Album and artist page headers, by uri (an empty one while it loads).
    pub infos: HashMap<String, api::Info>,
    /// The header's picture, and the cell size the UI has room for it.
    pub info_art: Option<Art>,
    pub info_want: Option<(u16, u16)>,
    /// The lyrics lines last drawn and the first one's index (for clicks).
    pub lyrics_rows: (Rect, usize),
    /// Where the last frame drew the sidebar list, the track table and the progress bar (for clicks).
    pub side_area: Rect,
    pub main_area: Rect,
    pub bar_area: Rect,
    /// The device, "vol" and the ⇄ ↻ ⊘ icons on the now-playing line, clicked like their keys.
    pub flag_areas: [Rect; 5],
    /// The transport, ♥, title and artist on the now-playing line and the toolbar under it.
    pub buttons: Vec<(Rect, Button)>,
    /// The open volume slider's bar (for clicks and drags).
    pub vol_bar: Rect,
    /// The open EQ panel or playlist picker: its whole box, and its list rows with their scroll.
    pub popup_area: Rect,
    pub popup_rows: (Rect, usize),
    /// Last click on a table row (when, row), to spot a double-click.
    last_click: Option<(Instant, usize)>,
    /// The pane the pointer was last over: focus follows it when it crosses into the other one.
    hover: Option<Focus>,
    /// "Add to playlist" popup.
    pub chooser: Option<Chooser>,
    /// From `remap =` in the config: in the lists, this key acts as that one.
    pub remap: HashMap<KeyCode, KeyCode>,
    /// First `D` press: (track uri, when) — the second press within a few seconds removes.
    confirm_remove: Option<(String, Instant)>,
}

const SEEK_MS: u32 = 10_000;

fn for_you_status(n: usize) -> String {
    format!("For You: {n} songs from what you play, worked out here. X: not interested · R: new picks")
}

fn playlists_status(n: usize) -> String {
    format!("{n} playlists. Tab to switch panes, / to search, ? for keys.")
}
const VOL_STEP: u32 = 5; // percent

impl App {
    pub fn new(
        session: Session,
        engine: Engine,
        vol: u32,
        web: Option<Arc<Mutex<WebToken>>>,
        tx: UnboundedSender<Msg>,
        audio: AudioSettings,
        eq: Option<Eq>,
    ) -> Self {
        let user = session.username();
        let (shuffle, smart, sort) = (audio.shuffle, audio.smart, Sort::ALL[(audio.sort as usize).min(Sort::ALL.len() - 1)]);
        let repeat = [Repeat::Off, Repeat::All, Repeat::One][audio.repeat.min(2) as usize];
        engine.set_repeat_track(repeat == Repeat::One);
        let (theme, tint) = (audio.theme, audio.tint.map(|c| (String::new(), Some(c))));
        let side = vec![
            SideItem { name: "♥ Liked Songs".into(), uri: format!("spotify:user:{user}:collection"), kind: SideKind::Liked, editable: false, pinned: false },
            SideItem { name: "◉ Albums".into(), uri: api::SAVED_ALBUMS.into(), kind: SideKind::Liked, editable: false, pinned: false },
            SideItem { name: "◈ Artists".into(), uri: api::FOLLOWED_ARTISTS.into(), kind: SideKind::Liked, editable: false, pinned: false },
            SideItem { name: "✦ For You".into(), uri: FOR_YOU.into(), kind: SideKind::ForYou, editable: false, pinned: false },
            SideItem { name: "≡ Queue".into(), uri: "trill:queue".into(), kind: SideKind::Queue, editable: false, pinned: false },
            SideItem { name: "⌕ Search".into(), uri: "trill:search".into(), kind: SideKind::Search, editable: false, pinned: false },
        ];
        let seed = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .map(|d| d.as_nanos() as u64)
            .unwrap_or(0x9E37_79B9_7F4A_7C15)
            | 1;
        
        App {
            session,
            engine,
            web,
            tx,
            side,
            side_state: ListState::default().with_selected(Some(0)),
            view: View::empty(String::new(), "trill".into()),
            back: Vec::new(),
            queue_src: Vec::new(),
            cache: HashMap::new(),
            pending: None,
            search_rows: Arc::new(Vec::new()),
            search_title: "Search".into(),
            sort,
            audio,
            eq,
            eq_allowed: true,
            cache_dir: None,
            data_dir: None,
            not_interested: HashSet::new(),
            logged: None,
            update: None,
            eq_panel: None,
            help_open: false,
            help_scroll: 0,
            find_hay: None,
            vol_open: false,
            devices_open: None,
            connect: Default::default(),
            devices_task: None,
            local_device: String::new(),
            spotify_list: false,
            restart_at: None,
            private_shared: Arc::default(),
            relay_on: false,
            want_relay: false,
            going_private: false,
            pending_seek: None,
            reload_at: None,
            quiet_until: Instant::now(),
            revived_at: None,
            focus: Focus::Side,
            input: String::new(),
            input_mode: InputMode::Search,
            renaming: String::new(),
            history_at: None,
            sleep: None,
            status: "Loading playlists…".into(),
            loading: false,
            quit: false,
            ctx: Arc::new(Vec::new()),
            recs: Vec::new(),
            recs_used: 0,
            recs_gen: 0,
            recs_wait: false,
            ctx_src: (String::new(), String::new()),
            jump: false,
            order: Vec::new(),
            cursor: 0,
            queue: VecDeque::new(),
            now: None,
            playing: false,
            pos_ms: 0,
            pos_at: Instant::now(),
            seeked: None,
            awaiting: None,
            ahead: None,
            vol,
            vol_set_at: Instant::now().checked_sub(std::time::Duration::from_secs(10)).unwrap_or_else(Instant::now),
            shuffle,
            smart: shuffle && smart,
            repeat,
            rng: seed,
            liked: HashSet::new(),
            lyrics_open: false,
            lyrics: None,
            img_picker: None,
            art_on: true,
            theme,
            tint,
            art: None,
            next_art: None,
            art_want: None,
            infos: HashMap::new(),
            info_art: None,
            info_want: None,
            lyrics_rows: (Rect::default(), 0),
            side_area: Rect::default(),
            main_area: Rect::default(),
            bar_area: Rect::default(),
            flag_areas: [Rect::default(); 5],
            buttons: Vec::new(),
            vol_bar: Rect::default(),
            popup_area: Rect::default(),
            popup_rows: (Rect::default(), 0),
            last_click: None,
            hover: None,
            chooser: None,
            remap: HashMap::new(),
            confirm_remove: None,
        }
    }

    // ---------------------------------------------------------------- data loading

    /// Shows the cached playlist list right away (if any), then refreshes it.
    pub fn load_playlists(&mut self) {
        if self.side.len() <= FIXED_SIDE
            && let Some(list) = self.cache_dir.as_deref().and_then(api::read_playlist_cache)
        {
            self.set_playlists(list);
            self.status = playlists_status(self.side.len() - FIXED_SIDE);
        }
        let (s, tx) = (self.session.clone(), self.tx.clone());
        tokio::spawn(async move {
            let _ = tx.send(Msg::Playlists(api::playlists(&s).await));
        });
    }

    /// Replace the playlists in the sidebar, keeping the selected item selected.
    fn set_playlists(&mut self, list: Vec<(String, String, bool, bool)>) {
        let sel = self.side_state.selected().and_then(|i| self.side.get(i)).map(|s| s.uri.clone());
        self.side.truncate(FIXED_SIDE);
        self.side.extend(list.into_iter().map(|(uri, name, editable, pinned)| SideItem { name, uri, kind: SideKind::Playlist, editable, pinned }));
        let i = sel.and_then(|u| self.side.iter().position(|s| s.uri == u)).unwrap_or(0);
        self.side_state.select(Some(i.min(self.side.len() - 1)));
    }

    pub(crate) fn open(&mut self, uri: String, title: String, push_back: bool, force: bool) {
        self.lyrics_open = false; // the lyrics view would hide the list being opened
        if push_back && !self.view.uri.is_empty() {
            let prev = std::mem::replace(&mut self.view, View::empty(String::new(), String::new()));
            self.back.push(prev);
            if self.back.len() > 20 {
                self.back.remove(0);
            }
        }
        if !force && uri != FOR_YOU && let Some(rows) = self.cache.get(&uri).cloned() {
            self.show(uri, title, rows);
            return;
        }
        // For You from disk, as it was last worked out, unless that was a while ago
        if !force
            && uri == FOR_YOU
            && let Some(dir) = self.cache_dir.as_deref()
            && api::list_age(dir, &uri).is_some_and(|a| a < FOR_YOU_FRESH)
            && let Some(rows) = api::read_list_cache(dir, &uri)
        {
            let rows: Rows = Arc::new(rows);
            self.cache.insert(uri.clone(), rows.clone()); // so `X` can take songs out of it
            self.status = for_you_status(rows.len());
            self.show(uri, title, rows);
            return;
        }
        // Loaded in an earlier run: show that copy now; a fresh one replaces it if it changed.
        if !force && let Some(rows) = self.cache_dir.as_deref().and_then(|d| api::read_list_cache(d, &uri)) {
            let rows: Rows = Arc::new(rows);
            if rows.len() > 500 {
                crate::trim_heap();
            }
            self.cache.insert(uri.clone(), rows.clone());
            self.status = format!("{title}: {}", count(&rows));
            self.show(uri.clone(), title.clone(), rows.clone());
            self.fetch_rows(uri, title, rows);
            return;
        }
        let known = self.cache.get(&uri).cloned().unwrap_or_default();
        self.view.uri = uri.clone();
        self.view.title = title.clone();
        self.view.rows = Arc::new(Vec::new());
        self.view.all = Arc::new(Vec::new());
        self.view.find = String::new();
        self.view.state = TableState::default();
        self.loading = true;
        self.status = format!("Loading {title}…");
        self.pending = Some(uri.clone());
        self.fetch_rows(uri, title, known);
    }

    /// Load a list; `known` rows (an older copy) spare re-fetching their songs' details.
    fn fetch_rows(&self, uri: String, title: String, known: Rows) {
        let (s, tx) = (self.session.clone(), self.tx.clone());
        if uri == FOR_YOU {
            let Some(dir) = self.data_dir.clone() else { return };
            let liked = self.cache.get(&self.liked_uri()).cloned().or_else(|| {
                self.cache_dir.as_deref().and_then(|d| api::read_list_cache(d, &self.liked_uri())).map(Arc::new)
            });
            let exclude: HashSet<String> = self.liked.iter().chain(&self.not_interested).cloned().collect();
            tokio::spawn(async move {
                let rows = discover::for_you(&s, &dir, liked.unwrap_or_default(), exclude).await;
                let _ = tx.send(Msg::Rows { uri, title, rows });
            });
            return;
        }
        tokio::spawn(async move {
            let rows = api::context_rows(&s, &uri, &known).await;
            let _ = tx.send(Msg::Rows { uri, title, rows });
        });
    }

    fn show(&mut self, uri: String, title: String, rows: Rows) {
        // another list still loading mustn't replace this one when it arrives
        if self.pending.as_deref() != Some(uri.as_str()) {
            self.pending = None;
            self.loading = false;
        }
        let (all, sort) = sorted(self.sort_for(&uri), &uri, rows);
        // a fresh copy of the list on screen keeps what it's narrowed to
        let find = if self.view.uri == uri { std::mem::take(&mut self.view.find) } else { String::new() };
        let rows = self.find_in(&all, &find);
        let sel = if rows.is_empty() { None } else { Some(0) };
        self.view = View { uri, title, rows, all, find, state: TableState::default().with_selected(sel), sort };
        // `w` opened the list, but the song has since left it
        if std::mem::take(&mut self.jump) && !self.select_now() {
            self.show_now_in_queue();
        }
    }

    /// `w`: show the playing song in the list it's playing from.
    fn jump_to_now(&mut self) {
        if self.now.is_none() {
            self.status = "Nothing is playing.".into();
            return;
        }
        self.lyrics_open = false;
        self.focus = Focus::Main;
        if self.select_now() {
            return;
        }
        let (uri, title) = self.ctx_src.clone();
        if !self.now.as_ref().is_some_and(|n| self.ctx.iter().any(|r| r.uri == n.uri)) {
            // A recommendation, or a song started elsewhere: it's in no list we know of.
            self.show_now_in_queue();
            return;
        }
        match uri.as_str() {
            "trill:search" => {
                let rows = self.search_rows.clone();
                self.jump = true;
                self.show(uri, title, rows);
            }
            _ => {
                self.jump = true;
                self.open(uri, title, true, false);
            }
        }
    }

    /// The playing song isn't in a list: show it atop the queue, where `f` and `A` act on it.
    fn show_now_in_queue(&mut self) {
        let Some(uri) = self.now.as_ref().map(|r| r.uri.clone()) else { return };
        self.show_queue();
        self.status = match self.ctx_src.1.as_str() {
            _ if !self.is_rec(&uri) => "This song isn't in a list you're playing. f likes it, A adds it to a playlist.".into(),
            "" => "✦ a recommendation. f likes it, A adds it to a playlist.".into(),
            list => format!("✦ recommended while playing {list}. f likes it, A adds it."),
        };
    }

    /// Select the playing song if the open list has it.
    fn select_now(&mut self) -> bool {
        let Some(now) = self.now.as_ref() else { return false };
        let Some(i) = self.view.rows.iter().position(|r| r.uri == now.uri) else { return false };
        self.view.state.select(Some(i));
        true
    }

    /// The order list `uri` is shown in: its own, else the default.
    fn sort_for(&self, uri: &str) -> Sort {
        self.audio.sorts.get(uri).map_or(self.sort, |&i| Sort::ALL[(i as usize).min(Sort::ALL.len() - 1)])
    }

    /// Step through the sort modes for the open list (`back`: the other way round); each list
    /// remembers its own.
    fn cycle_sort(&mut self, back: bool) {
        let uri = self.view.uri.clone();
        if !sortable(&uri) {
            self.status = "This list keeps its own order (playlists and your library can be sorted).".into();
            return;
        }
        let n = Sort::ALL.len();
        let sort = Sort::ALL[(self.sort_for(&uri) as usize + if back { n - 1 } else { 1 }) % n];
        if sort == self.sort {
            self.audio.sorts.remove(&uri);
        } else {
            self.audio.sorts.insert(uri.clone(), sort as u8);
        }
        self.save_prefs();
        self.status = format!("Sort: {}", sort.label());
        let Some(orig) = self.cache.get(&self.view.uri).cloned() else { return };
        let keep = self.view.state.selected().and_then(|i| self.view.rows.get(i)).map(|r| r.uri.clone());
        let (uri, title) = (self.view.uri.clone(), self.view.title.clone());
        self.show(uri, title, orig);
        if let Some(k) = keep
            && let Some(i) = self.view.rows.iter().position(|r| r.uri == k)
        {
            self.view.state.select(Some(i));
        }
    }

    fn open_side(&mut self) {
        let Some(i) = self.side_state.selected() else { return };
        let item = &self.side[i];
        let (uri, name, kind) = (item.uri.clone(), item.name.clone(), item.kind);
        self.back.clear();
        self.lyrics_open = false;
        match kind {
            SideKind::Queue => self.show_queue(),
            SideKind::Search => {
                let rows = self.search_rows.clone();
                self.show("trill:search".into(), self.search_title.clone(), rows);
            }
            SideKind::Liked | SideKind::Playlist | SideKind::ForYou => self.open(uri, name, false, false),
        }
        // Picking "Search" means "I want to search": open the search box right away.
        self.focus = if kind == SideKind::Search { Focus::Input } else { Focus::Main };
    }

    /// The play order changed: rebuild the Queue view if it's open, so its rows still match.
    pub(super) fn refresh_queue_view(&mut self) {
        if self.view.uri == "trill:queue" {
            let sel = self.view.state.selected();
            self.show_queue();
            self.view.reselect(sel);
        }
    }

    fn show_queue(&mut self) {
        if self.spotify_drives() {
            return self.show_spotify_queue();
        }
        let mut rows = Vec::new();
        self.queue_src.clear();
        if let Some(now) = &self.now {
            rows.push(now.clone());
            self.queue_src.push(QSrc::Now);
        }
        for (i, r) in self.queue.iter().enumerate() {
            rows.push(r.clone());
            self.queue_src.push(QSrc::Manual(i));
        }
        let start = if self.now.is_some() { self.cursor + 1 } else { self.cursor };
        for p in start..(start + 100).min(self.order.len()) {
            rows.push(self.at(self.order[p]).clone());
            self.queue_src.push(QSrc::Upcoming(p));
        }
        self.show("trill:queue".into(), format!("Queue — {} manual, {} upcoming", self.queue.len(), rows.len().saturating_sub(self.queue.len() + self.now.is_some() as usize)), Arc::new(rows));
    }

    pub fn on_msg(&mut self, msg: Msg) {
        match msg {
            Msg::Playlists(Ok(list)) => {
                if let Some(d) = &self.cache_dir {
                    api::write_playlist_cache(d, &list);
                }
                let had_cached = self.side.len() > FIXED_SIDE;
                let n = list.len();
                self.set_playlists(list);
                if !had_cached {
                    self.status = playlists_status(n);
                }
            }
            Msg::Playlists(Err(e)) => self.status = format!("Couldn't load playlists: {e}  (R to retry)"),
            Msg::Rows { uri, title, rows } => {
                let is_current = self.pending.as_deref() == Some(uri.as_str());
                match rows {
                    Ok(rows) => {
                        let big = rows.len() > 500;
                        let rows: Rows = Arc::new(rows);
                        if uri == self.liked_uri() {
                            self.liked = rows.iter().map(|r| r.uri.clone()).collect();
                        }
                        let old = self.cache.insert(uri.clone(), rows.clone());
                        let changed = !old.as_deref().is_some_and(|o| same_rows(o, &rows));
                        if changed && let Some(d) = self.cache_dir.as_deref() {
                            api::save_list_cache(d, &uri, rows.clone());
                        }
                        if big {
                            // Loading a big list decodes megabytes of protobuf that is freed
                            // right away; hand those pages back to the OS instead of keeping them.
                            crate::trim_heap();
                        }
                        if is_current {
                            self.status = if uri == FOR_YOU { for_you_status(rows.len()) } else { format!("{title}: {}", count(&rows)) };
                            self.show(uri, title, rows);
                        } else if changed && self.view.uri == uri {
                            // The copy on screen came from disk; this is the fresh one.
                            self.status = format!("{title}: {} (updated)", count(&rows));
                            self.replace_view_rows(rows);
                        }
                    }
                    Err(e) if is_current => self.status = format!("Couldn't load {title}: {e}  (R to retry)"),
                    // the copy on screen came from disk and stays
                    Err(e) if self.view.uri == uri => self.status = format!("{title}: saved copy, couldn't refresh it: {e}"),
                    Err(_) => {}
                }
                if is_current {
                    self.loading = false;
                    self.pending = None;
                }
            }
            Msg::Search { query, rows } => {
                self.loading = false;
                match rows {
                    Ok((rows, via)) => {
                        self.lyrics_open = false; // results replace whatever covers the list
                        let via = if via == "basic" { "no playlists: set client_id for those" } else { via };
                        self.status = format!("{} results for “{query}” ({via})", rows.len());
                        self.search_title = format!("Search: {query}");
                        self.search_rows = Arc::new(rows);
                        self.back.clear();
                        self.show("trill:search".into(), self.search_title.clone(), self.search_rows.clone());
                        self.focus = Focus::Main;
                        if let Some(i) = self.side.iter().position(|s| s.kind == SideKind::Search) {
                            self.side_state.select(Some(i));
                        }
                    }
                    Err(e) => self.status = format!("Search failed: {e}"),
                }
            }
            Msg::Devices(st) => self.on_devices(st),
            Msg::RemoteTrack(row) => self.on_remote_track(row),
            Msg::Transfer(res) => {
                if let Err(e) = res {
                    self.status = format!("Couldn't move playback: {e}");
                }
            }
            other => self.on_extra_msg(other),
        }
    }

    fn search(&mut self, q: String) {
        if q.trim().is_empty() {
            return;
        }
        self.audio.searches.retain(|s| *s != q);
        self.audio.searches.insert(0, q.clone());
        self.audio.searches.truncate(crate::audio::SEARCHES);
        self.audio.save();
        self.loading = true;
        self.status = format!("Searching “{q}”…");
        let (s, tx, web) = (self.session.clone(), self.tx.clone(), self.web.clone());
        tokio::spawn(async move {
            let rows = api::search(&s, web, &q).await;
            let _ = tx.send(Msg::Search { query: q, rows });
        });
    }

    // ---------------------------------------------------------------- playback

    pub fn position_ms(&self) -> u32 {
        if self.playing {
            self.pos_ms.saturating_add(self.pos_at.elapsed().as_millis() as u32)
        } else {
            self.pos_ms
        }
    }

    fn rand(&mut self) -> u64 {
        // xorshift64*: plenty for shuffling a playlist
        self.rng ^= self.rng >> 12;
        self.rng ^= self.rng << 25;
        self.rng ^= self.rng >> 27;
        self.rng.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }

    /// Rebuild `order`, keeping the current track at the cursor.
    fn reorder(&mut self, keep: Option<usize>) {
        self.order = (0..self.ctx.len()).collect();
        if self.shuffle {
            for i in (1..self.order.len()).rev() {
                let j = (self.rand() % (i as u64 + 1)) as usize;
                self.order.swap(i, j);
            }
            if let Some(k) = keep
                && let Some(p) = self.order.iter().position(|&x| x == k)
            {
                self.order.swap(0, p);
            }
            self.cursor = 0;
        } else {
            self.cursor = keep.unwrap_or(0);
        }
    }

    /// Smart shuffle: one recommendation not used yet after every 3 songs still to come.
    fn weave(&mut self) {
        if !self.smart {
            return;
        }
        let n = self.ctx.len();
        let mut fresh = (n + self.recs_used..n + self.recs.len()).filter(|&i| !self.not_interested.contains(&self.recs[i - n].uri)).peekable();
        weave(&mut self.order, self.cursor + 1, &mut fresh);
        self.recs_used = fresh.peek().map_or(self.recs.len(), |&i| i - n);
    }

    /// Smart shuffle ran out of ✦ songs ahead in a long list: fetch more, from the song playing.
    fn top_up_recs(&mut self) {
        if !self.smart || self.spotify_list || self.recs_wait || self.recs.is_empty() || self.recs_used < self.recs.len() {
            return;
        }
        let n = self.ctx.len();
        let ahead = self.order.get(self.cursor + 1..).unwrap_or_default();
        if ahead.len() >= 3 && !ahead.iter().any(|&o| o >= n) {
            self.fetch_recs();
        }
    }

    /// Whether `uri` is playing as a smart-shuffle recommendation (shown with ✦).
    pub fn is_rec(&self, uri: &str) -> bool {
        self.recs.iter().any(|r| r.uri == uri)
    }

    /// Entry `i` of the play order's index space: the list, then the recommendations.
    fn at(&self, i: usize) -> &Row {
        self.ctx.get(i).unwrap_or_else(|| &self.recs[i - self.ctx.len()])
    }

    /// The first fetch for a list uses the list's own radio; a top-up, the playing song's.
    fn fetch_recs(&mut self) {
        let list = if self.recs.is_empty() { self.ctx_src.0.clone() } else { String::new() };
        let (s, tx) = (self.session.clone(), self.tx.clone());
        let Some(track) = self.now.as_ref().or(self.ctx.first()).map(|r| r.uri.clone()) else { return };
        self.recs_gen += 1;
        self.recs_wait = true;
        let seq = self.recs_gen;
        tokio::spawn(async move {
            let rows = api::recommendations(&s, &list, &track).await;
            let _ = tx.send(Msg::Recs { seq, rows });
        });
    }

    fn load(&mut self, row: Row) {
        if self.remote().is_some() {
            self.connect_play(&row);
            (self.pos_ms, self.pos_at, self.playing) = (0, Instant::now(), true);
            self.now = Some(row);
            self.refresh_queue_view();
            return;
        }
        self.pending_seek = None; // a resume belongs to the track it was set for
        self.reload_at = None;
        self.seeked = None;
        if self.ahead.take().is_some() {
            // Burn the pre-queued track so it can't play later; `play` follows immediately.
            self.engine.skip_next();
        }
        if !self.connect_play(&row) {
            self.engine.load(&row.uri);
        }
        self.awaiting = Some((row.uri.clone(), Instant::now()));
        self.pos_ms = 0;
        self.pos_at = Instant::now();
        self.now = Some(row);
        self.refresh_queue_view();
    }

    /// Play `rows[idx]`, making the track rows of that list the playback context.
    fn play_list(&mut self, rows: &Rows, idx: usize) {
        let tracks: Vec<Row> = rows.iter().filter(|r| r.kind == Kind::Track).cloned().collect();
        let target = &rows[idx].uri;
        let before = rows[..idx].iter().filter(|r| r.kind == Kind::Track).count();
        let pos = if tracks.get(before).map(|r| &r.uri) == Some(target) { before } else { 0 };
        self.ctx = if tracks.len() == rows.len() { rows.clone() } else { Arc::new(tracks) };
        self.ctx_src = (self.view.uri.clone(), self.view.title.clone());
        self.spotify_list = self.plays_as_list(rows);
        self.recs.clear();
        (self.recs_used, self.recs_wait) = (0, false);
        self.recs_gen += 1;
        self.reorder(Some(pos));
        let row = self.at(self.order[self.cursor]).clone();
        self.load(row);
        if self.smart {
            self.fetch_recs();
        }
    }

    fn peek_next(&self) -> Option<Row> {
        if self.repeat == Repeat::One {
            return self.now.clone();
        }
        if let Some(r) = self.queue.front() {
            return Some(r.clone());
        }
        let p = self.cursor + 1;
        if p < self.order.len() {
            Some(self.at(self.order[p]).clone())
        } else if self.repeat == Repeat::All && !self.order.is_empty() {
            Some(self.at(self.order[0]).clone())
        } else {
            None
        }
    }

    /// Move cursor/queue to the next track and return it (None = end of list).
    /// `auto` = track ended naturally (respects repeat-one).
    fn advance(&mut self, auto: bool) -> Option<Row> {
        if auto && self.repeat == Repeat::One {
            return self.now.clone();
        }
        if let Some(r) = self.queue.pop_front() {
            return Some(r);
        }
        if self.order.is_empty() {
            return None;
        }
        if self.cursor + 1 < self.order.len() {
            self.cursor += 1;
        } else if self.repeat == Repeat::All {
            self.cursor = 0;
        } else {
            self.status = "End of list".into();
            return None;
        }
        Some(self.at(self.order[self.cursor]).clone())
    }

    fn next(&mut self, auto: bool) {
        if !auto && self.remote_skip(true) {
            return;
        }
        if auto && self.sleep.as_ref().is_some_and(|s| s.until.is_none()) {
            // ended before the timer caught it: stop whatever Soloist moved on to
            self.stop();
            self.finish_sleep();
            return;
        }
        match self.advance(auto) {
            // Soloist already has it queued: skip to it rather than queue a duplicate.
            Some(r) if self.ahead.as_deref() == Some(r.uri.as_str()) => {
                self.ahead = None;
                self.engine.skip_next();
                self.awaiting = Some((r.uri.clone(), Instant::now()));
                self.pos_ms = 0;
                self.pos_at = Instant::now();
                self.now = Some(r);
                self.refresh_queue_view();
            }
            Some(r) => self.load(r),
            None if auto => self.stop(),
            None => {}
        }
        self.top_up_recs();
    }

    fn prev(&mut self) {
        if self.remote_skip(false) {
            return;
        }
        if self.position_ms() > 3000 || self.order.is_empty() {
            self.seek_to(0);
            return;
        }
        let in_order = self.order.get(self.cursor).map(|&o| &self.at(o).uri);
        if self.now.as_ref().is_some_and(|n| Some(&n.uri) != in_order) {
            // a queued song (or one picked elsewhere) is playing: back to the list's song before it
        } else if self.cursor > 0 {
            self.cursor -= 1;
        } else if self.repeat == Repeat::All {
            self.cursor = self.order.len() - 1;
        }
        let row = self.at(self.order[self.cursor]).clone();
        self.load(row);
    }

    fn stop(&mut self) {
        self.engine.stop();
        self.playing = false;
        self.pos_ms = 0;
        // Soloist has moved on (autoplay at the end of the list): play ours again on Space.
        self.reload_at = Some(0);
    }

    fn toggle(&mut self) {
        if self.remote_toggle() {
            return;
        }
        if let Some(pos) = self.reload_at.take()
            && let Some(row) = self.now.clone()
        {
            // Player was restarted while paused: bring the track back where it was.
            self.load(row);
            self.resume_at(pos);
            return;
        }
        if self.now.is_none() {
            // nothing loaded: play whatever is selected
            self.activate();
        } else if self.playing {
            self.engine.pause();
        } else {
            self.engine.resume();
        }
    }

    /// Seek to `pos` once the reloaded track plays (see `pending_seek`).
    fn resume_at(&mut self, pos: u32) {
        if pos > 1000 {
            let now = Instant::now();
            // "last seek" a second ago: the first report of playing from the start seeks at once
            let ago = now.checked_sub(std::time::Duration::from_secs(1)).unwrap_or(now);
            self.pending_seek = Some((pos, now + std::time::Duration::from_secs(10), ago));
        }
    }

    /// Seek again while Soloist plays well before the resume point (see `pending_seek`).
    /// Runs on each position report and each second: after a restart Soloist first sends
    /// the old session's snapshot, then starts our track from 0 and may report nothing more.
    /// Log the song playing once it has played 30 s (again after it starts over), for For You.
    pub fn note_play(&mut self) {
        let Some(now) = self.now.as_ref() else { return };
        let pos = self.position_ms();
        if pos >= 30_000 && self.logged.as_deref() != Some(now.uri.as_str()) {
            if let Some(dir) = self.data_dir.as_deref() {
                discover::log_play(dir, now);
            }
            self.logged = Some(now.uri.clone());
        } else if pos < 5_000 && self.logged.as_deref() == Some(now.uri.as_str()) {
            self.logged = None; // repeat one, or played again: counts again after 30 s
        }
    }

    pub fn check_resume(&mut self) {
        let Some((want, until, last)) = self.pending_seek else { return };
        if Instant::now() > until {
            self.pending_seek = None;
        } else if self.awaiting.is_none() && self.playing && self.position_ms() + 2500 < want && last.elapsed().as_millis() >= 1000 {
            log::debug!("resume: at {} ms, seeking to {want} ms", self.position_ms());
            self.engine.seek(want);
            self.pending_seek = Some((want, until, Instant::now()));
        }
    }

    fn seek_to(&mut self, ms: u32) {
        if self.remote_seek(ms) {
            return;
        }
        self.pending_seek = None;
        if self.now.is_some() {
            self.engine.seek(ms);
            self.pos_ms = ms;
            self.pos_at = Instant::now();
            self.seeked = Some((ms, self.pos_at));
        }
    }

    /// A position report that belongs to an earlier seek than the last one (pressing `.`
    /// quickly would otherwise lose every other seek).
    fn stale_position(&self, pos_ms: u32) -> bool {
        self.seeked.is_some_and(|(want, at)| at.elapsed() < Duration::from_secs(1) && pos_ms.abs_diff(want) > 1500)
    }

    fn seek_by(&mut self, delta: i64) {
        let dur = self.now.as_ref().map(|r| r.duration_ms).unwrap_or(0) as i64;
        let to = (self.position_ms() as i64 + delta).clamp(0, (dur - 1000).max(0));
        self.seek_to(to as u32);
    }

    /// The volume of the device playing (this computer unless another one is).
    pub fn volume_pct(&self) -> u32 {
        self.remote_volume_pct().unwrap_or(self.vol)
    }

    fn change_volume(&mut self, up: bool) {
        let v = self.volume_pct();
        self.set_volume(if up { v + VOL_STEP } else { v.saturating_sub(VOL_STEP) });
    }

    fn set_volume(&mut self, pct: u32) {
        if self.remote_volume(pct) {
            return;
        }
        self.vol = pct.min(100);
        self.vol_set_at = Instant::now();
        self.engine.set_volume(self.vol);
        self.save_volume();
    }

    fn save_volume(&self) {
        if let Some(c) = self.session.cache() {
            c.save_volume((self.vol * u16::MAX as u32 / 100) as u16);
        }
    }

    /// Write the keyboard toggles (shuffle, repeat, sort, art) next to the EQ settings.
    pub(crate) fn save_prefs(&mut self) {
        self.audio.shuffle = self.shuffle;
        self.audio.smart = self.smart;
        self.audio.repeat = self.repeat as u8;
        self.audio.sort = self.sort as u8;
        // without an image-capable terminal art_on is false whatever was saved: keep that
        if self.img_picker.is_some() {
            self.audio.art = self.art_on;
        }
        self.audio.theme = self.theme;
        self.audio.tint = self.tint.as_ref().and_then(|t| t.1).or(self.audio.tint);
        self.audio.save();
    }

    /// Soloist autoplays a radio track the moment ours ends. To avoid that, we hand it our
    /// next track via its own queue ~8 s before the end; it then switches gaplessly.
    /// Returns when that should happen (None = nothing to do).
    pub fn end_deadline(&self) -> Option<Instant> {
        let lead_ms = 8_000 + self.audio.crossfade_s * 1000; // crossfade starts earlier
        if self.remote().is_some()
            || self.spotify_list
            || !self.playing
            || self.awaiting.is_some()
            || self.ahead.is_some()
            || self.repeat == Repeat::One
            || self.sleep.as_ref().is_some_and(|s| s.until.is_none())
        {
            return None;
        }
        let dur = self.now.as_ref()?.duration_ms;
        self.peek_next()?;
        let remaining = dur.saturating_sub(lead_ms).saturating_sub(self.position_ms());
        Some(Instant::now() + std::time::Duration::from_millis(remaining as u64))
    }

    pub fn on_end_deadline(&mut self) {
        if self.end_deadline().is_some_and(|d| d <= Instant::now() + std::time::Duration::from_millis(50))
            && let Some(r) = self.peek_next()
        {
            self.engine.add_to_queue(&r.uri);
            self.prefetch_art(&r);
            self.ahead = Some(r.uri);
        }
    }

    /// True when the current track is (about) finished — used to tell a natural end apart
    /// from the user changing tracks on another device.
    fn near_end(&self) -> bool {
        let dur = self.now.as_ref().map(|r| r.duration_ms).unwrap_or(0);
        // with crossfade, Soloist moves on that much earlier
        dur > 0 && self.position_ms() + 5000 + self.audio.crossfade_s * 1000 >= dur
    }

    /// Returns true if the UI needs a redraw.
    pub fn on_engine(&mut self, ev: EngineEvent) -> bool {
        // Playing on another device: Soloist only reports its own idle state meanwhile.
        if self.remote().is_some()
            && matches!(
                ev,
                EngineEvent::Position { .. }
                    | EngineEvent::TrackChanged(_)
                    | EngineEvent::Idle
            )
        {
            return false;
        }
        if let Some((_, at)) = &self.awaiting
            && at.elapsed().as_secs() >= 10
        {
            self.awaiting = None; // never got confirmation; stop waiting
        }
        match ev {
            EngineEvent::Position { pos_ms, playing } => {
                if self.awaiting.is_some() {
                    return false; // belongs to the previous track
                }
                if let Some(p) = playing {
                    self.playing = p;
                }
                if self.stale_position(pos_ms) {
                    return true;
                }
                self.pos_ms = pos_ms;
                self.pos_at = Instant::now();
                self.check_resume();
            }
            EngineEvent::TrackChanged(row) => {
                if self.reload_at.is_some() {
                    return false; // not ours (autoplay or a stale snapshot); Space reloads ours
                }
                if let Some((want, _)) = &self.awaiting {
                    if *want == row.uri {
                        // No seek here: after a restart this is often the new Soloist's stale
                        // snapshot, and a seek before it starts our track is lost. check_resume
                        // seeks once it reports playing.
                        if let Some(now) = self.now.as_mut()
                            && now.art.is_none()
                        {
                            now.art = row.art;
                        }
                        self.awaiting = None;
                        self.pos_ms = 0;
                        self.pos_at = Instant::now();
                    }
                    return false;
                }
                if let Some(now) = self.now.as_mut()
                    && now.uri == row.uri
                {
                    if now.art.is_none() && row.art.is_some() {
                        now.art = row.art;
                        return true;
                    }
                    return false;
                }
                if self.ahead.as_deref() == Some(row.uri.as_str()) {
                    // Soloist moved to the track we pre-queued: catch our state up.
                    self.ahead = None;
                    match self.advance(true) {
                        Some(r) if r.uri == row.uri => {
                            self.now = Some(r);
                            self.pos_ms = 0;
                            self.pos_at = Instant::now();
                            self.refresh_queue_view();
                            self.top_up_recs();
                        }
                        Some(r) => self.load(r), // plan changed since we queued it
                        None => self.stop(),
                    }
                } else if self.now.is_some() && self.near_end() && !self.spotify_list {
                    // Soloist moved on by itself (autoplay) at the end of our track: play our next.
                    self.next(true);
                } else {
                    // Spotify's list moved on, or a change from another device (phone etc.): follow
                    // it, keeping our place in the list so smart shuffle can carry on from there.
                    if let Some(i) = self.ctx.iter().position(|r| r.uri == row.uri)
                        && let Some(p) = self.order.iter().position(|&o| o == i)
                    {
                        self.cursor = p;
                    }
                    self.now = Some(row);
                    self.pos_ms = 0;
                    self.pos_at = Instant::now();
                    self.refresh_queue_view();
                }
            }
            EngineEvent::Idle => {
                if self.awaiting.is_some() {
                    return false;
                }
                if self.now.is_some() && self.near_end() && !self.spotify_list {
                    self.next(true);
                } else {
                    self.playing = false;
                }
            }
            EngineEvent::Volume(v) => {
                // Soloist echoes volume changes late; don't let an old echo undo a keypress.
                if self.vol_set_at.elapsed().as_millis() < 1500 || v.min(100) == self.vol {
                    return false;
                }
                self.vol = v.min(100); // changed from the phone / another Connect device
                self.save_volume();
            }
            // Soloist crashed or was killed: start it again and carry on where it was.
            EngineEvent::Exited(m)
                if Instant::now() >= self.quiet_until
                    && self.restart_at.is_none()
                    && !m.contains("expired")
                    && self.revived_at.is_none_or(|t| t.elapsed().as_secs() >= 60) =>
            {
                log::warn!("{m} Restarting it.");
                self.revived_at = Some(Instant::now());
                self.restart_at = Some(Instant::now() + std::time::Duration::from_secs(1));
                self.status = format!("{m} Restarting it…");
            }
            EngineEvent::Exited(_) if self.restart_at.is_some() => return false, // already restarting
            EngineEvent::Status(m) | EngineEvent::Exited(m) => {
                if Instant::now() < self.quiet_until {
                    return false;
                }
                self.status = m;
            }
            EngineEvent::Deactivated => return false, // only awaited while quitting
        }
        true
    }

    // ---------------------------------------------------------------- audio settings

    fn apply_eq(&mut self) {
        self.audio.save();
        match &self.eq {
            Some(eq) => {
                eq.apply(&self.audio.gains());
                self.status = format!("EQ: {}", self.audio.preset_name());
            }
            None if self.audio.is_flat() => self.status = format!("EQ: {}", self.audio.preset_name()),
            None if !self.eq_allowed => self.status = if cfg!(target_os = "linux") { "EQ is disabled (eq = off in config)" } else { "EQ needs PipeWire, which is Linux-only" }.into(),
            None => {
                // First non-flat setting: start the EQ and reroute the player (short restart).
                self.restart_at = Some(Instant::now() + std::time::Duration::from_millis(900));
                self.status = format!("EQ: {} (starting EQ…)", self.audio.preset_name());
            }
        }
    }

    /// The main loop should start the EQ process before the next player restart.
    pub fn eq_wanted(&self) -> bool {
        self.eq.is_none() && self.eq_allowed && !self.audio.is_flat()
    }

    fn cycle_crossfade(&mut self) {
        self.audio.cycle_crossfade();
        self.audio.save();
        // debounce: tapping x a few times only restarts once
        self.restart_at = Some(Instant::now() + std::time::Duration::from_millis(1200));
        self.status = match self.audio.crossfade_s {
            0 => "Crossfade off (applying…)".into(),
            s => format!("Crossfade {s} s (applying…)"),
        };
    }

    pub fn restart_due(&self) -> bool {
        self.restart_at.is_some_and(|t| t <= Instant::now())
    }

    /// Returns what to resume after the player restarts.
    pub fn begin_restart(&mut self) -> Option<(Row, u32, bool)> {
        self.restart_at = None;
        self.awaiting = None;
        self.ahead = None; // the new process has an empty queue
        self.quiet_until = Instant::now() + std::time::Duration::from_secs(4);
        self.now.clone().map(|r| (r, self.position_ms(), self.playing))
    }

    pub fn finish_restart(&mut self, engine: Engine, resume: Option<(Row, u32, bool)>) {
        self.engine = engine;
        self.engine.set_repeat_track(self.repeat == Repeat::One);
        self.quiet_until = Instant::now() + std::time::Duration::from_secs(2);
        match resume {
            Some((row, pos, true)) => {
                self.load(row);
                self.resume_at(pos);
            }
            Some((_, pos, false)) => {
                self.reload_at = Some(pos);
                self.playing = false;
            }
            None => {}
        }
        let xfade = match self.audio.crossfade_s {
            0 => "crossfade off".to_string(),
            s => format!("crossfade {s} s"),
        };
        self.status = if self.revived_at.is_some_and(|t| t.elapsed().as_secs() < 30) {
            "Soloist restarted.".into()
        } else {
            format!("EQ: {} · {xfade}", self.audio.preset_name())
        };
    }

    fn on_eq_key(&mut self, band: usize, k: KeyEvent) {
        let n = BANDS.len();
        match k.code {
            KeyCode::Esc | KeyCode::Char('E') | KeyCode::Char('q') => {
                self.eq_panel = None;
            }
            KeyCode::Up | KeyCode::Char('k') => self.eq_panel = Some((band + n - 1) % n),
            KeyCode::Down | KeyCode::Char('j') => self.eq_panel = Some((band + 1) % n),
            KeyCode::Left | KeyCode::Char('h') => {
                self.audio.nudge(band, -1.0);
                self.apply_eq();
            }
            KeyCode::Right | KeyCode::Char('l') => {
                self.audio.nudge(band, 1.0);
                self.apply_eq();
            }
            KeyCode::Char('0') => {
                self.audio.set_band(band, 0.0);
                self.apply_eq();
            }
            KeyCode::Char('p') | KeyCode::Char('e') | KeyCode::Tab => {
                self.audio.cycle_preset(false);
                self.apply_eq();
            }
            KeyCode::Char('P') | KeyCode::BackTab => {
                self.audio.cycle_preset(true);
                self.apply_eq();
            }
            KeyCode::Char('f') => {
                self.audio.preset = 0;
                self.apply_eq();
            }
            KeyCode::Char('x') => self.cycle_crossfade(),
            KeyCode::Char(' ') => self.toggle(),
            _ => {}
        }
    }

    // ---------------------------------------------------------------- desktop (MPRIS)

    pub fn on_remote(&mut self, cmd: Remote) {
        match cmd {
            Remote::PlayPause => self.toggle(),
            Remote::Play => {
                if !self.playing {
                    self.toggle()
                }
            }
            Remote::Pause | Remote::Stop => {
                if self.playing {
                    self.toggle()
                }
            }
            Remote::Next => self.next(false),
            Remote::Prev => self.prev(),
            Remote::Seek(ms) => self.seek_by(ms),
            Remote::SetPosition(ms) => self.seek_to(ms),
            Remote::Volume(v) => self.set_volume(v),
            Remote::Shuffle(on) => {
                if on != self.shown_modes().0 && !self.spotify_shuffle(on) {
                    self.set_shuffle(on, false)
                }
            }
            Remote::Loop(r) if self.spotify_repeat(r) => {}
            Remote::Loop(r) => {
                self.repeat = r;
                self.save_prefs();
                self.engine.set_repeat_track(r == Repeat::One);
            }
        }
    }

    /// `s`: shuffle off → on → smart → off.
    fn toggle_shuffle(&mut self) {
        if self.spotify_cycle_shuffle() {
            return;
        }
        match (self.shuffle, self.smart) {
            (false, _) => self.set_shuffle(true, false),
            (true, false) => self.set_shuffle(true, true),
            (true, true) => self.set_shuffle(false, false),
        }
    }

    fn set_shuffle(&mut self, on: bool, smart: bool) {
        (self.shuffle, self.smart) = (on, on && smart);
        self.save_prefs();
        // A playing recommendation isn't in the list's order: carry on after the list song before it.
        let cur = self.order.get(..=self.cursor).and_then(|o| o.iter().rev().find(|&&c| c < self.ctx.len()).copied());
        self.reorder(cur);
        self.weave();
        if self.smart && self.recs.is_empty() && !self.ctx.is_empty() {
            self.fetch_recs();
        } else {
            self.top_up_recs(); // ✦ songs heard before the reshuffle don't come back
        }
        self.refresh_queue_view();
        self.status = match (self.shuffle, self.smart) {
            (true, true) => "Smart shuffle: a recommendation (✦) after every 3 songs".into(),
            (true, false) => "Shuffle on".into(),
            _ => "Shuffle off".into(),
        };
    }

    // ---------------------------------------------------------------- keys

    fn activate(&mut self) {
        let Some(i) = self.view.state.selected() else { return };
        let rows = self.view.rows.clone();
        let Some(row) = rows.get(i) else { return };
        if self.view.uri == "trill:queue" {
            match self.queue_src.get(i).copied() {
                Some(QSrc::Now) => self.seek_to(0),
                Some(QSrc::Manual(q)) => {
                    if let Some(r) = self.queue.remove(q) {
                        self.load(r);
                    }
                }
                // Spotify's list: start it again from there (a song only queued plays on its own)
                Some(QSrc::Spotify(_)) => self.load(row.clone()),
                Some(QSrc::Upcoming(p)) if p < self.order.len() => {
                    self.cursor = p;
                    let r = self.at(self.order[p]).clone();
                    self.load(r);
                }
                _ => {}
            }
            self.show_queue();
            return;
        }
        match row.kind {
            Kind::Track => self.play_list(&rows, i),
            Kind::Album | Kind::Playlist | Kind::Artist => {
                let title = if row.artist.is_empty() { row.title.clone() } else { format!("{} — {}", row.title, row.artist) };
                self.open(row.uri.clone(), title, true, false);
            }
        }
    }

    fn enqueue(&mut self) {
        let Some(i) = self.view.state.selected() else { return };
        let Some(r) = self.view.rows.get(i).filter(|r| r.kind == Kind::Track).cloned() else { return };
        if !self.spotify_enqueue(&r) {
            self.status = format!("Queued: {} ({} in queue)", r.title, self.queue.len() + 1);
            self.queue.push_back(r);
        }
        self.view.state.select(Some((i + 1).min(self.view.rows.len().saturating_sub(1))));
    }

    fn move_sel(&mut self, delta: isize) {
        let (len, sel) = match self.focus {
            Focus::Side => (self.side.len(), self.side_state.selected()),
            _ => (self.view.rows.len(), self.view.state.selected()),
        };
        if len == 0 {
            return;
        }
        let cur = sel.unwrap_or(0) as isize;
        let next = (cur + delta).clamp(0, len as isize - 1) as usize;
        match self.focus {
            Focus::Side => self.side_state.select(Some(next)),
            _ => self.view.state.select(Some(next)),
        }
    }

    /// Click a sidebar entry to open it, a row to select it (double-click plays), the progress
    /// bar to seek; the wheel scrolls the pane under the pointer. Returns whether to redraw,
    /// so pointer moves (sent on every motion while mouse capture is on) cost no frame.
    pub fn on_mouse(&mut self, m: MouseEvent) -> bool {
        let pos = (m.column, m.row);
        let modal = self.help_open || self.eq_panel.is_some() || self.chooser.is_some() || self.vol_open || self.devices_open.is_some();
        match m.kind {
            MouseEventKind::ScrollDown | MouseEventKind::ScrollUp => {
                let up = m.kind == MouseEventKind::ScrollUp;
                if self.help_open {
                    self.key_as_is(if up { KeyCode::Up } else { KeyCode::Down });
                    return true;
                }
                // typing a search: ↑↓ there would swap in past searches over what's typed
                if self.focus == Focus::Input && self.input_mode != InputMode::Find {
                    return false;
                }
                // the wheel over "vol" turns the volume, slider open or not
                if !modal && self.flag_areas[1].contains(pos.into()) {
                    self.change_volume(up);
                    return true;
                }
                // over the progress bar it seeks, 5 s a step
                if !modal && self.now.is_some() && self.bar_area.contains(pos.into()) {
                    let ms = self.position_ms() as i64 + if up { 5000 } else { -5000 };
                    self.seek_to(ms.max(0) as u32);
                    return true;
                }
                if !modal && self.focus != Focus::Input {
                    if self.side_area.contains(pos.into()) {
                        self.focus = Focus::Side;
                    } else if self.main_area.contains(pos.into()) {
                        self.focus = Focus::Main;
                    }
                }
                // as arrow keys, so popups and the lyrics view scroll the way they already do
                self.key_as_is(if up { KeyCode::Up } else { KeyCode::Down });
            }
            MouseEventKind::Down(MouseButton::Left) => {
                // a double click is two clicks on the same row of the same list; a click
                // anywhere else in between starts over
                let last_click = self.last_click.take();
                // a click on the lists while narrowing one with F ends the typing, as Enter would
                let ended_find = !modal && self.focus == Focus::Input && self.input_mode == InputMode::Find;
                if ended_find {
                    self.input.clear();
                    self.focus = Focus::Main;
                }
                if self.help_open {
                    self.help_open = false;
                } else if modal && !self.popup_area.contains(pos.into()) {
                    // a click outside a popup closes it, like Esc
                    self.key_as_is(KeyCode::Esc);
                } else if self.vol_open {
                    return self.vol_from_x(pos);
                } else if modal {
                    let len = match &self.chooser {
                        Some(c) => c.matches(self).len(),
                        None if self.devices_open.is_some() => self.connect.devices.len(),
                        None => BANDS.len(),
                    };
                    let Some(i) = popup_row(self.popup_rows, len, pos) else { return false };
                    self.last_click = last_click;
                    if self.devices_open.is_some() {
                        self.devices_open = Some(i);
                        if self.double_click(i) {
                            self.key_as_is(KeyCode::Enter);
                        }
                    } else if self.eq_panel.is_some() {
                        self.eq_panel = Some(i);
                    } else {
                        if let Some(c) = self.chooser.as_mut() {
                            c.sel = i;
                        }
                        if self.double_click(i) {
                            self.key_as_is(KeyCode::Enter);
                        }
                    }
                } else if self.focus == Focus::Input {
                    return false;
                } else if let Some(i) = row_at(self.side_area, 1, self.side_state.offset(), self.side.len(), pos) {
                    self.side_state.select(Some(i));
                    self.open_side();
                } else if self.lyrics_open && let Some(ms) = self.lyric_at(pos) {
                    self.seek_to(ms);
                } else if let Some(i) = row_at(self.main_area, 2, self.view.state.offset(), self.view.rows.len(), pos)
                    && !self.lyrics_open
                {
                    self.focus = Focus::Main;
                    self.view.state.select(Some(i));
                    self.last_click = last_click;
                    if self.double_click(i) {
                        self.activate();
                    }
                } else if let Some(len) = self.now.as_ref().map(|r| r.duration_ms)
                    && self.bar_area.contains(Position::from(pos))
                {
                    let ms = (pos.0 - self.bar_area.x) as u64 * len as u64 / self.bar_area.width as u64;
                    self.seek_to(ms as u32);
                } else if let Some(&(_, b)) = self.buttons.iter().find(|(r, _)| r.contains(pos.into())) {
                    self.press(b);
                } else if let Some(i) = self.flag_areas.iter().position(|r| r.contains(pos.into())) {
                    self.key_as_is(KeyCode::Char(['d', 'v', 's', 'r', 'I'][i]));
                } else {
                    return ended_find;
                }
            }
            MouseEventKind::Drag(MouseButton::Left) if self.vol_open => return self.vol_from_x(pos),
            // Focus follows the pointer, but only when it crosses into the other pane: a pointer
            // resting in one never undoes Tab, and moving within a pane (one event per cell)
            // costs two rectangle checks and no frame.
            MouseEventKind::Moved => {
                let pane = if self.side_area.contains(pos.into()) {
                    Focus::Side
                } else if self.main_area.contains(pos.into()) {
                    Focus::Main
                } else {
                    return false; // borders, art, the now-playing line: not a crossing
                };
                if self.hover.replace(pane) == Some(pane) || modal || self.focus == Focus::Input || self.focus == pane {
                    return false;
                }
                self.focus = pane;
            }
            _ => return false,
        }
        true
    }

    /// A key made by the mouse: what the key itself does, whatever `remap =` says.
    fn key_as_is(&mut self, code: KeyCode) {
        let remap = std::mem::take(&mut self.remap);
        self.on_key(KeyEvent::new(code, KeyModifiers::NONE));
        self.remap = remap;
    }

    /// A click on a button: the function its key calls, so `remap =` can't send it elsewhere.
    fn press(&mut self, b: Button) {
        match b {
            Button::Prev => self.prev(),
            Button::Toggle => self.toggle(),
            Button::Next => self.next(false),
            Button::Like => {
                if let Some(r) = self.now.clone() {
                    self.like_row(r);
                }
            }
            Button::Song => self.jump_to_now(),
            Button::Artist => {
                if let Some(uri) = self.now.as_ref().map(|r| r.uri.clone()) {
                    self.open_home_of(uri, true);
                }
            }
            Button::Search => self.start_search(),
            Button::Queue => self.open_queue(),
            Button::Lyrics => self.toggle_lyrics(),
            Button::Eq => self.eq_panel = Some(0),
            Button::Keys => (self.help_open, self.help_scroll) = (true, 0),
        }
    }

    /// `/`: the search box on the bottom line.
    fn start_search(&mut self) {
        self.focus = Focus::Input;
        self.input_mode = InputMode::Search;
        self.input.clear();
        self.history_at = None;
    }

    /// `c`: the queue, with the playing song in it.
    fn open_queue(&mut self) {
        self.lyrics_open = false;
        if let Some(i) = self.side.iter().position(|s| s.kind == SideKind::Queue) {
            self.side_state.select(Some(i));
            self.back.clear();
            self.show_queue();
            self.focus = Focus::Main;
        }
    }

    /// A click or drag on the open volume slider: the bar's left end is 0%, its right end 100%.
    fn vol_from_x(&mut self, (x, y): (u16, u16)) -> bool {
        let bar = self.vol_bar;
        // a drag may wander off the bar's row or past its ends; only the column counts
        if bar.width < 2 || y.abs_diff(bar.y) > 1 {
            return false;
        }
        let pct = vol_at(bar, x);
        // against what's shown (a remote device's volume): a drag sends only real changes
        if pct != self.volume_pct() {
            self.set_volume(pct);
        }
        true
    }

    /// Whether this click on row `i` follows one on the same row moments ago.
    fn double_click(&mut self, i: usize) -> bool {
        let double = self.last_click.is_some_and(|(t, j)| j == i && t.elapsed() < Duration::from_millis(400));
        self.last_click = (!double).then(|| (Instant::now(), i));
        double
    }

    /// Keys while the bottom-line box is open: `/` search (↑↓ past searches) or `F` find in
    /// the list (narrows it as you type; ↑↓ move in it).
    fn on_input_key(&mut self, k: KeyEvent) {
        let find = self.input_mode == InputMode::Find;
        let search = self.input_mode == InputMode::Search;
        match k.code {
            KeyCode::Esc => {
                self.focus = Focus::Main;
                self.input.clear();
                if find {
                    self.set_find(String::new());
                }
            }
            KeyCode::Enter => {
                let q = std::mem::take(&mut self.input);
                self.focus = Focus::Main;
                match self.input_mode {
                    InputMode::Search => self.search(q),
                    InputMode::Find => {}
                    InputMode::Rename => self.rename_playlist(q),
                    InputMode::Create => self.create_playlist(q),
                }
            }
            KeyCode::Up | KeyCode::Down if find => self.move_sel(if k.code == KeyCode::Up { -1 } else { 1 }),
            KeyCode::Up | KeyCode::Down if search => {
                // ↑ goes back in time, ↓ forward; past the newest is an empty box again
                let n = self.audio.searches.len();
                self.history_at = match (k.code, self.history_at) {
                    (KeyCode::Up, None) if n > 0 => Some(0),
                    (KeyCode::Up, Some(i)) => Some((i + 1).min(n.saturating_sub(1))),
                    (KeyCode::Down, Some(0)) | (_, None) => None,
                    (_, Some(i)) => Some(i - 1),
                };
                self.input = self.history_at.and_then(|i| self.audio.searches.get(i)).cloned().unwrap_or_default();
            }
            KeyCode::Backspace => {
                self.input.pop();
                if find {
                    self.set_find(self.input.clone());
                }
            }
            KeyCode::Char(c) => {
                self.input.push(c);
                if find {
                    self.set_find(self.input.clone());
                }
            }
            _ => {}
        }
    }

    /// Narrow the open list to the rows matching `find` (empty: show it all again).
    /// `found`, with the haystack of `all` made once and kept while `F` narrows the same list.
    /// The `Weak` keeps the list's address from being reused, so a match means the same list.
    fn find_in(&mut self, all: &Rows, find: &str) -> Rows {
        if find.is_empty() {
            return all.clone();
        }
        if self.find_hay.as_ref().is_none_or(|(w, _)| w.as_ptr() != Arc::as_ptr(all)) {
            self.find_hay = Some((Arc::downgrade(all), haystack(all)));
        }
        found(all, self.find_hay.as_ref().map_or(&[][..], |h| &h.1[..]), find)
    }

    fn set_find(&mut self, find: String) {
        let keep = self.view.state.selected().and_then(|i| self.view.rows.get(i)).map(|r| r.uri.clone());
        self.view.rows = self.find_in(&self.view.all.clone(), &find);
        if find.is_empty() {
            self.find_hay = None; // done finding: don't keep it around
        }
        self.view.find = find;
        let i = keep.and_then(|k| self.view.rows.iter().position(|r| r.uri == k)).unwrap_or(0);
        self.view.state.select((!self.view.rows.is_empty()).then_some(i));
    }

    /// `z`: sleep timer 15 → 30 → 45 → 60 → 90 min → end of this song → off.
    fn cycle_sleep(&mut self) {
        let step = self.sleep.as_ref().map_or(0, |s| s.step + 1);
        if self.sleep_end().is_some_and(|e| e <= Instant::now() + SLEEP_FADE) {
            self.engine.set_volume(self.vol); // it was fading
            self.vol_set_at = Instant::now();
        }
        self.sleep = None;
        self.status = match SLEEP_MINUTES.get(step) {
            Some(&m) => {
                self.sleep = Some(SleepTimer { step, until: Some(Instant::now() + Duration::from_secs(m * 60)) });
                format!("Sleep timer: pausing in {m} min (z for longer)")
            }
            None if step == SLEEP_MINUTES.len() => {
                self.sleep = Some(SleepTimer { step, until: None });
                "Sleep timer: pausing at the end of this song".into()
            }
            None => "Sleep timer off".into(),
        };
    }

    /// When the sleep timer pauses (None: off, or "end of song" while nothing plays).
    fn sleep_end(&self) -> Option<Instant> {
        let s = self.sleep.as_ref()?;
        match s.until {
            Some(t) => Some(t),
            // a little early: our position runs a moment behind Soloist's, and once the song
            // ends Soloist starts its own autoplay pick
            None if self.playing => {
                let left = self.now.as_ref()?.duration_ms.saturating_sub(self.position_ms()).saturating_sub(1500);
                Some(Instant::now() + Duration::from_millis(left as u64))
            }
            None => None,
        }
    }

    /// When the sleep timer next needs to act: start fading, the next fade step, or pause.
    pub fn sleep_deadline(&self) -> Option<Instant> {
        let end = self.sleep_end()?;
        let now = Instant::now();
        if !self.playing || now + SLEEP_FADE < end {
            return Some(if self.playing { end - SLEEP_FADE } else { end });
        }
        Some(end.min(now + Duration::from_millis(500)))
    }

    /// Fade the volume over the last seconds, then pause and put the volume back.
    pub fn on_sleep_deadline(&mut self) {
        let Some(end) = self.sleep_end() else { return };
        let now = Instant::now();
        self.vol_set_at = now; // Soloist echoes the fade; that's not the user changing the volume
        if now + Duration::from_millis(20) >= end {
            self.finish_sleep();
        } else if self.playing && now + SLEEP_FADE >= end && self.remote().is_none() {
            // shortcut: no fade on another device (it would take a volume command a second); it just pauses
            let left = (end - now).as_secs_f32() / SLEEP_FADE.as_secs_f32();
            self.engine.set_volume((self.vol as f32 * left).round() as u32);
        }
    }

    fn finish_sleep(&mut self) {
        self.sleep = None;
        if self.playing && !self.remote_toggle() {
            self.engine.pause();
        }
        self.engine.set_volume(self.vol);
        self.vol_set_at = Instant::now();
        self.status = "Sleep timer: paused.".into();
    }

    pub fn on_key(&mut self, k: KeyEvent) {
        if k.kind == KeyEventKind::Release {
            return;
        }
        if k.modifiers.contains(KeyModifiers::CONTROL) && k.code == KeyCode::Char('c') {
            self.quit = true;
            return;
        }
        if self.help_open {
            // ↑↓ scroll help when it doesn't fit (the drawing keeps it in range); other keys close
            match k.code {
                KeyCode::Down | KeyCode::Char('j') => self.help_scroll = self.help_scroll.saturating_add(1),
                KeyCode::Up | KeyCode::Char('k') => self.help_scroll = self.help_scroll.saturating_sub(1),
                KeyCode::PageDown => self.help_scroll = self.help_scroll.saturating_add(10),
                KeyCode::PageUp => self.help_scroll = self.help_scroll.saturating_sub(10),
                _ => self.help_open = false,
            }
            return;
        }
        if let Some(band) = self.eq_panel {
            self.on_eq_key(band, k);
            return;
        }
        if self.chooser.is_some() {
            self.on_chooser_key(k);
            return;
        }
        if let Some(sel) = self.devices_open {
            self.on_devices_key(sel, k);
            return;
        }
        if self.vol_open {
            match k.code {
                KeyCode::Up | KeyCode::Right | KeyCode::Char('k' | 'l' | '+' | '=') => self.change_volume(true),
                KeyCode::Down | KeyCode::Left | KeyCode::Char('j' | 'h' | '-' | '_') => self.change_volume(false),
                KeyCode::Char('0') => self.set_volume(0),
                KeyCode::Char(' ') => self.toggle(),
                _ => self.vol_open = false, // Esc, v, or any other key closes it
            }
            return;
        }
        // the lyrics take the keys while focus is on them (Tab or the pointer reaches the sidebar)
        if self.lyrics_open && (self.focus == Focus::Main || k.code == KeyCode::Esc) && self.on_lyrics_key(k) {
            return;
        }
        if self.focus == Focus::Input {
            self.on_input_key(k);
            return;
        }
        // Only here, so typing in search and the EQ/chooser/lyrics panels keep their own keys.
        let k = KeyEvent { code: self.remap.get(&k.code).copied().unwrap_or(k.code), ..k };
        match k.code {
            KeyCode::Char('q') => self.quit = true,
            KeyCode::Tab | KeyCode::BackTab => {
                self.focus = if self.focus == Focus::Side { Focus::Main } else { Focus::Side }
            }
            KeyCode::Char('h') => self.focus = Focus::Side,
            KeyCode::Char('l') => self.focus = Focus::Main,
            KeyCode::Down | KeyCode::Char('j') => self.move_sel(1),
            KeyCode::Up | KeyCode::Char('k') => self.move_sel(-1),
            KeyCode::PageDown => self.move_sel(20),
            KeyCode::PageUp => self.move_sel(-20),
            KeyCode::Home | KeyCode::Char('g') => self.move_sel(isize::MIN / 2),
            KeyCode::End | KeyCode::Char('G') => self.move_sel(isize::MAX / 2),
            KeyCode::Enter => {
                if self.focus == Focus::Side {
                    self.open_side()
                } else {
                    self.activate()
                }
            }
            KeyCode::Esc | KeyCode::Backspace if !self.view.find.is_empty() && self.focus == Focus::Main => self.set_find(String::new()),
            KeyCode::Esc | KeyCode::Backspace => {
                if let Some(v) = self.back.pop() {
                    self.view = v;
                    self.pending = None;
                    self.loading = false;
                } else {
                    self.focus = Focus::Side;
                }
            }
            KeyCode::Char('/') => self.start_search(),
            KeyCode::Char('F') if self.view.uri == "trill:queue" || self.view.uri.is_empty() => {
                self.status = "Open a list to find songs in it.".into();
            }
            KeyCode::Char('F') => {
                self.lyrics_open = false;
                self.focus = Focus::Input;
                self.input_mode = InputMode::Find;
                self.input = self.view.find.clone();
            }
            KeyCode::Char('z') => self.cycle_sleep(),
            KeyCode::Char('X') => self.mark_not_interested(),
            KeyCode::Char(' ') => self.toggle(),
            KeyCode::Char('n') => self.next(false),
            KeyCode::Char('p') => self.prev(),
            KeyCode::Right | KeyCode::Char('.') => self.seek_by(SEEK_MS as i64),
            KeyCode::Left | KeyCode::Char(',') => self.seek_by(-(SEEK_MS as i64)),
            KeyCode::Char('+') | KeyCode::Char('=') => self.change_volume(true),
            KeyCode::Char('-') | KeyCode::Char('_') => self.change_volume(false),
            KeyCode::Char('v') => self.vol_open = true,
            KeyCode::Char('d') => self.open_devices(),
            KeyCode::Char('a') => self.enqueue(),
            KeyCode::Char('s') => self.toggle_shuffle(),
            KeyCode::Char('o') => self.cycle_sort(false),
            KeyCode::Char('O') => self.cycle_sort(true),
            KeyCode::Char('t') => {
                self.theme = (self.theme + 1) % (crate::theme::COVER + 1);
                self.save_prefs();
                self.status = match self.theme {
                    crate::theme::COVER => "Theme: from the album art".into(),
                    i => format!("Theme: {}", crate::theme::name(i)),
                };
            }
            KeyCode::Char('e') => {
                self.audio.cycle_preset(false);
                self.apply_eq();
            }
            KeyCode::Char('E') => self.eq_panel = Some(0),
            KeyCode::Char('x') => self.cycle_crossfade(),
            KeyCode::Char('r')
                if self.spotify_repeat(match self.shown_modes().2 {
                    Repeat::Off => Repeat::All,
                    Repeat::All => Repeat::One,
                    Repeat::One => Repeat::Off,
                }) => {}
            KeyCode::Char('r') => {
                self.repeat = match self.repeat {
                    Repeat::Off => Repeat::All,
                    Repeat::All => Repeat::One,
                    Repeat::One => Repeat::Off,
                };
                self.save_prefs();
                self.engine.set_repeat_track(self.repeat == Repeat::One);
            }
            KeyCode::Char('c') => self.open_queue(),
            KeyCode::Char('R') => {
                if self.focus == Focus::Side || self.view.uri.is_empty() {
                    self.status = "Reloading playlists…".into();
                    self.load_playlists();
                } else if !self.view.uri.starts_with("trill:") || self.view.uri.starts_with("trill:collection:") || self.view.uri == FOR_YOU {
                    let (u, t) = (self.view.uri.clone(), self.view.title.clone());
                    self.open(u, t, false, true);
                }
            }
            KeyCode::Char('f') => self.toggle_like(),
            KeyCode::Char('P') => self.play_all(),
            KeyCode::Char('w') => self.jump_to_now(),
            KeyCode::Char('A') => self.open_chooser(),
            KeyCode::Char('I') => self.toggle_private(),
            KeyCode::Char('y') => self.copy_link(false),
            KeyCode::Char('Y') => self.copy_link(true),
            KeyCode::Char('u') => self.open_home(false),
            KeyCode::Char('U') => self.open_home(true),
            KeyCode::Char('D') if self.focus == Focus::Side => self.delete_playlist(),
            KeyCode::Char('D') => self.remove_from_playlist(),
            KeyCode::Char('N') => self.start_rename(),
            KeyCode::Char('C') => {
                self.focus = Focus::Input;
                self.input_mode = InputMode::Create;
                self.input.clear();
            }
            KeyCode::Char('K') => self.move_in_queue(true),
            KeyCode::Char('J') => self.move_in_queue(false),
            KeyCode::Char('L') => self.toggle_lyrics(),
            KeyCode::Char('i') => self.toggle_art(),
            KeyCode::Char('?') => (self.help_open, self.help_scroll) = (true, 0),
            _ => {}
        }
    }
}

/// The list row under `pos` in a bordered pane whose rows start `top` lines down, scrolled by `offset`.
fn row_at(area: Rect, top: u16, offset: usize, len: usize, (x, y): (u16, u16)) -> Option<usize> {
    if x <= area.x || x + 1 >= area.right() || y < area.y + top || y + 1 >= area.bottom() {
        return None;
    }
    let i = offset + (y - area.y - top) as usize;
    (i < len).then_some(i)
}

/// The volume at column `x` of the slider `bar` (at least 2 wide): 0% at its left end, 100%
/// at its right end, clamped past them.
fn vol_at(bar: Rect, x: u16) -> u32 {
    let at = x.clamp(bar.x, bar.right() - 1) - bar.x;
    (at as u32 * 100 + (bar.width as u32 - 1) / 2) / (bar.width as u32 - 1)
}

/// The row under `pos` in a popup's list (no border), given its area and scroll offset.
fn popup_row((area, offset): (Rect, usize), len: usize, pos: (u16, u16)) -> Option<usize> {
    let i = offset + pos.1.checked_sub(area.y)? as usize;
    (area.contains(pos.into()) && i < len).then_some(i)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sorts_names_as_spotify_does() {
        // seen in Spotify's own title, artist and album orders
        let mut v = ["Highway to Hell", "hi grace", "The Hill", "He Who Runs", "Hertz", "Hey Jude", "Hey, Hey, What Can I Do"];
        v.sort_by_cached_key(|s| sort_key(s));
        assert_eq!(v, ["Hertz", "He Who Runs", "Hey, Hey, What Can I Do", "Hey Jude", "Highway to Hell", "hi grace", "The Hill"]);
        assert_eq!(sort_key("The Growlers"), "growlers");
        assert_eq!(sort_key("DON’T LISTEN"), sort_key("dont listen"));
    }

    #[test]
    fn volume_slider_maps_columns() {
        let bar = Rect::new(10, 5, 21, 1); // columns 10..=30
        assert_eq!(vol_at(bar, 10), 0);
        assert_eq!(vol_at(bar, 30), 100);
        assert_eq!(vol_at(bar, 20), 50);
        assert_eq!((vol_at(bar, 0), vol_at(bar, 99)), (0, 100), "dragged past the ends");
    }

    #[test]
    fn popup_clicks_map_to_rows() {
        let rows = (Rect::new(20, 8, 30, 5), 4); // 5 visible rows, scrolled by 4
        assert_eq!(popup_row(rows, 20, (25, 8)), Some(4));
        assert_eq!(popup_row(rows, 20, (25, 12)), Some(8));
        assert_eq!(popup_row(rows, 20, (25, 13)), None, "below the list");
        assert_eq!(popup_row(rows, 20, (25, 7)), None, "above the list");
        assert_eq!(popup_row(rows, 20, (19, 9)), None, "left of it");
        assert_eq!(popup_row(rows, 6, (25, 11)), None, "past the last match");
        assert_eq!(popup_row((Rect::default(), 0), 5, (0, 0)), None, "nothing drawn");
    }

    #[test]
    fn clicks_map_to_rows() {
        let area = Rect::new(10, 5, 20, 10); // rows at y 7..14, x 11..29
        assert_eq!(row_at(area, 2, 0, 50, (15, 7)), Some(0));
        assert_eq!(row_at(area, 2, 30, 50, (15, 13)), Some(36));
        assert_eq!(row_at(area, 2, 0, 50, (15, 6)), None, "header");
        assert_eq!(row_at(area, 2, 0, 50, (15, 14)), None, "bottom border");
        assert_eq!(row_at(area, 2, 0, 50, (10, 8)), None, "left border");
        assert_eq!(row_at(area, 2, 0, 3, (15, 10)), None, "past the last row");
        assert_eq!(row_at(Rect::default(), 1, 0, 5, (0, 1)), None, "hidden pane");
    }

    #[test]
    fn smart_shuffle_mixes_after_the_cursor() {
        // 8 songs (0..8) with 2 recommendations (8, 9); song at position 1 is playing.
        let mut order: Vec<usize> = (0..8).collect();
        let mut recs = 8..11;
        weave(&mut order, 2, &mut recs);
        assert_eq!(order, [0, 1, 2, 3, 4, 8, 5, 6, 7, 9]);
        assert_eq!(recs.next(), Some(10), "the one left over waits for later");
        // nothing left to play after the cursor: nothing to mix in
        let mut done = vec![0, 1];
        weave(&mut done, 5, &mut (2..4));
        assert_eq!(done, [0, 1]);
        // fewer than 3 songs to come still get one, at the end
        let mut short = vec![0, 1, 2];
        weave(&mut short, 1, &mut (3..5));
        assert_eq!(short, [0, 1, 2, 3]);
    }

    fn row(title: &str, artist: &str, album: &str, ms: u32, added: u64) -> api::Row {
        api::Row {
            uri: format!("spotify:track:{title}"),
            title: title.into(),
            artist: artist.into(),
            album: album.into(),
            duration_ms: ms,
            kind: api::Kind::Track,
            art: None,
            added_at: added,
            members: String::new(),
            plays: 0,
        }
    }

    #[test]
    fn counts_each_kind() {
        let mut a = row("a", "x", "y", 1, 0);
        a.kind = Kind::Album;
        assert_eq!(count(&[row("t", "x", "y", 1, 0), row("u", "x", "y", 1, 0), a]), "2 tracks · 1 album");
        assert_eq!(count(&[]), "empty");
    }

    #[test]
    fn sorts_playlists_every_way() {
        let rows: Rows = Arc::new(vec![row("b", "Zed", "x", 300, 1), row("C", "amy", "Y", 100, 3), row("a", "Amy", "y", 200, 2)]);
        let order = |s: Sort, uri: &str| sorted(s, uri, rows.clone()).0.iter().map(|r| r.title.clone()).collect::<String>();
        let pl = "spotify:playlist:1";
        assert_eq!(order(Sort::Added, pl), "Cab");
        assert_eq!(order(Sort::Original, pl), "bCa");
        assert_eq!(order(Sort::Title, pl), "abC");
        assert_eq!(order(Sort::Artist, pl), "Cab"); // amy == Amy, ties keep playlist order
        assert_eq!(order(Sort::Album, pl), "bCa");
        assert_eq!(order(Sort::Duration, pl), "Cab");
        assert_eq!(order(Sort::Title, "spotify:album:1"), "bCa"); // albums keep their order
        assert_eq!(sorted(Sort::Original, pl, rows.clone()).1, None);
        assert_eq!(sorted(Sort::Album, pl, rows.clone()).1, Some("by album"));
    }
}
